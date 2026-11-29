//! Operator reset gating, verified startup and undeliverable-command tracking.

use super::*;

/// Status receipt is checked before the next sequence tick; never wait five
/// seconds to react to an incompatible supply opening during nitrous fill.
pub fn report_safety(state: &Arc<AppState>) {
    // Its typed controller checks fresh PT/outputs on the existing GSE tick.
    // Paused here is a proxy, never proof of a nitrous-fill session.
    if cold_flow::active(state) {
        return;
    }
    if !crate::runtime_mode::is_hitl() {
        let _claim = {
            let _dispatch = dispatch_gate();
            let Some(claim) =
                claim_operator_dispatch_under_gate(state, automatic_generation(state))
            else {
                return;
            };
            check_report_safety(state);
            claim
        };
        flush_effects(state);
        progress::flush(state);
    }
}
/// A retraction report counts only when stamped after the QD dispatch, both
/// ordered as network stamps (epoch, timestamp).
pub fn qd_confirmation(state: &AppState, sender: &str, key: u8, open: bool, source: Stamp) {
    if !crate::runtime_mode::is_hitl()
        && sender == crate::types::Board::ActuatorBoard.sender_id()
        && key == crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8
        && open
    {
        let mut rt = state.gse.lock().unwrap();
        if rt
            .operational
            .qd_dispatch_stamp
            .is_some_and(|sent| source > sent)
        {
            let now = rt.now();
            rt.operational.qd.confirm(now);
        }
    }
}
/// RRLS relays telemetry and shared settings but cannot change live operation.
pub(super) fn require_primary_operational_station() -> Result<(), (StatusCode, String)> {
    if crate::rrls::is_rrls() {
        Err((
            StatusCode::FORBIDDEN,
            "Live GSE operations are read-only on RRLS".into(),
        ))
    } else {
        Ok(())
    }
}
/// A sequence holding Paused has confirmed its valves closed and is waiting for
/// the operator, which is where a fill sits through a test fire. The reset is
/// the operator ending it, so only a sequence still moving valves blocks it.
pub(super) fn engine_blocks_operator_reset(rt: &Runtime) -> bool {
    rt.engine.active() && rt.engine.status.phase != Phase::Paused
}
pub(crate) fn verified_recovery_host_idle(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    if rt.engine.active() {
        return false;
    }
    if !crate::runtime_mode::is_hitl() && (rt.operational.running || state.gse.abort.in_flight()) {
        return false;
    }
    true
}
/// Explicit reset may retire host Launch metadata only after host work has
/// drained. Board completion is still verified by the recovery transaction. A
/// Launch waiting on its Valve Board, or the latch left by an earlier Stop, is
/// not work: this reset is the way out of both.
/// Plain-language reason `try_operator_reset_host_idle` is not Ok(true), for the operator.
/// Host work that blocks a reset or resync, from RAM owners only: never waits
/// on the network router, so a recovery in flight can recheck it.
pub(crate) fn operator_work_block_reason(state: &AppState) -> Option<String> {
    {
        let rt = state.gse.lock().unwrap();
        if engine_blocks_operator_reset(&rt) {
            return Some("A GSE sequence is running; pause or cancel it first.".into());
        }
        if cold_flow::runtime_active(&rt) {
            return Some("Cold flow is running; stop it first.".into());
        }
        if !crate::runtime_mode::is_hitl()
            && (rt.operational.running || state.gse.abort.in_flight())
        {
            return Some("An operation or automatic abort is still running.".into());
        }
    }
    if state.manual_abort_intent.pending_epoch().is_some() || state.deferred_abort.manual_pending()
    {
        return Some("A manual Abort is still being delivered.".into());
    }
    None
}
pub(crate) fn operator_reset_block_reason(state: &AppState) -> Option<String> {
    if let Some(reason) = operator_work_block_reason(state) {
        return Some(reason);
    }
    let Some(router) = state.topology_router.get() else {
        return Some("The hardware network router is not running.".into());
    };
    for name in [
        "ABORT",
        "VALVE_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_COMMAND",
    ] {
        match crate::abort_retirement::try_has_pending_reliable_tx_type(
            router,
            crate::telemetry_schema::data_type(name),
        ) {
            Ok(false) => {}
            Ok(true) => {
                return Some(format!(
                    "A {name} is still waiting for a board acknowledgement; wait for it to finish or time out."
                ));
            }
            Err(_) => return Some(ROUTER_CORE_BUSY.into()),
        }
    }
    None
}
/// A latched tank overpressure, at the station or freshly reported by the Valve
/// Board, is an active safety condition: a board Abort may still be protecting
/// the tank. Resync never clears an Abort while this holds.
// Safety catalog (About safety): board-resync. Keep backend/src/safety_catalog_rules.rs in step.
#[cfg(test)]
pub(crate) fn set_overpressure_latch_for_test(
    state: &AppState,
    latch: Option<overpressure::Latch>,
) {
    state.gse.overpressure.lock().latch = latch;
}
pub(crate) fn overpressure_holds_abort(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    let now = rt.now();
    rt.overpressure.latched() || rt.overpressure.board_owns(now)
}
/// Never waits behind the SDK owner. Err only while another thread holds the
/// SDK core, so nothing was decided; never a manual-command veto.
pub(crate) fn try_operator_reset_host_idle(
    state: &AppState,
) -> Result<bool, sedsnet::router::TryPendingTypeError> {
    if !operator_reset_host_idle_ram(state) {
        return Ok(false);
    }
    let Some(router) = state.topology_router.get() else {
        return Ok(false);
    };
    for name in [
        "ABORT",
        "VALVE_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_COMMAND",
    ] {
        if crate::abort_retirement::try_has_pending_reliable_tx_type(
            router,
            crate::telemetry_schema::data_type(name),
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Host work owners only (RAM), without the router's in-flight commands.
pub(crate) fn operator_reset_host_idle_ram(state: &AppState) -> bool {
    {
        let rt = state.gse.lock().unwrap();
        if engine_blocks_operator_reset(&rt) || cold_flow::runtime_active(&rt) {
            return false;
        }
        if !crate::runtime_mode::is_hitl()
            && (rt.operational.running || state.gse.abort.in_flight())
        {
            return false;
        }
    }
    !(state.manual_abort_intent.pending_epoch().is_some() || state.deferred_abort.manual_pending())
}
/// Called only by the closed verified Reset ALL owner after all seven boards
/// applied Startup. This does not publish state, reopen, or dispatch outputs.
pub(crate) fn prepare_verified_startup(state: &Arc<AppState>) -> Result<(), &'static str> {
    let mut rt = state.gse.lock().unwrap();
    if engine_blocks_operator_reset(&rt) {
        return Err("Sequence still active");
    }
    if !crate::runtime_mode::is_hitl() {
        if rt.operational.running || state.gse.abort.in_flight() {
            return Err("GSE owner still active");
        }
        rt.operational
            .saved
            .qualification
            .reset()
            .map_err(|_| "Qualification reset refused")?;
        rt.operational.saved.baseline = None;
        rt.operational.saved.fill_target_kg = None;
        rt.operational.saved.turbocharge = None;
        rt.operational.saved.turbocharge_binding = None;
        rt.operational.saved.pending_checklists.clear();
        rt.operational.saved.checklist_digest = None;
        rt.operational.saved.automatic_abort_claimed = false;
        rt.operational
            .persist()
            .map_err(|_| "Qualification persistence failed")?;
        crate::checklists::reset_sequence_completions()
            .map_err(|_| "Checklist reset persistence failed")?;
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
        rt.operational.qd_dispatch_stamp = None;
        rt.operational.startup_configured = true;
    }
    let config = rt.engine.config.clone();
    rt.engine = station_engine();
    rt.engine.config = config;
    rt.engine.config.dry_self_test_confirmed = false;
    rt.manual_control = false;
    rt.fill_trim = None;
    Ok(())
}
/// Margin past the reliable delivery span before a frame counts as
/// undeliverable: the span starts at the first copy, and under load a frame
/// can wait behind the air-turn gate before that copy goes.
pub(crate) const UNDELIVERABLE_MARGIN: std::time::Duration = std::time::Duration::from_secs(1);
/// A reliable command frame outstanding at least this long (from when the
/// station first saw it pending) counts as undeliverable rather than still in
/// delivery: the station's delivery span (crate::reliable_delivery_span,
/// 400 ms x 12 = 4.8 s) plus UNDELIVERABLE_MARGIN. One shared rule for Clear
/// GSE abort and the station mode switch.
pub(crate) fn undeliverable_after() -> std::time::Duration {
    crate::reliable_delivery_span() + UNDELIVERABLE_MARGIN
}
// First-seen times only: still valid if a panic interrupts an update, so a
// poisoned lock is taken over instead of failing Clear GSE abort.
pub(super) static DELIVERY_FIRST_SEEN: std::sync::Mutex<
    Option<std::collections::HashMap<(usize, u64), std::time::Instant>>,
> = std::sync::Mutex::new(None);
/// The pending reliable frames of these types that are still in their normal
/// delivery window: outstanding less than undeliverable_after(), judged both by
/// when the station first saw them pending and by their retry count, and not
/// waiting behind a predecessor. Returns their packet ids.
#[cfg(test)]
pub(crate) fn commands_still_in_delivery(
    router: &sedsnet::router::Router,
    kinds: &[sedsnet::config::DataType],
) -> Vec<u64> {
    // A held SDK core counts as still queued: never report delivery done.
    delivery_ids(router, kinds, true).unwrap_or_default()
}
/// Same as [`commands_still_in_delivery`], except that a held SDK core is
/// reported as such instead of being counted as a queued command.
pub(crate) fn try_commands_still_in_delivery(
    router: &sedsnet::router::Router,
    kinds: &[sedsnet::config::DataType],
) -> Result<Vec<u64>, sedsnet::router::TryPendingTypeError> {
    delivery_ids(router, kinds, false)
}
pub(super) fn delivery_ids(
    router: &sedsnet::router::Router,
    kinds: &[sedsnet::config::DataType],
    busy_is_queued: bool,
) -> Result<Vec<u64>, sedsnet::router::TryPendingTypeError> {
    // Sample the nonwaiting pending check first, so a held core is reported
    // before the stats export below waits for that core.
    let mut pending = Vec::with_capacity(kinds.len());
    for kind in kinds {
        pending.push(match router.try_has_pending_reliable_tx_type(*kind) {
            Ok(pending) => pending,
            Err(_) if busy_is_queued => true,
            Err(busy) => return Err(busy),
        });
    }
    let rows = router.export_reliable_pending_stats();
    let now = std::time::Instant::now();
    let window = crate::sim_freshness::wall(undeliverable_after());
    let retry_ms = u64::from(
        sedsnet::config::runtime_tuning_config()
            .reliable_retransmit_ms
            .max(1),
    );
    // Pending in the SDK but not yet a tracked delivery (still queued, or no
    // advertised destination yet): tracked per type under a synthetic key.
    let queued = kinds
        .iter()
        .zip(pending)
        .filter(|(kind, pending)| *pending && !rows.iter().any(|row| row.data_type == **kind))
        .map(|(kind, _)| (1u64 << 63) | u64::from(kind.as_u32()))
        .collect::<Vec<_>>();
    let mut seen = DELIVERY_FIRST_SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = seen.get_or_insert_with(Default::default);
    let owner = router as *const sedsnet::router::Router as usize;
    seen.retain(|(router_id, id), _| {
        *router_id != owner || queued.contains(id) || rows.iter().any(|row| row.packet_id == *id)
    });
    let mut fresh = queued
        .into_iter()
        .filter(|key| now.duration_since(*seen.entry((owner, *key)).or_insert(now)) < window)
        .collect::<Vec<_>>();
    fresh.extend(
        rows.iter()
            .filter(|row| kinds.contains(&row.data_type) && !row.waiting_for_predecessor)
            // A retired automatic ABORT is never sent again: it holds nothing.
            .filter(|row| !crate::abort_retirement::is_retired(router, row.packet_id))
            .filter(|row| {
                let first = *seen.entry((owner, row.packet_id)).or_insert(now);
                now.duration_since(first) < window
                    && u64::from(row.retries).saturating_mul(retry_ms) < window.as_millis() as u64
            })
            .map(|row| row.packet_id),
    );
    Ok(fresh)
}
#[cfg(test)]
pub(crate) fn age_delivery_tracking_for_test(by: std::time::Duration) {
    if let Some(seen) = DELIVERY_FIRST_SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        for first in seen.values_mut() {
            *first = first.checked_sub(by).unwrap_or(*first);
        }
    }
}
/// An ABORT still in its normal delivery window, or a controller frame still
/// on the umbilical, holds Clear GSE abort. An ABORT outstanding longer (a
/// dead or saturated radio link) and the radio writer's own backlog do not:
/// clearing sends no output command and board aborts stay latched on the
/// boards, and a late ABORT only re-aborts its board (the operator is told),
/// so waiting on a frame the network cannot deliver would leave the station
/// aborted forever.
/// HITL never holds Clear GSE abort on delivery (unchanged).
/// Err only while another thread holds the SDK core: nothing was decided.
pub(super) fn clear_blocked_by_abort_delivery(
    state: &AppState,
    router: &sedsnet::router::Router,
) -> Result<bool, sedsnet::router::TryPendingTypeError> {
    if crate::runtime_mode::is_hitl() {
        return Ok(false);
    }
    Ok(state.has_pending_umbilical_control_tx()
        || !try_commands_still_in_delivery(router, &[crate::telemetry_schema::data_type("ABORT")])?
            .is_empty())
}
/// Refusal for an operator action whose router check found the SDK core
/// held: nothing was changed, so the same action may be tried again.
pub(crate) const ROUTER_CORE_BUSY: &str = "The network router is busy; try again in a moment.";
/// Output work a station mode change would orphan: the switch resets the
/// sequence engine, so a sequence in progress or cold flow holds it, and each
/// releases the moment that work ends (the engine leaves its active phases).
/// The manual-control latch does not: it stays set after a single manual valve
/// command or an abort's cancel, long after anything moved. Abort and delivery
/// state do not either: a mode change sends no output command.
pub(crate) fn mode_switch_block_reason(state: &AppState) -> Option<&'static str> {
    let rt = state.gse.lock().unwrap();
    if rt.engine.active() {
        return Some("a GSE sequence is running");
    }
    if cold_flow::runtime_active(&rt) {
        return Some("cold flow is running");
    }
    drop(rt);
    // The switch replaces the qualification the abort is latched in.
    state
        .gse
        .abort
        .in_flight()
        .then_some("an automatic abort, or its clear, is being recorded")
}
