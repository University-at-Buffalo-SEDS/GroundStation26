//! Quiescing: pending-command blockers, SDK pending waits and finishing pending work.

use super::*;

/// True while the SDK still holds one of this exchange's RECOVER copies (the
/// original or a poll) awaiting its receipt.
pub(super) fn recover_copy_pending(
    router: &sedsnet::router::Router,
    exchange: &super::super::exchange::Exchange,
) -> bool {
    router
        .export_reliable_pending_stats()
        .iter()
        .any(|row| exchange.owns(row.packet_id))
}
/// "Reset RF, FC; refused by VB (reason)" when some boards were reset and
/// others were not, from the operation's `board_results`.
pub(super) fn partial_reset_message(operation: &Value, failure: &str) -> Option<String> {
    let rows = operation["board_results"].as_array()?;
    let with = |status: &str| {
        rows.iter()
            .filter(|row| row["result"] == status)
            .map(|row| row["board"].as_str().unwrap_or("?").to_string())
            .collect::<Vec<_>>()
    };
    let reset = with("reset");
    // Only a genuinely partial reset is reported this way. When every board
    // was reset the failure came later (publication, final readback): keep
    // its own reason.
    if reset.is_empty() || reset.len() == rows.len() {
        return None;
    }
    let refused = rows
        .iter()
        .filter(|row| row["result"] == "refused")
        .map(|row| {
            format!(
                "{} ({})",
                row["board"].as_str().unwrap_or("?"),
                row["detail"].as_str().unwrap_or(failure)
            )
        })
        .collect::<Vec<_>>();
    let unreached = with("not_attempted");
    let mut message = format!("Partly reset: {} reset to Startup.", reset.join(", "));
    if !refused.is_empty() {
        message.push_str(&format!(" Not reset: {}.", refused.join("; ")));
    }
    if !unreached.is_empty() {
        message.push_str(&format!(" Not reached: {}.", unreached.join(", ")));
    }
    message.push_str(" Run Reset all again to finish the remaining boards.");
    Some(message)
}
#[cfg(test)]
#[test]
fn a_failure_after_every_board_reset_keeps_its_own_reason() {
    let all = json!({"board_results": BOARDS.iter().map(|b| json!({"board": b.sender_id(), "result": "reset", "detail": null})).collect::<Vec<_>>()});
    assert_eq!(
        partial_reset_message(&all, "Final readback timed out"),
        None
    );
    let mut partial = all.clone();
    partial["board_results"][4]["result"] = json!("refused");
    partial["board_results"][4]["detail"] = json!("STALE");
    let message = partial_reset_message(&partial, "x").unwrap();
    assert!(message.contains("Not reset: VB (STALE)"), "{message}");
}
/// True when the operation reset no board (or recorded no per-board result).
pub(super) fn operation_reset_nothing(operation: Option<&Value>) -> bool {
    operation
        .and_then(|operation| operation["board_results"].as_array())
        .is_none_or(|rows| rows.iter().all(|row| row["result"] != "reset"))
}
/// The boards a recovery touches. In-flight control work blocks it only when
/// that work is owed to one of these boards, or to a board the station cannot
/// name; work owed only to other boards cannot race this recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::board_recovery) struct QuiesceScope {
    /// Bit i is `BOARDS[i]` (RF FC PB AB VB GB DAQ).
    pub(super) targets: u8,
}
/// RF, FC and PB.
pub(super) const AV_BAY_MASK: u8 = 0b000_0111;
impl QuiesceScope {
    pub(super) fn of(targets: &[Target]) -> Self {
        Self {
            targets: targets.iter().fold(0, |mask, target| {
                mask | index(target.board).map_or(0, |i| 1 << i)
            }),
        }
    }
    #[cfg(test)]
    pub(in crate::board_recovery) const ALL: Self = Self { targets: 0x7f };
    #[cfg(test)]
    pub(in crate::board_recovery) const FILL: Self = Self {
        targets: 0x7f & !AV_BAY_MASK,
    };
    #[cfg(test)]
    pub(in crate::board_recovery) fn boards(boards: &[Board]) -> Self {
        Self {
            targets: boards
                .iter()
                .fold(0, |mask, board| mask | index(*board).map_or(0, |i| 1 << i)),
        }
    }
    pub(super) fn av_bay(self) -> bool {
        self.targets & AV_BAY_MASK != 0
    }
    /// The targets plus the relay that carries station traffic to them: the
    /// RF Board for the AV bay and the Gateway Board for the fill boards. A
    /// frame still retrying to a relay is re-served to the boards behind it,
    /// so it affects them as well.
    pub(super) fn with_relays(self) -> Self {
        const RF: u8 = 1 << 0;
        const GB: u8 = 1 << 5;
        let mut targets = self.targets;
        if self.targets & AV_BAY_MASK != 0 {
            targets |= RF;
        }
        if self.targets & !AV_BAY_MASK & 0x7f != 0 {
            targets |= GB;
        }
        Self { targets }
    }
    pub(super) fn contains(self, board: Board) -> bool {
        index(board).is_some_and(|i| self.targets & (1 << i) != 0)
    }
}
/// Reliable types that only ever travel to the AV bay.
pub(super) const AV_BAY_ONLY_TYPES: &[&str] =
    &["FLIGHT_COMMAND", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"];
/// Control types whose late delivery cannot move an output or undo the
/// recovery unsafely: phase and settings publications (the newest value wins
/// and the board deduplicates a copy it already holds), ABORT (fail-safe: a
/// late copy only aborts the board again, which its readback then shows) and
/// earlier recovery queries and requests (bound to an older nonce and epoch,
/// which the board refuses). A recovery waits a short time for these and then
/// supersedes any copy still owed to its own boards instead of waiting on a
/// board that never acknowledges. Output commands (valve, actuator, flight)
/// are never superseded: recovery waits for them to be delivered or expire.
pub(super) const SUPERSEDABLE_TYPES: &[&str] = &[
    "FLIGHT_STATE",
    "BOARD_RECOVERY_REQUEST",
    "AB_FILL_DRIVE_SETTINGS",
    "AV_BAY_UNDERGLOW",
    "FLIGHT_BUZZER",
    "DAQ_LOADCELL_CALIBRATION",
    "DAQ_KG50_CALIBRATION",
    "DAQ_LOG_CLOCK",
    "DAQ_THERMAL_CALIBRATION",
    "DAQ_FILTER_CALIBRATION",
    "DAQ_KG50_INPUT",
    "DAQ_MCP_REFERENCE",
    "DAQ_SD_RETRY",
];
/// How long a recovery waits for supersedable control work owed to its own
/// boards before superseding it. Short, so the board's PREPARE query (15 s)
/// is still fresh when its request goes out.
pub(super) const SUPERSEDE_AFTER: Duration = Duration::from_secs(3);
/// A supersedable frame retransmitted at least this many times without an
/// acknowledgement is stale at once, however long this recovery has waited.
pub(super) const STALE_RETRIES: u32 = 8;
/// ABORT is fail-safe if it arrives late, but every copy a board receives can
/// advance its abort epoch, which makes a recovery prepared against the old
/// epoch stale. Recovery therefore waits for an ABORT to be delivered or to
/// exhaust its retries (17 x 250 ms) and supersedes it only after QUIESCE_TTL;
/// PREPARE also waits up to this long before taking its fresh queries.
pub(super) const ABORT_DRAIN: Duration = Duration::from_secs(6);
/// The board an end-to-end pending destination names. SEDSnet keys
/// destinations by `hash_bytes_u64(0x517C_C1B7_2722_0A95, sender)`, or by the
/// compact address for an `@addr:` sender; a test pins this against a live
/// router so an SDK change cannot silently break the attribution.
pub(crate) fn pending_destination_board(
    router: &sedsnet::router::Router,
    owner: u64,
) -> Option<Board> {
    const SENDER_HASH_SEED: u64 = 0x517C_C1B7_2722_0A95;
    let named = BOARDS.into_iter().find(|board| {
        sedsnet::packet::hash_bytes_u64(SENDER_HASH_SEED, board.sender_id().as_bytes()) == owner
    });
    named.or_else(|| {
        let address = u32::try_from(owner).ok()?;
        let peer = router.resolve_address(address)?;
        Board::from_sender_id(crate::types::canonical_sender_id(peer.hostname.as_ref()))
    })
}
/// Control work still in flight that blocks a recovery of the scope's boards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::board_recovery) enum Blocker {
    /// A frame a link writer still owns.
    Link(&'static str),
    /// The SDK core is busy, so pending work is unknown.
    RouterBusy,
    /// An undelivered reliable frame owed to `boards` (scope targets) or,
    /// when `unnamed`, to a board the station cannot name.
    Frame {
        name: &'static str,
        boards: u8,
        unnamed: bool,
        retries: u32,
        supersedable: bool,
    },
}
impl Blocker {
    /// Superseded once the recovery has waited this long; never when None.
    pub(super) fn supersede_after(&self) -> Option<Duration> {
        match self {
            // Already retransmitted this often without an acknowledgement
            // (about 2 s at the 250 ms retry period): stale now.
            Self::Frame {
                supersedable: true,
                retries,
                ..
            } if *retries >= STALE_RETRIES => Some(Duration::ZERO),
            Self::Frame {
                supersedable: true, ..
            } => Some(SUPERSEDE_AFTER),
            Self::Frame { name: "ABORT", .. } => Some(QUIESCE_TTL),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn supersedable(&self) -> bool {
        matches!(
            self,
            Self::Frame {
                supersedable: true,
                ..
            }
        )
    }
    pub(super) fn is_abort(&self) -> bool {
        matches!(self, Self::Frame { name: "ABORT", .. })
    }
    pub(in crate::board_recovery) fn message(&self) -> String {
        match self {
            Self::Link(link) => format!(
                "A control frame is still being written on the {link}; recovery waits until it is written, and sends nothing to the boards before then."),
            Self::RouterBusy => "The network router stayed busy, so recovery could not confirm that no control frame is still owed to these boards. Try again in a moment.".into(),
            Self::Frame { name, boards, unnamed, .. } => {
                let mut owed = BOARDS.iter().enumerate()
                    .filter(|(i, _)| boards & (1 << i) != 0)
                    .map(|(_, board)| board.sender_id().to_string())
                    .collect::<Vec<_>>();
                if *unnamed { owed.push("a board the station cannot name".into()); }
                format!(
                    "The network still has an undelivered {name} frame for {}; recovery waits until it is delivered or expires, and sends nothing to the boards before then. Check that board's link, then retry.",
                    owed.join(", "))
            }
        }
    }
}
/// Whether a link writer can reach any target: from the live route table, or,
/// for a target with no route on any side, from where that board normally sits.
pub(super) fn link_reaches_targets(
    state: &AppState,
    router: &sedsnet::router::Router,
    scope: QuiesceScope,
    side_name: &str,
) -> bool {
    let topology = router.export_topology();
    let mut routed = 0u8;
    let mut on_side = false;
    for route in &topology.routes {
        for (at, board) in BOARDS.iter().enumerate() {
            if !scope.contains(*board) {
                continue;
            }
            let names = |sender: &str| state.board_from_network_sender(sender) == Some(*board);
            if route.announcers.iter().any(|peer| {
                names(&peer.sender_id) || peer.routers.iter().any(|node| names(&node.sender_id))
            }) {
                routed |= 1 << at;
                on_side |= route.side_name == side_name;
            }
        }
    }
    let unrouted = scope.targets & !routed;
    on_side
        || match side_name {
            "rocket_comms" => unrouted & AV_BAY_MASK != 0,
            _ => unrouted & !AV_BAY_MASK != 0,
        }
}
/// Control work still owed to the scope's boards, if any.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
#[cfg(test)]
pub(super) static ABORT_DRAIN_HOLD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// Test only: an ABORT stays pending (a quiesce blocker) until dropped.
#[cfg(test)]
pub(in crate::board_recovery) fn abort_drain_hold_for_test(_state: &AppState) -> impl Drop {
    struct Hold;
    impl Drop for Hold {
        fn drop(&mut self) {
            ABORT_DRAIN_HOLD.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    ABORT_DRAIN_HOLD.store(true, std::sync::atomic::Ordering::Release);
    Hold
}
pub(in crate::board_recovery) fn quiesce_blockers(
    state: &AppState,
    router: &sedsnet::router::Router,
    scope: QuiesceScope,
) -> Vec<Blocker> {
    let ledger = |state: &AppState| {
        let mut out = Vec::new();
        if state.has_pending_umbilical_control_tx()
            && link_reaches_targets(state, router, scope, "umbilical_comms")
        {
            out.push(Blocker::Link("umbilical link to the fill boards"));
        }
        if state.has_pending_radio_control_tx()
            && link_reaches_targets(state, router, scope, "rocket_comms")
        {
            out.push(Blocker::Link("AV-bay radio link"));
        }
        out
    };
    let mut blockers = ledger(state);
    #[cfg(test)]
    if ABORT_DRAIN_HOLD.load(std::sync::atomic::Ordering::Acquire) {
        blockers.push(Blocker::Frame {
            name: "ABORT",
            boards: scope.targets,
            unnamed: false,
            retries: 0,
            supersedable: false,
        });
    }
    let mut rows = None;
    let affected = scope.with_relays();
    for name in crate::telemetry_task::RECOVERY_CONTROL_TYPES {
        if !scope.av_bay() && AV_BAY_ONLY_TYPES.contains(name) {
            continue;
        }
        let ty = crate::telemetry_schema::data_type(name);
        match crate::abort_retirement::try_has_pending_reliable_tx_type(router, ty) {
            Ok(false) => continue,
            Err(_) => {
                blockers.push(Blocker::RouterBusy);
                continue;
            }
            Ok(true) => {}
        }
        let rows = rows.get_or_insert_with(|| router.export_reliable_pending_stats());
        let mut boards = 0u8;
        let mut retries = 0u32;
        // A retired automatic ABORT is never sent again: it owes nothing.
        let typed = rows
            .iter()
            .filter(|row| {
                row.data_type == ty && !crate::abort_retirement::is_retired(router, row.packet_id)
            })
            .collect::<Vec<_>>();
        // Pending in the SDK but not yet a tracked end-to-end delivery: its
        // destinations are unknown.
        let mut unnamed = typed.is_empty();
        for row in typed {
            let mut owed = row.pending_destinations.is_empty();
            for owner in &row.pending_destinations {
                match pending_destination_board(router, *owner) {
                    Some(board) if affected.contains(board) => {
                        boards |= 1 << index(board).unwrap();
                        owed = true;
                    }
                    Some(_) => {}
                    None => unnamed = true,
                }
            }
            unnamed |= row.pending_destinations.is_empty();
            if owed {
                retries = retries.max(row.retries);
            }
        }
        if boards != 0 || unnamed {
            blockers.push(Blocker::Frame {
                name,
                boards,
                unnamed,
                retries,
                supersedable: SUPERSEDABLE_TYPES.contains(name),
            });
        }
    }
    if !blockers.is_empty() {
        return blockers;
    }
    // Close the SDK→physical ownership handoff window.
    ledger(state)
}
#[cfg(test)]
pub(super) fn sdk_pending_reason(
    state: &AppState,
    router: &sedsnet::router::Router,
    scope: QuiesceScope,
) -> Option<String> {
    quiesce_blockers(state, router, scope)
        .first()
        .map(Blocker::message)
}
#[cfg(test)]
pub(super) fn sdk_pending(state: &AppState, router: &sedsnet::router::Router) -> bool {
    sdk_pending_reason(state, router, QuiesceScope::ALL).is_some()
}
/// Operation messages are `&'static str`; refusal texts repeat (one per
/// frame type and board set), so each distinct text is leaked only once.
pub(super) fn intern(text: String) -> &'static str {
    static SEEN: std::sync::OnceLock<Mutex<std::collections::HashSet<&'static str>>> =
        std::sync::OnceLock::new();
    let mut seen = SEEN.get_or_init(Default::default).lock().unwrap();
    if let Some(found) = seen.get(text.as_str()) {
        return found;
    }
    let leaked: &'static str = Box::leak(text.into_boxed_str());
    seen.insert(leaked);
    leaked
}
/// Wait until no control work is owed to the scope's boards. Supersedable
/// work still owed after `SUPERSEDE_AFTER` is superseded (logged and shown
/// to the operator) instead of holding the recovery; anything else fails
/// after `QUIESCE_TTL` with a reason that names the frame and its boards.
pub(super) async fn wait_sdk(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    token: Token,
    scope: QuiesceScope,
) -> Result<(), &'static str> {
    let start = WallInstant::now();
    loop {
        if !origin_current(state, token) {
            return Err("Recovery generation, Stop or newer manual control changed");
        }
        let blockers = quiesce_blockers(state, router, scope);
        if blockers.is_empty() {
            return if origin_current(state, token) {
                Ok(())
            } else {
                Err("Recovery generation, Stop or newer manual control changed")
            };
        }
        let elapsed = start.elapsed();
        if blockers.iter().all(|b| {
            b.supersede_after()
                .is_some_and(|after| elapsed > network_wait(after))
        }) {
            let text = blockers
                .iter()
                .map(Blocker::message)
                .collect::<Vec<_>>()
                .join(" ");
            log::warn!(
                "Recovery superseded undelivered control work owed to its boards after {} ms: {blockers:?}",
                elapsed.as_millis()
            );
            state.add_notification(format!(
                "Recovery went ahead without waiting longer for control frames the boards never acknowledged; the recovery's own request supersedes them. {text}"));
            return if origin_current(state, token) {
                Ok(())
            } else {
                Err("Recovery generation, Stop or newer manual control changed")
            };
        }
        if elapsed > network_wait(QUIESCE_TTL) {
            let blocker = blockers
                .iter()
                .find(|b| b.supersede_after().is_none())
                .unwrap_or(&blockers[0]);
            log::warn!(
                "Recovery refused after {} ms: control work still owed to its boards: {blockers:?}; reliable pending: {:?}",
                elapsed.as_millis(),
                router.export_reliable_pending_stats()
            );
            return Err(intern(blocker.message()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
/// Finish an unpublished pending recovery once every one of its boards has a
/// fresh verified readback that is healthy, not aborted, in Startup or Idle,
/// with the same boot and the same or a newer recovery epoch than its target
/// (`pending_target_satisfied`). This is how the station leaves a failed Reset
/// all whose boards nevertheless read back healthy, and the last step after
/// the operator recovered the remaining boards one at a time. It runs only
/// while no recovery is running or being confirmed, sends nothing to any
/// board and claims no reset: a real Launch attempt keeps Launch locked
/// (in HITL `try_release_launch_lock` then releases it once the station is
/// ready). Returns true when it finished the recovery.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn complete_satisfied_pending(state: &Arc<AppState>) -> bool {
    let Ok(names) = finish_pending(state, 0) else {
        return false;
    };
    log::info!("Unfinished board recovery finished: {names} read back healthy");
    state.add_notification(format!(
        "Board recovery finished: {names} now read back healthy, not aborted, in Startup or Idle. Commands are available again."));
    true
}
/// Shared by the automatic finish and the explicit operator waiver. Every
/// target the current mode expects must be satisfied by a fresh verified
/// readback, except boards in `waived`, which must still be absent from the
/// network (not seen within `BOARD_SEEN_TIMEOUT_MS`) when the journal is
/// written. Returns the pending targets' board names.
pub(super) fn finish_pending(state: &Arc<AppState>, waived: u8) -> Result<String, &'static str> {
    if crate::rrls::is_rrls() || state.shutdown_requested.load(Ordering::Acquire) {
        return Err("Recovery can only be finished on the primary station");
    }
    let pending = state
        .launch_history
        .try_lock()
        .ok()
        .and_then(|history| history.recovery_pending())
        .filter(|p| !p.published);
    if pending.is_none() {
        return Err("No unfinished board recovery");
    }
    let blockers = super::super::pending_blockers(state);
    if blockers.unsatisfied & !(waived & blockers.absent) != 0 {
        return Err("A board of the unfinished recovery is not healthy yet");
    }
    let Some(router) = state.topology_router.get() else {
        return Err("Router unavailable");
    };
    let topology = router.export_topology();
    // Serialize with PREPARE/CONFIRM and any running operation.
    let Ok(control) = state.board_recovery.coordinator.0.try_lock() else {
        return Err("Board recovery is busy");
    };
    if control.shutdown_closed
        || control
            .ticket
            .as_ref()
            .is_some_and(|ticket| ticket.created.elapsed() < CONFIRM_TTL)
        || control
            .operation
            .as_ref()
            .is_some_and(|value| value["completed"] == false)
    {
        return Err("A board recovery is being prepared or is running");
    }
    let Ok(proxy) = crate::command_proxy::begin_primary_recovery() else {
        return Err("Proxy owner busy");
    };
    if proxy.as_ref().is_some_and(|p| !p.is_quiescent()) {
        return Err("Proxy traffic still in flight");
    }
    // Sampled before the dispatch gate; the waived boards must stay absent.
    let present = crate::board_abort::present_mask(state);
    let now = Stamp::now();
    let finished = crate::gse::reset_generation::finish_satisfied_recovery(state, |pending| {
        let Ok(inner) = state.board_recovery.inner.try_lock() else {
            return false;
        };
        let blockers = super::super::pending_blockers_from(
            &pending.targets,
            present,
            super::super::expected_boards(),
            |at, board, target| {
                super::super::pending_target_satisfied(
                    board,
                    target,
                    inner.values[at].as_ref(),
                    endpoint_verified(state, board, &topology),
                    now,
                )
            },
        );
        blockers.unsatisfied & !(waived & blockers.absent) == 0
    });
    drop(control);
    finished?;
    if let Some(proxy) = proxy {
        let nonce = crate::command_proxy::recovery::Barrier::prepare_reopen_nonce();
        if let Ok(mut owner) = proxy.try_prepare_reopen(nonce) {
            owner.commit();
        }
    }
    crate::sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
    Ok(pending
        .map(|p| {
            p.targets
                .iter()
                .map(|t| t.board.clone())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default())
}
#[derive(serde::Deserialize)]
pub(crate) struct FinishWithoutAbsentRequest {
    /// The absent boards the operator confirmed leaving out, exactly as the
    /// status endpoint names them (`host_recovery.absent`).
    pub(super) boards: Vec<String>,
    pub(super) confirm: bool,
}
/// Explicit administrator waiver: finish an unfinished recovery whose every
/// present target reads back healthy, leaving out boards that have not been
/// on the network for `BOARD_SEEN_TIMEOUT_MS`. Nothing is sent to any board.
/// The request must name exactly the absent boards, and the waiver is
/// recorded in the launch journal. A board left out that comes back aborted
/// still blocks Launch through the Abort roster.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) async fn finish_without_absent(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<FinishWithoutAbsentRequest>,
) -> Response {
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            Json(json!({"error":"finish_without_absent_refused","message":message})),
        )
            .into_response()
    };
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if principal.anonymous || !principal.is_admin() {
        return refuse(
            StatusCode::FORBIDDEN,
            "Only an administrator can finish a recovery without absent boards.",
        );
    }
    if !request.confirm {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Confirm leaving out the absent boards.",
        );
    }
    let blockers = super::super::pending_blockers(&state);
    let absent = blockers.unsatisfied & blockers.absent;
    let present_blocking = blockers.unsatisfied & !blockers.absent;
    if present_blocking != 0 {
        return refuse(
            StatusCode::CONFLICT,
            &format!(
                "{} on the network still need recovery. Recover them first.",
                super::super::board_names(present_blocking).join(", ")
            ),
        );
    }
    if absent == 0 {
        return refuse(
            StatusCode::CONFLICT,
            "No absent board holds the unfinished recovery.",
        );
    }
    let mut named = request.boards.clone();
    named.sort();
    named.dedup();
    let mut expected = super::super::board_names(absent)
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    expected.sort();
    if named != expected {
        return refuse(
            StatusCode::CONFLICT,
            &format!(
                "The absent boards are now {}. Review and confirm again.",
                expected.join(", ")
            ),
        );
    }
    let actor = principal.username.clone().unwrap_or_default();
    let names = match finish_pending(&state, absent) {
        Ok(names) => names,
        Err(message) => return refuse(StatusCode::CONFLICT, message),
    };
    let waived = expected.join(", ");
    if let Err(error) = state.launch_history.lock().unwrap().record_recovery_waiver(
        crate::telemetry_task::get_current_timestamp_ms() as u64,
        &actor,
        expected.clone(),
    ) {
        log::error!("Recording the recovery waiver for {waived} failed: {error:#}");
    }
    log::warn!("Board recovery ({names}) finished by {actor} without absent boards: {waived}");
    state.add_notification(format!(
        "Board recovery finished by {actor} without {waived} (not on the network). Commands are available again. Recover {waived} when they return."));
    Json(json!({"finished":true,"waived":expected,"targets":names})).into_response()
}
