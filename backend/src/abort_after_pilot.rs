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
//! in a station state after Launch (Launch, flight, Aborted, Landed,
//! Recovery), after a Launch this process admitted (an attempt restored from
//! the launch journal after a restart does not count, and RAM evidence is
//! never carried across a restart). While Aborted only the VB's report
//! counts: an ABORT at T-1 the VB did not get in time does not keep PILOT
//! shut, and its PILOT-open report stops the repeats that would keep the FC
//! from firing the parachutes; an FC that missed the ABORT can report flight
//! while PILOT stayed shut, so its phase never counts then. Until evidence
//! arrives an Abort keeps every repeat. The FC's phase never counts when its
//! flight comes from a replay (the integrated ground test, HITL with the
//! replay on, an FC reporting it replays: the replayed liftoff comes at about
//! Launch + 10 s whether PILOT opened or not). An FC reporting flight with
//! no admitted Launch does not count; in HITL an FC flight phase counts only
//! after the FC was seen out of flight after the Launch lock (a bench FC can
//! sit in Ascent). A repeated report keeps the first one's
//! time. A listening RRLS admits no Launch: its attempt starts when this
//! process saw the station's state leave before-Launch.
//!
//! The attempt, and with it "PILOT open", ends when:
//! - the station is back in Startup, Idle, a fill phase or Armed (a Test
//!   Fire rewound to safing, Recover to Idle, Reset all boards);
//! - the Launch lock is released or replaced (Reset all boards, an undone
//!   Launch, a newer attempt);
//! - the launch clock is reset to idle (Reset T-clock);
//! - in Test Fire and the integrated ground test (decided when the evidence
//!   arrived, not by the mode now), the longest planned burn
//!   (crate::daq_input_health::BURN_WINDOW_AFTER_T0_MS) after the first
//!   evidence: the stand is safed after the burn, and its Aborts repeat
//!   again (a repeated report does not reopen it).
//!
//! After a real flight it lasts through Landed and Recovery: a safing ABORT
//! after landing reaches each board once and is not repeated.
//!
//! Nothing on the Launch path changes: this only reads the station's state,
//! the launch journal's lock and the launch clock, and the boards' reports.
//! Every read that would wait (a lock held across a journal write) keeps the
//! previous answer: before PILOT that is "not open", so a busy disk never
//! suppresses a repeat.
//!
//! While PILOT is open the station:
//! - stops the repeats of every earlier operator press (rows 1 to 5 of
//!   docs/station-command-repeats.md), drops the radio's queued ABORT copies
//!   and early Aborted FLIGHT_STATE copies, a standby RRLS's repeat (rows 6
//!   to 8), and its own pending automatic Aborted FLIGHT_STATE write (never
//!   an operator press's: it is PB's only path to that Abort);
//! - re-sends no Aborted FLIGHT_STATE (rows 9 and 10).
//!
//! Rylan: "manual abort should always get sent to all boards in any state".
//! An operator ABORT, pressed while PILOT is open or pressed before and not
//! yet delivered when it opened, still reaches every board: SEDSnet's own
//! delivery, then at most one more send per board that never got it
//! (manual_abort_resend `once_per_board`: tracked by acknowledgement and
//! Aborted readback, not by route; a board away gets it when it returns). It
//! gets no repeat burst, no gap copies and no raw radio repeat. The ground
//! boards get the same one further delivery for an operator press in every
//! state. SEDSnet refuses to complete a pending ABORT, so an ABORT sent
//! before PILOT opened keeps SEDSnet's own retries until every owner
//! acknowledges it or its 4.8 s window ends.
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
    /// The FC's last report of a phase not in flight before this evidence:
    /// in HITL an FC flight phase counts only after a transition seen after
    /// the Launch lock (a bench FC can sit in Ascent).
    fc_ground_before: Option<Instant>,
    /// A ground firing (Test Fire, or the integrated ground test) when the
    /// evidence arrived: the evidence lasts the longest planned burn.
    ground_firing: bool,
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
    /// When the FC last reported a phase not in flight.
    fc_ground_at: Option<Instant>,
    /// The attempt whose Test Fire burn window ended: its evidence is spent,
    /// and repeated reports do not open it again.
    spent_attempt: Option<Instant>,
}

/// Per station: the PILOT evidence of the current Launch attempt.
#[derive(Default)]
pub(crate) struct PilotWatch {
    inner: Mutex<Inner>,
}

/// The FC's flight data comes from a replay (the integrated ground test, or
/// HITL with the replay on, or an FC reporting it replays): its flight phase
/// says nothing about PILOT, so only the VB's report counts.
fn fc_flight_replayed(state: &AppState) -> bool {
    crate::igt::igt_active(state) || state.igt.simulated()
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
    /// Drops evidence whose attempt ended. Some(whether the evidence still
    /// stands), or None when a read was busy (the caller keeps what it had).
    fn current(inner: &mut Inner, state: &AppState, now: Instant) -> Option<bool> {
        let phase = state.local_flight_state_snapshot();
        if before_launch(phase) {
            inner.entered_launch = None;
        } else if inner.last_phase.is_some_and(before_launch) {
            inner.entered_launch = Some(now);
        }
        inner.last_phase = Some(phase);
        if before_launch(phase) {
            // The attempt ended; nothing to wait for. Only a first look takes
            // the journal's lock start, if it is free.
            inner.seen = None;
            if inner.baseline.is_none()
                && let Ok(history) = state.launch_history.try_lock()
            {
                let locked_at = history.launch_locked_at();
                inner.baseline = Some(if history.launch_locked() {
                    locked_at
                } else {
                    locked_at
                        .checked_sub(std::time::Duration::from_nanos(1))
                        .unwrap_or(locked_at)
                });
            }
            return Some(false);
        }
        let Ok(history) = state.launch_history.try_lock() else {
            return None;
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
            return Some(false);
        };
        // The primary admits Launch itself (its journal lock). A listening
        // RRLS admits none: its attempt starts when it saw the station's
        // state leave before-Launch, in this process.
        let (admitted_here, attempt_at) = if crate::rrls::is_rrls() {
            match inner.entered_launch {
                Some(entered) => (true, entered),
                None => (false, locked_at),
            }
        } else {
            (locked && baseline != locked_at, locked_at)
        };
        // In HITL an FC flight phase counts only after the FC was seen out of
        // flight after the lock: a bench FC can sit in Ascent.
        let bench_fc = seen.evidence == Evidence::FcInFlight
            && crate::runtime_mode::is_hitl()
            && !seen
                .fc_ground_before
                .is_some_and(|ground| ground >= attempt_at);
        let replayed_fc = seen.evidence == Evidence::FcInFlight && fc_flight_replayed(state);
        if !admitted_here
            || bench_fc
            || replayed_fc
            || attempt_at > seen.at
            || seen.attempt.is_some_and(|attempt| attempt != attempt_at)
            || inner.spent_attempt == Some(attempt_at)
        {
            inner.seen = None;
            return Some(false);
        }
        seen.attempt = Some(attempt_at);
        let Ok(clock) = state.launch_clock.try_lock() else {
            inner.seen = Some(seen);
            return None;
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
        let burned_out = seen.ground_firing && now.saturating_duration_since(seen.at) >= burn;
        if burned_out {
            inner.spent_attempt = Some(attempt_at);
        }
        if reset || burned_out {
            inner.seen = None;
            return Some(false);
        }
        Some(true)
    }
    /// A board report that shows PILOT open: the VB's fresh PILOT-open report
    /// or the FC in a flight phase, for an attempt this process admitted;
    /// dropped once that attempt ends. The VB's report counts in any state
    /// after Launch, Aborted included (an ABORT the VB did not get in time
    /// does not keep PILOT shut). The FC's phase never counts while the
    /// station reads Aborted (an FC that missed the ABORT can fly replayed
    /// or simulated data while PILOT stayed shut), nor whenever the FC's
    /// flight comes from a replay. A repeated report keeps the first one's
    /// time.
    pub(crate) fn note(&self, state: &AppState, evidence: Evidence) {
        if evidence == Evidence::FcInFlight
            && (state.local_flight_state_snapshot() == FlightState::Aborted
                || fc_flight_replayed(state))
        {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        match Self::current(&mut inner, state, now) {
            Some(true) => return,
            // Busy: keep any evidence as it is (its time unchanged).
            None if inner.seen.is_some() => return,
            _ => {}
        }
        if before_launch(state.local_flight_state_snapshot()) {
            return;
        }
        inner.seen = Some(Seen {
            at: now,
            evidence,
            attempt: None,
            clock_ran: false,
            fc_ground_before: inner.fc_ground_at,
            ground_firing: crate::runtime_mode::is_test_fire() || crate::igt::igt_active(state),
        });
        Self::current(&mut inner, state, now);
    }
    /// The FC reported a phase not in flight.
    pub(crate) fn note_fc_ground(&self) {
        self.inner.lock().unwrap().fc_ground_at = Some(Instant::now());
    }
    /// Whether PILOT is open for the current attempt at `now`; None when a
    /// read was busy.
    pub(crate) fn open(&self, state: &AppState, now: Instant) -> Option<bool> {
        Self::current(&mut self.inner.lock().unwrap(), state, now)
    }
    #[cfg(test)]
    pub(crate) fn seen_at_for_test(&self) -> Option<Instant> {
        self.inner.lock().unwrap().seen.map(|seen| seen.at)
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

/// One FC phase report: a flight phase is evidence, any other phase is the
/// transition an FC flight phase needs in HITL.
pub(crate) fn note_fc_phase(state: &AppState, phase: FlightState) {
    if phase.is_in_flight() {
        note_evidence(state, Evidence::FcInFlight);
    } else {
        state.abort_resend.pilot.note_fc_ground();
    }
}

/// PILOT is open: no ABORT repeat and no queued ABORT copy may go.
pub(crate) fn ended() -> bool {
    ENDED.load(Ordering::Acquire)
}

/// Read the evidence and act on a change: when PILOT opens, drop every queued
/// ABORT copy and stop every repeat of earlier presses. When the attempt
/// ends, repeats are allowed again. Called every 100 ms by the Abort re-send
/// service (also on an RRLS) and before each operator Abort is published.
/// A busy read keeps the previous value (false stays false before PILOT) and
/// returns None.
pub(crate) fn watch(state: &AppState, router: &Router) -> Option<bool> {
    let read = state.abort_resend.pilot.open(state, Instant::now());
    let open = read.unwrap_or_else(ended);
    match (ENDED.swap(open, Ordering::AcqRel), open) {
        (false, true) => {
            state.abort_resend.end_after_pilot();
            crate::comms::drop_abort_repeats();
            let dropped =
                drop_queued_aborted_flight_state(router, state.abort_resend.kept_flight_state());
            log::warn!(
                "PILOT is open ({:?}): ABORT repeats stopped, queued ABORT copies dropped \
                 ({dropped} pending Aborted FLIGHT_STATE write(s) completed); \
                 a new ABORT press is still sent to every board",
                state.abort_resend.pilot.evidence()
            );
        }
        (true, false) => {
            log::info!("ABORT repeats are allowed again (the Launch attempt ended)");
        }
        _ => {}
    }
    read
}

/// Complete the station's own pending Aborted FLIGHT_STATE write(s), so
/// SEDSnet stops sending them. Returns how many were completed. A pending
/// ABORT cannot be completed (SEDSnet refuses), so none is tried. `keep`: the
/// write of a press made while PILOT was open (or whose read was busy), the
/// only path its Abort has to PB; it is never completed here.
pub(crate) fn drop_queued_aborted_flight_state(router: &Router, keep: Option<u64>) -> usize {
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let Some(own) = router
        .own_network_variable(ty)
        .filter(|own| own.payload() == [crate::types::NetworkFlightState::Aborted as u8])
        .filter(|own| keep != Some(own.packet_id()))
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
