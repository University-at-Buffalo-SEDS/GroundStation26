//! No ABORT repeats once PILOT has opened (to-do 774/358).
//!
//! Rylan: "once pilot triggers it should drop pending aborts since the motor
//! will keep burning once pilot opens and aborting will only cause the fc to
//! not trigger chutes." And: "manual abort should always get sent to all
//! boards in any state".
//!
//! PILOT counts as open only on evidence, never on elapsed time:
//! - the Valve Board's own PILOT-open report, or
//! - the flight computer reporting a flight phase (Ascent..Reefing, InFlight).
//!
//! The evidence counts only for the current Launch attempt: it must arrive
//! while the station is in Launch or a flight phase (not Aborted: an Abort
//! before the evidence keeps every repeat), after a Launch this process
//! admitted (an attempt restored from the launch journal after a restart
//! does not count, and RAM evidence is never carried across a restart). An
//! FC reporting flight with no admitted Launch (a bench or HITL FC) does not
//! count. A listening RRLS admits no Launch: its attempt starts when this
//! process saw the station's state move from before Launch into Launch or
//! flight.
//!
//! The attempt, and with it "PILOT open", ends when:
//! - the station is back in Startup, Idle, a fill phase or Armed (a Test
//!   Fire rewound to safing, Recover to Idle, Reset all boards);
//! - the Launch lock is released or replaced (Reset all boards, an undone
//!   Launch, a newer attempt);
//! - the launch clock is reset to idle (Reset T-clock);
//! - in Test Fire, the longest planned burn
//!   (crate::daq_input_health::BURN_WINDOW_AFTER_T0_MS) after the evidence:
//!   the stand is safed after the burn, and its Aborts repeat again.
//!
//! Nothing on the Launch path changes: this only reads the station's state,
//! the launch journal's lock and the launch clock, and the boards' reports.
//! Every read that would wait (a lock held across a journal write) counts as
//! "not open": a busy disk never suppresses a repeat.
//!
//! While PILOT is open the station:
//! - drops the operator Abort re-send of every earlier press (rows 1 to 5 of
//!   docs/station-command-repeats.md), the radio's queued ABORT copies and
//!   early Aborted FLIGHT_STATE copies, a standby RRLS's repeat (rows 6 to
//!   8), and its own pending Aborted FLIGHT_STATE write;
//! - re-sends no Aborted FLIGHT_STATE (rows 9 and 10).
//!
//! An operator ABORT pressed then is still sent to every board: once, with
//! SEDSnet's own delivery, and once more to an AV-bay board that had no route
//! when its route appears (manual_abort_resend, post-PILOT delivery). It gets
//! no repeat burst, no gap copies and no raw radio repeat. SEDSnet refuses to
//! complete a pending ABORT, so an ABORT sent before PILOT opened keeps
//! SEDSnet's own retries until every owner acknowledges it or its 4.8 s
//! window ends.
use crate::state::AppState;
use crate::types::FlightState;
use sedsnet::router::Router;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// PILOT is open: the station repeats no ABORT. One station per process; the
/// radio writer and the FLIGHT_STATE re-sends read it.
static ENDED: AtomicBool = AtomicBool::new(false);

/// What showed PILOT open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence {
    /// The Valve Board reported PILOT open.
    ValvePilotOpen,
    /// The flight computer reported a flight phase.
    FcInFlight,
}

#[derive(Clone, Copy, Debug)]
struct Seen {
    at: Instant,
    evidence: Evidence,
    /// The Launch lock (its start) the evidence was matched to.
    attempt: Option<Instant>,
    /// The launch clock has run (T- or T+) since the evidence: its return to
    /// idle is a T-clock reset.
    clock_ran: bool,
}

#[derive(Default)]
struct Inner {
    /// The launch journal's lock start when this process first looked: an
    /// attempt with this start was not admitted by this process.
    baseline: Option<Instant>,
    seen: Option<Seen>,
    /// The station state at the last look, and when this process saw it move
    /// from before Launch into Launch or flight: an RRLS admits no Launch of
    /// its own, so that edge is its attempt's start.
    last_phase: Option<FlightState>,
    entered_launch: Option<Instant>,
}

/// Per station: the PILOT evidence of the current Launch attempt.
#[derive(Default)]
pub(crate) struct PilotWatch {
    inner: Mutex<Inner>,
}

/// Station states in which a Launch attempt runs: Launch and the flight
/// phases. Not Aborted, not Landed or Recovery.
fn attempt_running(phase: FlightState) -> bool {
    phase == FlightState::Launch || phase.is_in_flight()
}

/// Station states that end an attempt: the stand or vehicle is back before
/// Launch.
fn before_launch(phase: FlightState) -> bool {
    matches!(
        phase,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    )
}

impl PilotWatch {
    /// A watch whose station restored `restored_lock` (the launch journal's
    /// lock start) at boot: that lock is not this process's attempt.
    pub(crate) fn with_restored_lock(restored_lock: Instant) -> Self {
        Self {
            inner: Mutex::new(Inner {
                baseline: Some(restored_lock),
                ..Inner::default()
            }),
        }
    }
    /// Drops evidence whose attempt ended. Returns whether the evidence still
    /// stands; any busy read answers false (and keeps nothing stale).
    fn current(inner: &mut Inner, state: &AppState, now: Instant) -> bool {
        let phase = state.local_flight_state_snapshot();
        if before_launch(phase) {
            inner.entered_launch = None;
        } else if attempt_running(phase) && inner.last_phase.is_some_and(before_launch) {
            inner.entered_launch = Some(now);
        }
        inner.last_phase = Some(phase);
        let Ok(history) = state.launch_history.try_lock() else {
            return false;
        };
        let locked = history.launch_locked();
        let locked_at = history.launch_locked_at();
        drop(history);
        // The first look (a station built without a restored lock): a lock
        // already held then was not admitted by this process.
        let baseline = *inner.baseline.get_or_insert(if locked {
            locked_at
        } else {
            // No attempt held: any later lock is this process's.
            locked_at
                .checked_sub(std::time::Duration::from_nanos(1))
                .unwrap_or(locked_at)
        });
        let Some(mut seen) = inner.seen else {
            return false;
        };
        // The primary admits Launch itself (its journal lock). A listening
        // RRLS admits none: its attempt starts when it saw the station's
        // state enter Launch or flight from before Launch, in this process.
        let (admitted_here, attempt_at) = if crate::rrls::is_rrls() {
            match inner.entered_launch {
                Some(entered) => (true, entered),
                None => (false, locked_at),
            }
        } else {
            (locked && baseline != locked_at, locked_at)
        };
        if before_launch(phase)
            || !admitted_here
            || attempt_at > seen.at
            || seen.attempt.is_some_and(|attempt| attempt != attempt_at)
        {
            inner.seen = None;
            return false;
        }
        seen.attempt = Some(attempt_at);
        let Ok(clock) = state.launch_clock.try_lock() else {
            inner.seen = Some(seen);
            return false;
        };
        let idle = clock.kind == crate::telemetry_db::LaunchClockKind::Idle;
        drop(clock);
        // A clock that ran and is idle again was reset (Reset T-clock). One
        // that never started (the VB's sequence report was lost) is no reset.
        let reset = idle && seen.clock_ran;
        seen.clock_ran |= !idle;
        inner.seen = Some(seen);
        let burn = std::time::Duration::from_millis(
            crate::daq_input_health::BURN_WINDOW_AFTER_T0_MS as u64,
        );
        let burned_out =
            crate::runtime_mode::is_test_fire() && now.saturating_duration_since(seen.at) >= burn;
        if reset || burned_out {
            inner.seen = None;
            return false;
        }
        true
    }
    /// A board report that shows PILOT open. Kept only while an attempt runs
    /// (the station in Launch or flight, not Aborted) that this process
    /// admitted; dropped in `open` once that attempt ends.
    pub(crate) fn note(&self, state: &AppState, evidence: Evidence) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        if Self::current(&mut inner, state, now)
            || !attempt_running(state.local_flight_state_snapshot())
        {
            return;
        }
        inner.seen = Some(Seen {
            at: now,
            evidence,
            attempt: None,
            clock_ran: false,
        });
        Self::current(&mut inner, state, now);
    }
    /// Whether PILOT is open for the current attempt at `now`.
    pub(crate) fn open(&self, state: &AppState, now: Instant) -> bool {
        Self::current(&mut self.inner.lock().unwrap(), state, now)
    }
    /// What showed PILOT open for the current attempt, if anything.
    pub(crate) fn evidence(&self) -> Option<Evidence> {
        self.inner.lock().unwrap().seen.map(|seen| seen.evidence)
    }
}

/// A board report that shows PILOT open (the Valve Board's PILOT-open report,
/// or the FC in a flight phase).
pub(crate) fn note_evidence(state: &AppState, evidence: Evidence) {
    state.abort_resend.pilot.note(state, evidence);
}

/// PILOT is open: no ABORT repeat and no queued ABORT copy may go.
pub(crate) fn ended() -> bool {
    ENDED.load(Ordering::Acquire)
}

/// Read the evidence and act on a change: when PILOT opens, drop every queued
/// ABORT copy and stop every repeat of earlier presses. When the attempt
/// ends, repeats are allowed again. Called every 100 ms by the Abort re-send
/// service (also on an RRLS) and before each operator Abort is published.
pub(crate) fn watch(state: &AppState, router: &Router) {
    let open = state.abort_resend.pilot.open(state, Instant::now());
    match (ENDED.swap(open, Ordering::AcqRel), open) {
        (false, true) => {
            state.abort_resend.end_after_pilot();
            crate::comms::drop_abort_repeats();
            let dropped = drop_queued_aborted_flight_state(router);
            log::warn!(
                "PILOT is open ({:?}): ABORT repeats stopped, queued ABORT copies dropped \
                 ({dropped} pending Aborted FLIGHT_STATE write(s) completed); \
                 a new ABORT press is still sent to every board",
                state.abort_resend.pilot.evidence()
            );
        }
        (true, false) => {
            log::info!(
                "ABORT repeats are allowed again (the Launch attempt ended or a read was busy)"
            );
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
pub(crate) mod tests;
