//! Routes, actuator idle proofs, pending blockers, launch-lock release and the status endpoint.

use super::*;

/// Mounted by production and exercised unchanged by HTTP authorization tests.
pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/board-recovery/status", get(get_status))
        .route("/api/board-recovery/query", post(query))
        .route("/api/board-recovery/prepare", post(coordinator::prepare))
        .route("/api/board-recovery/confirm", post(coordinator::confirm))
        .route(
            "/api/board-recovery/finish-without-absent",
            post(coordinator::finish_without_absent),
        )
        .route(
            coordinator::station_recover::PATH,
            post(coordinator::station_recover::recover_station),
        )
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
pub(super) fn primary_only() -> Result<(), Response> {
    if crate::rrls::is_rrls() {
        Err(error(
            StatusCode::CONFLICT,
            "primary_required",
            "Recovery queries and writes require the current primary. This RRLS does not proxy recovery authority.",
        ))
    } else {
        Ok(())
    }
}
pub(super) fn principal_context(
    identity: &[u8; 16],
    headers: &HeaderMap,
    principal: &crate::auth::AuthPrincipal,
) -> String {
    let mut context = digest::Context::new(&digest::SHA256);
    context.update(identity);
    if let Some(value) = headers.get(axum::http::header::AUTHORIZATION) {
        context.update(value.as_bytes());
    }
    context.update(format!("{:?}", principal).as_bytes());
    hex(&context.finish().as_ref()[..16])
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct ActuatorIdleProof {
    pub(crate) boot: u64,
    pub(crate) epoch: u32,
    pub(crate) outputs: u32,
}
/// RAM-only fresh correlated proof for the final motion/launch gate. It
/// does not query SDK topology or storage while that gate is held.
pub(crate) fn actuator_cached_motion_safe_proof(state: &AppState) -> Option<ActuatorIdleProof> {
    let inner = state.board_recovery.inner.lock().unwrap();
    let row = inner.values[index(Board::ActuatorBoard)?].as_ref()?;
    let value = &row.value;
    if row.observed_after.wall.elapsed() > CONTROL_PROOF_TTL
        || value.result != 0
        || !value.state.is_some_and(|state| state <= 6)
        || value.flags & (STATE_VALID | OUTPUTS_VALID) != (STATE_VALID | OUTPUTS_VALID)
        || value.flags & 1 != 0
        || matches!(value.boot, 0 | u64::MAX)
        || matches!(value.epoch, 0 | u32::MAX)
    {
        return None;
    }
    Some(ActuatorIdleProof {
        boot: value.boot,
        epoch: value.epoch,
        outputs: value.outputs,
    })
}
/// Drive selection is configuration, not motion admission. A freshly observed
/// Startup board can be configured before flight-state synchronization reaches
/// Idle; launch and motion retain their independent admission checks.
pub(crate) fn actuator_configuration_proof(state: &AppState) -> Option<ActuatorIdleProof> {
    let router = state.topology_router.get()?;
    if !endpoint_verified(state, Board::ActuatorBoard, &router.export_topology()) {
        return None;
    }
    let inner = state.board_recovery.inner.lock().unwrap();
    let row = inner.values[index(Board::ActuatorBoard)?].as_ref()?;
    let value = &row.value;
    if row.age(Stamp::now()) > CONTROL_PROOF_TTL
        || value.result != 0
        || !matches!(value.state, Some(0 | 1))
        || value.flags & (STATE_VALID | OUTPUTS_VALID) != (STATE_VALID | OUTPUTS_VALID)
        || value.flags & 1 != 0
        || matches!(value.boot, 0 | u64::MAX)
        || matches!(value.epoch, 0 | u32::MAX)
    {
        return None;
    }
    Some(ActuatorIdleProof {
        boot: value.boot,
        epoch: value.epoch,
        outputs: value.outputs,
    })
}
/// A board's fresh correlated readback that needs no further recovery: not
/// aborted, in Startup or Idle, with safe commanded outputs (or no physical
/// outputs for metadata boards). Presentation and launch-lock helpers only;
/// it never authorizes a recovery write.
pub(super) fn readback_healthy_idle(board: Board, observation: &Observation, now: Stamp) -> bool {
    let row = &observation.value;
    observation.fresh(now)
        && row.result == 0
        && row.flags & 1 == 0
        && row.flags & STATE_VALID != 0
        && matches!(row.state, Some(0 | 1))
        && !matches!(row.boot, 0 | u64::MAX)
        && row.epoch != 0
        && row.epoch < u32::MAX - 1
        && query_domain_consistent(board, row)
        && match safe_output_mask(board) {
            Some(mask) => {
                row.flags & (OUTPUTS_VALID | 2) == OUTPUTS_VALID | 2 && row.outputs == mask
            }
            None => true,
        }
}
/// A durable pending recovery target that a later fresh verified readback has
/// satisfied: a healthy Startup/Idle state with safe outputs and either the
/// same boot identity with the same or a newer recovery epoch, or a new boot
/// (a power cycle restarts the board in Startup with safe outputs, which is
/// what the recovery was for; its epoch counter restarts with it).
/// Commissioning (FIRST) uncertainty is never satisfied this way; it needs
/// its explicit reconciliation.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn pending_target_satisfied(
    board: Board,
    target: &crate::launch_history::RecoveryTarget,
    observation: Option<&Observation>,
    endpoint_verified: bool,
    now: Stamp,
) -> bool {
    let Some(observation) = observation else {
        return false;
    };
    endpoint_verified
        && target.board == board.sender_id()
        && target.kind == crate::launch_history::RecoveryIntentKind::Normal
        && target.uncertain_first.is_none()
        && target.original_first.is_none()
        && (observation.value.boot != target.boot || observation.value.epoch >= target.epoch)
        && readback_healthy_idle(board, observation, now)
}
/// Whether the station's current mode expects this board at all. A pending
/// target on a board the mode does not use (the AV bay in test fire) can
/// never read back and must not hold the station closed.
pub(super) fn pending_board_expected(at: usize) -> bool {
    expected_boards() & (1 << at) != 0
}
/// Unsatisfied targets of the durable pending recovery, split by whether
/// their board has been seen on the network within `BOARD_SEEN_TIMEOUT_MS`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingBlockers {
    /// Every unsatisfied expected target (bit 0x80: a target this build
    /// does not know).
    pub unsatisfied: u8,
    /// The subset of `unsatisfied` whose board is absent from the network.
    pub absent: u8,
}
pub(super) fn expected_boards() -> u8 {
    scope::mode_scope(crate::station_mode::local_mode())
}
pub(super) fn pending_blockers_from(
    targets: &[crate::launch_history::RecoveryTarget],
    present: u8,
    expected: u8,
    mut satisfied: impl FnMut(usize, Board, &crate::launch_history::RecoveryTarget) -> bool,
) -> PendingBlockers {
    targets
        .iter()
        .fold(PendingBlockers::default(), |mut out, target| {
            let Some((at, board)) = BOARDS
                .iter()
                .enumerate()
                .find(|(_, b)| b.sender_id() == target.board)
            else {
                out.unsatisfied |= 0x80;
                return out;
            };
            if expected & (1 << at) != 0 && !satisfied(at, *board, target) {
                out.unsatisfied |= 1 << at;
                if present & (1 << at) == 0 {
                    out.absent |= 1 << at;
                }
            }
            out
        })
}
pub(crate) fn pending_blockers(state: &AppState) -> PendingBlockers {
    let Some(pending) = state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .filter(|p| !p.published)
    else {
        return PendingBlockers::default();
    };
    let present = crate::board_abort::present_mask(state);
    let topology = state
        .topology_router
        .get()
        .map(|router| router.export_topology());
    let now = Stamp::now();
    let inner = state.board_recovery.inner.lock().unwrap();
    pending_blockers_from(
        &pending.targets,
        present,
        expected_boards(),
        |at, board, target| {
            let verified = topology
                .as_ref()
                .is_some_and(|topology| endpoint_verified(state, board, topology));
            pending_target_satisfied(board, target, inner.values[at].as_ref(), verified, now)
        },
    )
}
/// Labels of the boards in `mask`.
pub(crate) fn board_names(mask: u8) -> Vec<&'static str> {
    BOARDS
        .iter()
        .enumerate()
        .filter(|(at, _)| mask & (1 << at) != 0)
        .map(|(_, b)| b.sender_id())
        .collect()
}
/// Boards of the durable unpublished pending recovery that still need it.
pub(crate) fn unsatisfied_pending_mask(state: &AppState) -> u8 {
    pending_blockers(state).unsatisfied
}
/// Board readbacks must be sampled at least this long after a launch attempt
/// before they can release its lock, so a pre-launch reply still in flight, or
/// a board that has not yet acted on Launch, can never release it.
pub(super) const LAUNCH_LOCK_SETTLE: Duration = Duration::from_secs(10);
/// Present required boards must all read back healthy, and at least one board
/// must be present: an empty network never unlocks Launch.
pub(super) fn launch_lock_release_ready(
    station_ready: bool,
    required_present: u8,
    healthy_after_lock: u8,
) -> bool {
    station_ready && required_present != 0 && required_present & !healthy_after_lock == 0
}
/// Release the post-attempt launch lock once every present required board has
/// a fresh verified readback, taken after the attempt, that is not aborted, in
/// Startup or Idle with safe outputs, while no board Abort, missed reset or
/// unfinished recovery remains and the station itself is in Startup or Idle.
/// Missing boards do not block (the Abort presence mask). Resetting the T-clock
/// alone changes none of these inputs and so never unlocks Launch. Returns true
/// when it released the lock.
// Safety catalog (About safety): launch-lock-reset. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn try_release_launch_lock(state: &Arc<AppState>) -> bool {
    use std::sync::atomic::Ordering;
    if crate::rrls::is_rrls() {
        return false;
    }
    let locked_at = {
        let Ok(history) = state.launch_history.try_lock() else {
            return false;
        };
        if !history.launch_locked() && !history.automatic_actions_inhibited() {
            return false;
        }
        if history
            .recovery_pending()
            .is_some_and(|pending| !pending.published)
        {
            return false;
        }
        history.launch_locked_at()
    };
    let station_ready = matches!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup | crate::types::FlightState::Idle
    ) && !state
        .launch_sequence_command_pending
        .load(Ordering::Acquire)
        && state.operator_admission_barrier.load(Ordering::Acquire) == 0
        && coordinator::readonly_query_idle(state)
        && crate::board_abort::blocked_message(state).is_none();
    if !station_ready {
        return false;
    }
    let Some(router) = state.topology_router.get() else {
        return false;
    };
    let topology = router.export_topology();
    let required = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode())
        & crate::board_abort::present_mask(state);
    let now = Stamp::now();
    // HITL locks Launch only while a board reports Abort (station_ready above).
    // Absent, unreachable or not-yet-read-back boards do not hold it.
    let hitl = crate::station_mode::local_mode() == crate::station_mode::Mode::Hitl;
    let healthy = if hitl {
        required
    } else {
        let inner = state.board_recovery.inner.lock().unwrap();
        BOARDS.iter().enumerate().fold(0u8, |mask, (at, board)| {
            let ok = inner.values[at].as_ref().is_some_and(|row| {
                row.observed_after
                    .wall
                    .checked_duration_since(locked_at)
                    .is_some_and(|after| after >= LAUNCH_LOCK_SETTLE)
                    && readback_healthy_idle(*board, row, now)
            }) && endpoint_verified(state, *board, &topology);
            if ok { mask | (1 << at) } else { mask }
        })
    };
    if !(hitl || launch_lock_release_ready(station_ready, required, healthy)) {
        return false;
    }
    let released = {
        let Ok(mut history) = state.launch_history.try_lock() else {
            return false;
        };
        // Recheck under the owner: a new attempt moves the lock start forward.
        if history.launch_locked_at() != locked_at {
            return false;
        }
        history.release_launch_lock().unwrap_or(false)
    };
    if released {
        state.set_launch_indicator_latched(false);
        state.add_notification(
            "Launch unlocked: every board on the network reads back healthy in Startup or Idle."
                .to_string(),
        );
        crate::sequences::refresh_action_policy_now(state);
        state.broadcast_action_policy_snapshot();
    }
    released
}
pub(super) fn recovery_requirement_reason(
    actual_abort: bool,
    unfinished_target: bool,
) -> Option<&'static str> {
    if actual_abort {
        Some("abort_latched")
    } else if unfinished_target {
        Some("unfinished_recovery")
    } else {
        None
    }
}
pub(crate) async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    let Some(identity) = state.board_recovery.identity else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "identity_unavailable",
            "Backend recovery identity is unavailable; no recovery query or write can be admitted.",
        );
    };
    let now = Stamp::now();
    let (values, queries, rejected_statuses, last_rejection) = {
        let inner = state.board_recovery.inner.lock().unwrap();
        (
            inner.values.clone(),
            inner.queries.clone(),
            inner.rejected_statuses,
            inner.last_rejection,
        )
    };
    let network = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(now.wall, crate::runtime_mode::is_test_fire());
    let router = state.topology_router.get();
    let topology = router.map(|router| router.export_topology());
    let primary =
        !crate::rrls::is_rrls() && router.is_some_and(|router| router.sender().as_ref() == "GS");
    // Descriptive compiled policy only, never a grant or a board proof.
    // PREPARE captures actual Abort/retained/optional union independently.
    let reset_startup_policy = primary.then(|| {
        let mode = crate::station_mode::local_mode();
        let mask = scope::base_mask(mode);
        let base = BOARDS
            .iter()
            .enumerate()
            .filter_map(|(i, board)| (mask & (1 << i) != 0).then_some(board.sender_id()))
            .collect::<Vec<_>>();
        json!({"version":1,"global_startup_best_effort":true,"mode":mode,
            "base_required_boards":base,"optional_proofs":true})
    });
    let network_utc_available = router
        .is_some_and(|router| crate::system_clock::required_control_network_utc_ms(router).is_ok());
    let can_recover = primary
        && network_utc_available
        && !principal.anonymous
        && principal.permissions.send_commands
        && coordinator::host_safe(&state)
        && state.launch_history.lock().unwrap().recovery_available();
    let can_reset_startup = primary
        && network_utc_available
        && !principal.anonymous
        && principal.permissions.send_commands
        && coordinator::host_action_allowed(&state, "reset_startup")
        && state.launch_history.lock().unwrap().recovery_available();
    // Why Recover is unavailable, so an operator (or an anonymous view) sees
    // the next action instead of a bare false capability.
    let recover_blocked = (!can_recover).then(|| {
        if !primary { return "Only the primary ground station can recover boards.".to_string(); }
        if principal.anonymous { return "Sign in with an account that can send commands to recover boards.".to_string(); }
        if !principal.permissions.send_commands { return "Your account cannot send commands.".to_string(); }
        if !network_utc_available { return "Network time is not available yet; wait for the boards' time sync.".to_string(); }
        if !state.launch_history.lock().unwrap().recovery_available() {
            return "Launch history storage is unavailable, so a recovery cannot be recorded.".to_string();
        }
        if let Some(reason) = crate::gse::operator_work_block_reason(&state) { return reason; }
        format!("Review recovery needs the station in Startup, Idle or Aborted (now {:?}). Use Reset all boards, or Resync an Actuator or Valve Board.", state.local_flight_state_snapshot())
    });
    let reset_startup_blocked = (!can_reset_startup).then(|| {
        if !primary {
            return "Only the primary ground station can reset boards.".to_string();
        }
        if principal.anonymous {
            return "Sign in to reset boards.".to_string();
        }
        if !principal.permissions.send_commands {
            return "Your account cannot send commands.".to_string();
        }
        if !network_utc_available {
            return "Network time is not available yet.".to_string();
        }
        if !state.launch_history.lock().unwrap().recovery_available() {
            return "Launch history storage is unavailable, so a reset cannot be recorded."
                .to_string();
        }
        if let Some(reason) = crate::gse::operator_reset_block_reason(&state) {
            return reason;
        }
        format!(
            "Reset is not allowed in the current station state ({:?}).",
            state.local_flight_state_snapshot()
        )
    });
    // Descriptive only. PREPARE and CONFIRM recheck all of this against a fresh
    // dedicated query and the frozen station phase.
    let resync_target_state = resync_target(state.local_flight_state_snapshot());
    let resync_station_reason: Option<String> = if !primary {
        Some("Only the primary ground station can resync boards.".into())
    } else if principal.anonymous {
        Some("Sign in to resync boards.".into())
    } else if !principal.permissions.send_commands {
        Some("Your account cannot send commands.".into())
    } else if !network_utc_available {
        Some("Network time is not available yet.".into())
    } else if !state.launch_history.lock().unwrap().recovery_available() {
        Some("Launch history storage is unavailable, so a resync cannot be recorded.".into())
    } else {
        // A momentarily busy router is not a reason to show; PREPARE waits it out.
        resync_host_block_reason(&state).filter(|reason| !reason.contains("router is busy"))
    };
    let principal_identity = principal_context(&identity, &headers, &principal);
    let confirmation = state
        .board_recovery
        .coordinator
        .confirmation(&state, &principal_identity);
    let host_pending = state.launch_history.lock().unwrap().recovery_pending();
    let pending_blocking = pending_blockers(&state);
    let actual_abort_mask = state.board_abort.masks().0;
    let unsatisfied_pending = unsatisfied_pending_mask(&state);
    let av_bay_paused = state.board_recovery.av_bay_pause_reason();
    // FC reset to Startup from any state: station-level part of its reason.
    let fc_reset_capable = primary
        && network_utc_available
        && !principal.anonymous
        && principal.permissions.send_commands;
    let fc_reset_blocked: Option<String> = if !primary {
        Some("Only the primary ground station can reset boards.".into())
    } else if principal.anonymous {
        Some("Sign in to reset boards.".into())
    } else if !principal.permissions.send_commands {
        Some("Your account cannot send commands.".into())
    } else if !network_utc_available {
        Some("Network time is not available yet.".into())
    } else if !state.launch_history.lock().unwrap().recovery_available() {
        Some("Launch history storage is unavailable, so a reset cannot be recorded.".into())
    } else if state.board_recovery.coordinator.busy() {
        Some("Another recovery is in progress.".into())
    } else {
        coordinator::fc_reset_host_block_reason(&state, true)
    };
    // Recover station: the station-level part (authority) first, then its own checks.
    let station_recovery_blocked: Option<String> = if !coordinator::station_recover::latched(&state)
    {
        coordinator::station_recover::block_reason(&state, false)
    } else if !primary {
        Some("Only the primary ground station can recover the station.".into())
    } else if principal.anonymous || !principal.permissions.send_commands {
        Some("Sign in with an account that can send commands to recover the station.".into())
    } else {
        coordinator::station_recover::block_reason(&state, true)
    };
    let drogue_seen = crate::recovery_events::already_deployed(
        &state,
        crate::recovery_events::Deployment::Drogue,
    );
    let boards=BOARDS.iter().enumerate().map(|(at,&board)| {
        // A pending target that a fresh verified readback shows healthy no
        // longer needs recovery; only the unsatisfied ones are shown.
        let recovery_reason = recovery_requirement_reason(actual_abort_mask & (1 << at) != 0,
            unsatisfied_pending & (1 << at) != 0);
        let health=network.iter().find(|entry|entry.sender_id==board.sender_id());
        let verified=topology.as_ref().is_some_and(|topology|endpoint_verified(&state,board,topology));
        let observation=values[at].as_ref();
        let readback=observation.map(|row|&row.value);
        let age=observation.map(|row|row.age(now).as_millis().min(u64::MAX as u128)as u64);
        let fresh=observation.is_some_and(|row|row.fresh(now));
        let reconcilable=verified&&fresh&&readback.is_some_and(|row|coordinator::first_uncertainty(host_pending.as_ref(),board,row));
        let known=readback.filter(|row|(row.boot!=0||reconcilable)&&row.epoch!=0);
        let supported=can_recover&&verified&&fresh&&readback.is_some_and(|row|query_domain_consistent(board,row)&&row.flags&0x24==0x24&&matches!(row.result,0|7)&&(row.boot!=0||reconcilable)&&row.epoch!=0&&row.epoch<u32::MAX-1);
        // Preparation grants only a fresh query/challenge, never an application
        // proof. PREPARE re-queries before creating its ticket; CONFIRM rechecks.
        let prepare_recover=can_recover&&verified&&targeted_recovery_state(board).is_some()
            && readback.is_some_and(|row|query_domain_consistent(board,row)&&row.flags&0x24==0x24
                &&matches!(row.result,0|7)&&(row.boot!=0||coordinator::first_uncertainty(host_pending.as_ref(),board,row))
                &&row.epoch!=0&&row.epoch<u32::MAX-1);
        let resync_capable = verified && resync_board(board)
            && readback.is_some_and(|row| row.flags & RESYNC_IMPLEMENTATION != 0);
        let resync_reason = resync_capable.then(|| resync_station_reason.clone()
            .or_else(|| (unsatisfied_pending & !(1 << at) != 0).then(|| format!("Finish the incomplete recovery of {} first.",
                    BOARDS.iter().enumerate().filter(|(i, _)| unsatisfied_pending & (1 << i) != 0)
                        .map(|(_, b)| b.sender_id()).collect::<Vec<_>>().join(", "))))
            .or_else(|| resync_board_block_reason(board, readback, resync_target_state))).flatten();
        // One short reason per disabled capability, null exactly when it is
        // enabled (CONTRACT.md "GS API": disabled reasons).
        let readback_reason = || -> String {
            if !verified { return "The board's recovery endpoint is not verified on the network yet.".into(); }
            let Some(row) = readback else { return "Query the board first.".into(); };
            if !query_domain_consistent(board, row) { return "The board's outputs do not read back consistently; query it again.".into(); }
            if row.flags & 0x24 != 0x24 { return "This board's firmware does not support hardened recovery.".into(); }
            if !matches!(row.result, 0 | 7) { return "The board reported an error; query it again.".into(); }
            if row.epoch == 0 || row.epoch >= u32::MAX - 1 || row.boot == 0 && !reconcilable { return "The board needs commissioning first.".into(); }
            if !fresh { return "The last readback is too old; query the board again.".into(); }
            "Recovery is not available for this board right now.".into()
        };
        let recover_capable = supported && targeted_recovery_state(board).is_some();
        let fc_reset_any = board == Board::FlightComputer && fc_reset_capable;
        let fc_reset_reason = (board == Board::FlightComputer).then(|| fc_reset_blocked.clone()
            .or_else(|| (!verified).then(|| "The board's recovery endpoint is not verified on the network yet.".to_string()))
            .or_else(|| (!fresh).then(|| "Query the flight computer first.".to_string()))
            .or_else(|| fc_reset_board_block_reason(readback))
            .or_else(|| match coordinator::fc_reset_any_state_policy(readback.and_then(|row| row.state).and_then(crate::types::u8_to_flight_state), drogue_seen) {
                coordinator::FcResetPolicy::Refused(reason) => Some(reason),
                coordinator::FcResetPolicy::Allowed { .. } => None,
            }))
            .unwrap_or_else(|| Some("Not available on this board.".into()));
        let fc_reset_enabled = fc_reset_any && fc_reset_reason.is_none();
        let fc_reset_warning = (board == Board::FlightComputer).then(|| match coordinator::fc_reset_any_state_policy(
            readback.and_then(|row| row.state).and_then(crate::types::u8_to_flight_state), drogue_seen) {
            coordinator::FcResetPolicy::Allowed { warning } => warning,
            coordinator::FcResetPolicy::Refused(_) => None,
        }).flatten();
        let blocked_reasons = json!({
            "query": (!(primary && verified)).then(|| if primary { "The board's recovery endpoint is not verified on the network yet.".to_string() } else { "Only the primary ground station can query boards.".to_string() }),
            "recover": (!recover_capable).then(|| if targeted_recovery_state(board).is_none() { "Not available on this board.".to_string() } else { recover_blocked.clone().unwrap_or_else(readback_reason) }),
            "prepare_recover": (!prepare_recover).then(|| recover_blocked.clone().unwrap_or_else(readback_reason)),
            "resync": if !resync_board(board) { Some("Not available on this board.".to_string()) }
                else if !resync_capable { Some(if readback.is_none() || !verified { readback_reason() } else { "This board's firmware does not support Resync.".to_string() }) }
                else { resync_reason.clone() },
            "reset_startup_any_state": fc_reset_reason,
        });
        let (readback_status, message) = recovery_diagnostic(primary, verified, network_utc_available,
            observation, queries[at].as_ref(), now, reconcilable);
        // While background AV-bay queries are paused, say where the row comes
        // from instead of promising an automatic refresh. One line: the UI
        // explains the pause in the row's "About these readbacks" disclosure.
        let message = match av_bay_paused {
            Some(_) if AV_BAY_INDICES.contains(&at) && matches!(readback_status, "query_required" | "readback_expired") =>
                "Auto-queries paused (AV-bay link degraded) — last readback shown",
            _ => message,
        };
        let operation=queries[at].as_ref().map(|query| {
            let mut operation_id=digest::Context::new(&digest::SHA256);operation_id.update(&identity);operation_id.update(&query.nonce.to_le_bytes());operation_id.update(board.sender_id().as_bytes());
            let pending=!query.received&&now.checked_duration_since(query.sent).is_some_and(|age|age<=QUERY_TTL);
            json!({"id":hex(&operation_id.finish().as_ref()[..16]),"action":"query","phase":if pending{"querying"}else if query.received{"completed"}else{"failed"},"targets":[board.sender_id()],"completed":!pending,"success":if pending{None}else{Some(query.received&&readback.is_some_and(|row|row.nonce==query.nonce&&row.result==0))},"age_ms":now.checked_duration_since(query.sent).unwrap_or(Duration::MAX).as_millis().min(u64::MAX as u128)as u64,"message":if pending{"Query admitted; actual board readback pending."}else if query.received{"Board answered; its result and actual-state validity are shown separately."}else{"Query readback timed out; recovery was not issued."}})
        });
        json!({"id":board.sender_id(),"label":board.as_str(),
            "recovery_required":recovery_reason.is_some(),"recovery_reason":recovery_reason,
            "display_connected":health.is_some_and(|h|h.healthy),
            "display_known":health.is_some_and(|h|h.healthy)&&known.is_some_and(|row|row.result==0&&row.state.is_some()&&query_domain_consistent(board,row)),
            "network":{"healthy":health.is_some_and(|h|h.healthy),"age_ms":health.map_or(u64::MAX,|h|h.age_ms),"disconnects":health.map_or(0,|h|h.disconnects),"reconnects":health.map_or(0,|h|h.reconnects)},
            "state":readback.and_then(|row|row.state),"state_label":board_state_label(board,readback.and_then(|row|row.state)),
            "boot":known.map(|row|format!("{:016x}",row.boot)),"epoch":known.map(|row|row.epoch),"nonce":known.map(|row|format!("{:016x}",row.nonce)),"age_ms":age,"readback_valid_for_ms":observation.map(|row|READBACK_TTL.saturating_sub(row.age(now)).as_millis().min(u64::MAX as u128)as u64),
            "receipt_age_ms":observation.map(|row|now.duration_since(row.received).as_millis().min(u64::MAX as u128)as u64),"uptime_ms":readback.map(|row|row.uptime),"abort_latched":readback.filter(|_|matches!(board,Board::ActuatorBoard|Board::ValveBoard|Board::FlightComputer)).map(|row|row.flags&1!=0),"safe_outputs":readback.filter(|row|row.flags&OUTPUTS_VALID!=0).map(|row|row.flags&2!=0&&query_domain_consistent(board,row)),"commanded_outputs":readback.filter(|row|row.flags&OUTPUTS_VALID!=0).map(|row|row.outputs),
            "output_readback":if readback.is_some_and(|row|row.flags&OUTPUTS_VALID!=0){"gpio_servo_command_registers"}else{"unknown"},"physical_position_verified":false,
            "blocked_reasons":blocked_reasons,"reset_startup_any_state_blocked_reason":blocked_reasons["reset_startup_any_state"],"reset_fc_startup_warning":fc_reset_warning,"fc_phase":(board==Board::FlightComputer).then(||state.fc_phase.dto(crate::telemetry_task::get_current_timestamp_ms())).flatten(),
            "capabilities":{"reset_startup_any_state":fc_reset_enabled,"query":primary&&verified,"endpoint_verified":verified,"hardened_transport":verified&&fresh&&readback.is_some_and(|row|row.flags&0x20!=0),"known_utc_manual_stop":verified&&fresh&&matches!(board,Board::ActuatorBoard|Board::ValveBoard|Board::FlightComputer)&&readback.is_some_and(|row|row.flags&0x40!=0),"recover":supported&&targeted_recovery_state(board).is_some(),"prepare_recover":prepare_recover,"resync":resync_capable,"reset_startup":supported},"resync_blocked_reason":resync_reason,"operation":operation,
            "result":readback.filter(|_|fresh).map(|row|row.result),"commissioning_required":fresh&&readback.is_some_and(|row|row.boot==u64::MAX||row.result==7),"first_uncertainty_reconcilable":reconcilable,"identity_kind":if reconcilable{"retained_first_uncertainty"}else if readback.is_some_and(|row|row.boot==u64::MAX){"commissioning_sentinel"}else if known.is_some(){"retained_generation"}else{"unknown"},
            "readback_status":readback_status,"message":message})
    }).collect::<Vec<_>>();
    let mode = crate::station_mode::snapshot();
    let current = mode
        .effective_mode
        .map(|mode| serde_json::to_value(mode).unwrap())
        .unwrap_or_else(|| Value::String("unknown".into()));
    let build = serde_json::to_value(mode.local_build_mode).unwrap();
    Json(json!({"version":1,"backend_instance":hex(&identity),"principal":{"username":principal.username,"context":principal_context(&identity,&headers,&principal)},"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state)),"flight_state":state.local_flight_state_snapshot().network() as u8,"flight_state_label":state.local_flight_state_snapshot().network().label(),"fill_phase":crate::mission_phase::fill_phase(state.local_flight_state_snapshot()),"fill_phase_label":crate::mission_phase::fill_phase(state.local_flight_state_snapshot()).map(crate::mission_phase::detailed_label),"fc_phase":state.fc_phase.dto(crate::telemetry_task::get_current_timestamp_ms()),"automatic_actions_inhibited":state.launch_history.lock().unwrap().automatic_actions_inhibited(),
        "clock":{"network_utc_available":network_utc_available,"required_for_recovery":true},
        "permissions":{"query":primary,"recover":can_recover,"reset_startup":can_reset_startup,"change_mode":false},"reset_startup_blocked_reason":reset_startup_blocked,"recover_blocked_reason":recover_blocked,"av_bay_status_queries_paused":av_bay_paused,
        "resync_target_state":resync_target_state,"resync_target_label":resync_target_state.map(phase_label),
        "reset_startup_policy":reset_startup_policy,
        "confirmation":confirmation,"host_recovery":host_pending.map(|pending|json!({"unsatisfied":board_names(pending_blocking.unsatisfied & 0x7f),"absent":board_names(pending_blocking.unsatisfied & pending_blocking.absent),"pending":!pending.published,"verified":pending.verified,"publication_acknowledged":pending.published,"targets":pending.targets.iter().map(|target|target.board.as_str()).collect::<Vec<_>>()})),
        "station_recovery":{"latched":coordinator::station_recover::latched(&state),"available":station_recovery_blocked.is_none(),"blocked_reason":station_recovery_blocked,"target_state_label":crate::mission_phase::detailed_label(coordinator::station_recover::target_state())},
        "rejected_statuses":rejected_statuses,"last_rejection":last_rejection,
        "mode_capability":{"current":current,"build_mode":build,"supported_modes":["normal","hitl","test_fire","testing"],"runtime_switch_supported":true,"requires_restart":[],"message":"One backend holds every mode; it switches in process from Station mode settings while the station is idle. Only a Simulation change restarts the backend."},"boards":boards,"operation":state.board_recovery.coordinator.operation()})).into_response()
}
