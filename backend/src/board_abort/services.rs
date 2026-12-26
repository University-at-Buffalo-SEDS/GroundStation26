//! Required-board masks, raw observation, publish and query services, and the status route.

use super::*;

pub(crate) fn required_unknown_mask(state: &AppState, unknown: u8) -> u8 {
    if crate::rrls::is_rrls() {
        return unknown
            & crate::primary_mirror::board_history_required_scope(state).unwrap_or(0x7f);
    }
    crate::history_policy::uncertain_launch_blockers(
        unknown,
        if crate::runtime_mode::is_test_fire() {
            crate::history_policy::LaunchScope::TestFire
        } else {
            crate::history_policy::LaunchScope::Flight
        },
        crate::runtime_mode::is_hitl(),
        state.board_state_proof_enforced(),
    )
}
/// Inspect only after actual control/receiver/observer owners have joined and
/// outside application locks. Unknown ownership never earns a Clean receipt.
pub(crate) fn shutdown_stop_quiesced(state: &AppState) -> bool {
    if state.manual_abort_intent.epoch() == u64::MAX
        || state.deferred_abort.manual_epoch() == u64::MAX
        || state.manual_abort_intent.pending_epoch().is_some()
        || state.deferred_abort.manual_pending()
    {
        return false;
    }
    state.topology_router.get().is_some_and(|router| {
        !crate::abort_retirement::has_pending_reliable_tx_type(
            router,
            crate::telemetry_schema::data_type("ABORT"),
        )
    })
}
pub(crate) fn required_mask(state: &AppState) -> u8 {
    if crate::rrls::is_rrls() {
        return crate::primary_mirror::board_required_state_mask(state).unwrap_or(0x7f);
    }
    if !state.board_state_proof_enforced() {
        return 0;
    }
    BOARDS.into_iter().enumerate().fold(0, |mask, (i, b)| {
        mask | if state.board_required_for_progression(b) {
            1 << i
        } else {
            0
        }
    })
}
pub(crate) fn observe_raw(state: &AppState, packet: &sedsnet::packet::Packet) {
    if packet.data_type() != crate::telemetry_schema::data_type("FLIGHT_STATE")
        || packet.payload().len() != 1
    {
        return;
    }
    let Some(board) = state
        .board_from_network_sender(packet.sender().as_ref())
        .filter(|b| index(*b).is_some())
    else {
        return;
    };
    let Some(value) = crate::types::u8_to_flight_state(packet.payload()[0]) else {
        return;
    };
    if crate::runtime_mode::is_testing()
        && crate::testing_board_lifecycle::retired_model_abort_state(board, packet)
    {
        return;
    }
    // A board reporting Startup rebooted or was reset, which is what the lock asks for.
    if value == FlightState::Startup {
        state.board_abort.clear_unreset(1 << index(board).unwrap());
    }
    if value == FlightState::Aborted {
        state.board_abort.observe_abort(
            board,
            Instant::now(),
            crate::telemetry_task::get_current_timestamp_ms(),
        );
    } else {
        let i = index(board).unwrap();
        if state.board_abort.masks().0 & (1 << i) != 0 {
            state.board_abort.request_queries(1 << i);
        }
    }
}
pub(crate) fn launch_command(name: &str) -> bool {
    matches!(
        name,
        "Launch" | "GroundStationLaunch" | "AdvanceFlightState" | "RewindFlightState"
    )
}
/// The board that drives a manual valve or actuator output.
pub(super) fn output_board(cmd: &str) -> Option<Board> {
    match cmd {
        "Pilot" | "NormallyOpen" | "Dump" => Some(Board::ValveBoard),
        "Igniter" | "Nitrogen" | "Nitrous" | "NitrogenClose" | "NitrousClose"
        | "RetractPlumbing" | "IgniterSequence" => Some(Board::ActuatorBoard),
        _ => None,
    }
}
pub(crate) fn block_policy(state: &AppState, policy: &mut crate::sequences::ActionPolicyMsg) {
    let reason = blocked_message(state).or_else(|| {
        if crate::rrls::is_rrls() {
            return None;
        }
        let gate = crate::actuator_plumbing::retraction_gate(state);
        (!gate.allowed).then_some(gate.message)
    });
    if !crate::rrls::is_rrls() {
        let fire_reason = if crate::gse::turbocharge_active_nowait(state) {
            Some(crate::gse::TURBOCHARGE_UNFINISHED_MESSAGE)
        } else {
            // Presentation only; launch admission rechecks under the lock.
            state
                .launch_history
                .try_lock()
                .ok()
                .and_then(|history| crate::gse::launch_journal_block(&history))
        };
        if let Some(fire_reason) = fire_reason {
            for control in &mut policy.controls {
                if matches!(control.cmd.as_str(), "Launch" | "GroundStationLaunch") {
                    control.enabled = false;
                    control.disabled_reason = Some(fire_reason.into());
                    control.blink = crate::sequences::BlinkMode::None;
                }
            }
        }
    }
    // A board that reports Abort drains valve and actuator commands until Reset all boards (VB main_thread.c,
    // AB main_task.c). Refuse those presses with that reason instead of sending them to be dropped.
    let aborted = state.board_abort.launch_abort_mask(state);
    for control in &mut policy.controls {
        if let Some(board) = output_board(&control.cmd)
            && index(board).is_some_and(|i| aborted & (1 << i) != 0)
        {
            control.enabled = false;
            control.disabled_reason = Some(format!(
                "{} reports Abort and ignores {} until Reset all boards.",
                board.as_str(),
                control.cmd
            ));
            control.blink = crate::sequences::BlinkMode::None;
        }
    }
    // The latched station Abort outlives a per-board recovery and drops every
    // fill-side output except its safe direction until Reset all boards.
    for control in &mut policy.controls {
        if control.enabled
            && let Some(reason) = crate::gse::abort_latch_output_refusal(state, &control.cmd)
        {
            control.enabled = false;
            control.disabled_reason = Some(reason.into());
            control.blink = crate::sequences::BlinkMode::None;
        }
    }
    if let Some(reason) = reason {
        for control in &mut policy.controls {
            if launch_command(&control.cmd) {
                control.enabled = false;
                control.disabled_reason = Some(reason.clone());
                control.blink = crate::sequences::BlinkMode::None;
            }
        }
    }
}
/// Boards heard from within the board-seen timeout. Taken before the register
/// lock and never waits: a busy status table counts as present, so contention
/// keeps an Abort blocking rather than releasing it.
pub(crate) fn present_mask(state: &AppState) -> u8 {
    known_present_mask(state).unwrap_or(u8::MAX)
}
/// `present_mask` when it is known: None on an RRLS (no local board
/// presence) or while the status table is busy.
pub(crate) fn known_present_mask(state: &AppState) -> Option<u8> {
    // RRLS mirrors the primary's Abort rows and has no local board presence.
    if crate::rrls::is_rrls() {
        return None;
    }
    let Ok(status) = state.board_status.try_lock() else {
        return None;
    };
    let now = Instant::now();
    Some(BOARDS.iter().enumerate().fold(0, |mask, (i, board)| {
        let seen = status
            .get(board)
            .and_then(|row| row.last_seen_instant)
            .is_some_and(|at| {
                now.checked_duration_since(at)
                    .is_none_or(|age| age <= ABORT_PRESENCE_TTL)
            });
        if seen { mask | (1 << i) } else { mask }
    }))
}
pub(crate) fn snapshot_for_state(state: &AppState) -> Snapshot {
    let required = required_mask(state)
        | required_unknown_mask(state, state.board_abort.history_snapshot().unknown);
    let mut value = state.board_abort.snapshot(required);
    if !crate::rrls::is_rrls() {
        // RRLS projects the primary's verdict and has no local board presence.
        let blocking = state.board_abort.launch_abort_mask(state);
        let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
        for error in &mut value.active_errors {
            let Some(i) = BOARDS
                .iter()
                .position(|board| board.sender_id() == error.board)
            else {
                continue;
            };
            if blocking & (1 << i) == 0 && scope & (1 << i) != 0 {
                error.launch_blocking = false;
                error.message = format!(
                    "{} last reported Abort and is not on the network. It does not block Launch.",
                    error.board_label
                );
            }
        }
        value.history_blocks_launch = !crate::runtime_mode::is_hitl();
        value.abort_resends = state
            .abort_resend
            .active_resends()
            .filter(|count| *count > 0);
        if state.local_flight_state_snapshot() == crate::types::FlightState::Aborted {
            value.abort_progress = crate::abort_progress::snapshot(
                scope & (crate::board_abort::present_mask(state) | 0b111),
            );
        }
    }
    if !crate::rrls::is_rrls() {
        value.retraction = Some(crate::actuator_plumbing::retraction_gate(state));
    } else {
        value.retraction = crate::primary_mirror::retraction_presentation(state);
    }
    value
}
pub(crate) async fn publish_service(
    state: std::sync::Arc<AppState>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    loop {
        tokio::select! {biased;_=shutdown.recv()=>return,_=state.board_abort.changed.notified()=>{}}
        let snapshot = snapshot_for_state(&state);
        let _ = state.board_abort_tx.send(snapshot);
        state.broadcast_action_policy_snapshot();
        let authority = state.alert_conditions.authority();
        let (edges, incomplete) = state.board_abort.take_alert_edges();
        crate::alert_condition_runtime::observe_board_abort_edges(
            &state, &authority, &edges, incomplete,
        );
    }
}
/// Dedicated bounded drive/state observations keep control readiness independent
/// of an open Settings page. Every frame still traverses the existing nonce
/// correlation and original-source freshness checks. This emits QUERY only.
///
/// The one-second budget is timed like the read-only refresh: on the model
/// clock under the firmware simulator, whose bay runs many times slower than
/// real time, and on the wall clock on hardware.
#[derive(Default)]
pub(crate) struct ActuatorReadbackRefresh {
    pub(super) last: Option<crate::board_recovery::Stamp>,
}
impl ActuatorReadbackRefresh {
    pub(crate) fn poll(&mut self, state: &std::sync::Arc<AppState>) -> bool {
        let now = crate::board_recovery::Stamp::now();
        if self.last.is_some_and(|last| {
            now.checked_duration_since(last)
                .is_none_or(|age| age < Duration::from_secs(1))
        }) || crate::rrls::is_rrls()
            || !crate::board_recovery::coordinator::readonly_query_idle(state)
            || state
                .topology_router
                .get()
                .is_none_or(|router| router.sender().as_ref() != "GS")
        {
            return false;
        }
        let healthy = state
            .network_health
            .lock()
            .unwrap()
            .snapshot(now.wall(), crate::runtime_mode::is_test_fire())
            .iter()
            .any(|row| row.sender_id == "AB" && row.healthy);
        if !healthy {
            return false;
        }
        self.last = Some(now);
        // The board query verifies the dedicated discovered endpoint and keeps
        // any outstanding nonce alive. Do not probe legacy command endpoints.
        let board = crate::board_recovery::request_board_query(state, Board::ActuatorBoard)
            .status()
            == axum::http::StatusCode::OK;
        // The drive selection and the retraction's motion status have their
        // own nonces and dedup, and go to the actuator's plumbing endpoint.
        // A board query that is still outstanding or refused must not starve
        // them, or a running QD retraction goes unreported.
        let drive = crate::actuator_plumbing::request_drive_query(state).is_ok();
        let motion = crate::actuator_plumbing::request_motion_query(state).is_ok();
        board || drive || motion
    }
}
/// Read-only health refresh plus finite explicit-demand batches. All requests
/// share a two-second background cooldown; actuator control readbacks have a
/// separate one-second budget. Recovery still needs human intent.
pub(crate) async fn query_service(
    state: std::sync::Arc<AppState>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let mut refresh = crate::board_recovery::ReadonlyQueryRefresh::default();
    let mut actuator = ActuatorReadbackRefresh::default();
    let mut discovery = discovery_refresh::DiscoveryRefresh::default();
    let mut confirm = crate::board_recovery::abort_confirm::AbortConfirmRefresh::default();
    // AV-bay demand that waits while an Abort's umbilical readback is owed.
    let mut held_demand = 0u8;
    let mut retract_progress = crate::actuator_plumbing::ProgressPublisher::default();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {biased;_=shutdown.recv()=>return,_=state.board_abort.query_needed.notified()=>{},_=crate::board_recovery::abort_confirm::query_stream_retired()=>{},_=tick.tick()=>{}}
        if state.board_abort.take_abort_confirmation() {
            confirm.start();
            refresh.clear_av_bay_backoff();
        }
        let demand = state.board_abort.take_queries();
        // The QD control's countdown moves without a new board report.
        retract_progress.poll(&state);
        if crate::rrls::is_rrls()
            || !crate::board_recovery::coordinator::readonly_query_idle(&state)
        {
            continue;
        }
        // Prompt Abort readback goes first: the umbilical boards at once, the
        // AV-bay boards together from 600 ms after the press.
        let _ = confirm.poll(&state);
        let _ = confirm.poll_av_bay(&state);
        let holding = confirm.active();
        refresh.hold_av_bay(holding || confirm.av_bay_active());
        // AV-bay demand also waits while another AV-bay query is in the one
        // ordered stream, so it never queues a second one behind it.
        let av_bay_busy = state.topology_router.get().is_some_and(|router| {
            crate::board_recovery::abort_confirm::av_bay_query_in_flight(router)
        });
        let demand = if holding || av_bay_busy {
            held_demand |= demand & AV_BAY_MASK;
            demand & !AV_BAY_MASK
        } else {
            demand | std::mem::take(&mut held_demand)
        };
        let _ = discovery.poll(&state);
        let _ = actuator.poll(&state);
        for (i, board) in BOARDS.into_iter().enumerate() {
            if demand & (1 << i) == 0 {
                continue;
            }
            let _ = refresh.request(&state, board);
            tokio::select! {biased;_=shutdown.recv()=>return,_=tokio::time::sleep(Duration::from_millis(100))=>{}}
        }
        let _ = refresh.poll(&state);
        crate::board_recovery::coordinator::complete_satisfied_pending(&state);
        crate::board_recovery::try_release_launch_lock(&state);
    }
}
pub(crate) async fn get_status(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, crate::auth::Permission::ViewData).await
    {
        return response;
    }
    synchronize_stop_revision(&state);
    axum::Json(snapshot_for_state(&state)).into_response()
}
/// Explicit authenticated RRLS readiness demand, never periodic Observe.
/// Primary proof scope is independent of whether its own history was clean.
pub(crate) fn request_paired_readiness_queries(state: &AppState) -> Result<(), String> {
    if crate::rrls::is_rrls() || !crate::board_recovery::coordinator::manual_utc_idle(state) {
        return Err("Readiness scan requires idle primary recovery admission".into());
    }
    let scope = if !state.board_state_proof_enforced() {
        0
    } else if crate::runtime_mode::is_test_fire() {
        0x78
    } else {
        0x7f
    };
    state
        .board_abort
        .request_queries(scope | state.board_abort.masks().0);
    crate::actuator_plumbing::request_motion_query(state)
}
pub(crate) fn request_readiness_queries(state: &AppState) -> Result<(), String> {
    let mut mask = required_mask(state)
        | crate::ignition_pair::REQUIRED_MASK
        | state.board_abort.masks().0
        | required_unknown_mask(state, state.board_abort.history_snapshot().unknown);
    if crate::actuator_plumbing::retraction_gate(state).configured {
        mask |= 1 << index(Board::ActuatorBoard).unwrap();
    }
    state.board_abort.request_queries(mask);
    crate::actuator_plumbing::request_motion_query(state)
}
pub(crate) async fn refresh_status(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, crate::auth::Permission::ViewData).await
    {
        return response;
    }
    synchronize_stop_revision(&state);
    if crate::rrls::is_rrls() {
        if let Err(error) = crate::command_proxy::request_readiness_check().await {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, error).into_response();
        }
    } else {
        if let Err(error) = request_readiness_queries(&state) {
            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, error).into_response();
        }
    }
    (axum::http::StatusCode::ACCEPTED,axum::Json(serde_json::json!({"message":"Readiness check requested. Inspect fresh board states, then make a separate explicit Launch request. No Launch was sent.","snapshot":snapshot_for_state(&state)}))).into_response()
}
