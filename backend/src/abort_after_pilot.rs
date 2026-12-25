//! No ABORT repeats once PILOT is due (to-do 774/358).
//!
//! Rylan: "once pilot triggers it should drop pending aborts since the motor
//! will keep burning once pilot opens and aborting will only cause the fc to
//! not trigger chutes."
//!
//! PILOT is due at T0 on the station's launch clock: the Valve Board's own
//! sequence report starts the 10 s countdown and its PILOT open report moves
//! it to T+ (an FC flight state of Ascent or InFlight does too). This only
//! reads that clock; nothing on the Launch path changes. While the clock is
//! idle (no Launch, a cold flow, or after a T-clock reset) nothing here acts.
//!
//! When PILOT becomes due the station:
//! - stops the operator Abort re-send and everything it drives (rows 1 to 5
//!   of docs/station-command-repeats.md): re-sent ABORTs, the raw radio
//!   ABORT, the sends to unaddressed or unrouted boards, and the Aborted
//!   FLIGHT_STATE re-sends;
//! - drops the radio's queued ABORT gap copies, the early Aborted
//!   FLIGHT_STATE copies and a standby RRLS's repeat (rows 6 to 8);
//! - completes the station's own pending Aborted FLIGHT_STATE write, so
//!   SEDSnet sends it no more;
//! - re-sends no Aborted FLIGHT_STATE (rows 9 and 10).
//!
//! An operator ABORT pressed after that is still sent, once, as before (with
//! SEDSnet's own reliable delivery); none of the above repeats it.
//! SEDSnet refuses to complete a pending ABORT (it never lets the
//! application cancel one), so an ABORT sent before PILOT was due keeps
//! SEDSnet's own retries until every owner acknowledges it or its 4.8 s
//! window ends.
use crate::state::AppState;
use crate::telemetry_db::LaunchClockMsg;
use sedsnet::router::Router;
use std::sync::atomic::{AtomicBool, Ordering};

/// PILOT is due: the station repeats no ABORT. One station per process.
static ENDED: AtomicBool = AtomicBool::new(false);

/// Whether PILOT is due on `clock` at `now_ms` (the launch clock's own time
/// base, crate::telemetry_task::procedure_clock).
pub(crate) fn pilot_due(clock: &LaunchClockMsg, now_ms: i64) -> bool {
    crate::telemetry_task::launch_clock_t0_ms(clock).is_some_and(|t0| now_ms >= t0)
}

/// Whether PILOT is due now, without ever waiting: the launch clock's lock
/// is held across a launch journal write, and the Abort publisher must not
/// wait on a disk. None while the lock is busy.
pub(crate) fn pilot_due_now(state: &AppState) -> Option<bool> {
    let clock = state.launch_clock.try_lock().ok()?.clone();
    Some(pilot_due(
        &clock,
        crate::telemetry_task::procedure_clock::timestamp_ms(),
    ))
}

/// PILOT is due: no ABORT repeat and no queued ABORT copy may go.
pub(crate) fn ended() -> bool {
    ENDED.load(Ordering::Acquire)
}

/// Read the launch clock and act on a change: when PILOT becomes due, drop
/// every queued ABORT copy and stop every repeat. When the clock goes back
/// to idle (a T-clock reset or Reset all boards), repeats are allowed again.
/// Called every 100 ms by the Abort re-send service and before each operator
/// Abort is published, so a press after T0 never starts a repeat.
pub(crate) fn watch(state: &AppState, router: &Router) {
    let Some(due) = pilot_due_now(state) else {
        return;
    };
    match (ENDED.swap(due, Ordering::AcqRel), due) {
        (false, true) => {
            state.abort_resend.end_after_pilot();
            crate::comms::drop_abort_repeats();
            let dropped = drop_queued_aborted_flight_state(router);
            log::warn!(
                "PILOT is due: ABORT repeats stopped, queued ABORT copies dropped \
                 ({dropped} pending Aborted FLIGHT_STATE write(s) completed); \
                 a new ABORT press is still sent once"
            );
        }
        (true, false) => {
            log::info!("launch clock reset: ABORT repeats are allowed again");
        }
        _ => {}
    }
}

/// Complete the station's own pending Aborted FLIGHT_STATE write(s), so
/// SEDSnet stops sending them. Returns how many were completed. A pending
/// ABORT cannot be completed (SEDSnet refuses), so none is tried.
pub(crate) fn drop_queued_aborted_flight_state(router: &Router) -> usize {
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let Some(own) = router
        .own_network_variable(ty)
        .filter(|own| own.payload() == [crate::types::NetworkFlightState::Aborted as u8])
    else {
        return 0;
    };
    router
        .export_reliable_pending_stats()
        .iter()
        .filter(|row| row.data_type == ty && row.packet_id == own.packet_id())
        .filter(|row| router.complete_reliable(row.packet_id).unwrap_or(false))
        .count()
}

#[cfg(test)]
pub(crate) fn set_ended_for_test(ended: bool) {
    ENDED.store(ended, Ordering::Release);
}

#[cfg(test)]
#[path = "abort_after_pilot_tests.rs"]
mod tests;
