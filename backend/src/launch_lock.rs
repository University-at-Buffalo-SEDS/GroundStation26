//! No valve and no igniter by hand during a launch: only ABORT works.
//!
//! Approved by Rylan (2026-12-10, reconfirmed 2026-12-28): from the accepted
//! Launch press on, the station refuses every igniter and valve command by
//! hand, closes, Dump and Vent included. ABORT is never locked.
//!
//! The lock holds while a Launch press is admitted and in the command worker's
//! hands (also while it is held for the loadcell zero), while a Launch waits
//! for the quick disconnect, and after the Launch was handed to the network.
//! It ends:
//!
//! * at once with an ABORT press, and whenever an ABORT is latched or the
//!   flight state is Aborted (an operator's, the station's own or a board's),
//!   presses still admitted or in hand included. Ended so, it stays ended for
//!   that Launch: only a newer press begins it again;
//! * when the station refuses the press (no board reports a denial: a Launch
//!   a board did not take ends by the longest time), or a waiting Launch is
//!   cancelled;
//! * when the Valve Board reports that its launch sequence has ended (after it
//!   reported it running);
//! * when a board recovery has actually reset the Valve Board (Reset all
//!   boards, or a recovery of the Valve Board). A recovery without it (the
//!   flight computer reset, for one), one it refused or that never reached it,
//!   a resync and an identity reconciliation do not end it: the Valve Board's
//!   sequence may still run. Recovery is open during a launch:
//!   Reset all boards at Launch once the station's work has drained, the FC
//!   reset always;
//! * in any case [`LONGEST_MS`] after the Launch was sent, so Vent and Dump are
//!   never locked for good.
//!
//! The sequences that move valves ([`SEQUENCES`]: Start fill, Continue fill,
//! the nitrogen test, the valve self test, Supercharge, and the fill and dump
//! test's start and Dump opening) are refused over the same window, with
//! [`SEQUENCE_REASON`] (Rylan, 2026-12-28); Cancel fill, Pause fill and ending
//! the fill and dump test stay open.
//!
//! Only operator commands are refused. The station's automatic closes, Cancel
//! fill, the plumbing retraction a Launch waits for and the Launch itself do
//! not ask here. The Valve Board's own report of a running sequence keeps the
//! older, wider rule (`operator_queue::fill_launch_active`).
//!
//! Atomics and leaf locks only: the Launch waits for nothing here.
use crate::state::AppState;
use crate::types::TelemetryCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::Instant;

pub(crate) const REASON: &str = "Locked during launch: only ABORT works";
/// For the sequences that move valves (Rylan, 2026-12-28).
pub(crate) const SEQUENCE_REASON: &str = "Locked during launch: no sequence starts until the launch ends (Cancel, Pause and ABORT still work)";
/// The Valve Board opens PILOT 10 s after the Launch's stamp and ends its
/// sequence 1.5 s later. It takes a Launch that looks up to 1 s early, and the
/// SDK offers one for 4.8 s: 17.3 s with the worst clock, and a margin.
pub(crate) const LONGEST_MS: u64 = 20_000;
/// A Launch waiting for the quick disconnect is renewed by every GSE tick.
const WAIT_MS: u64 = 2_000;

/// The sequences that move valves, refused from the Launch press until the
/// launch ends too (Rylan, 2026-12-28), the fill and dump test's start and its
/// Dump opening, and Auto cold flow (start and Resume; its own routes ask
/// here, `gse::cold_flow`). Cancel fill, Pause fill, ending the fill and dump
/// test, the cold flow's Cancel and Pause and ABORT stay open.
pub(crate) const SEQUENCES: [&str; 8] = [
    "StartFill",
    "ContinueFillSequence",
    "NitrogenTest",
    "ValveSelfTest",
    "Turbocharge",
    "StartFillDumpTest",
    "OpenDumpForTest",
    "AutoColdFlow",
];

/// The commands by hand that the lock refuses (action-policy control names).
pub(crate) const LOCKED: [&str; 9] = [
    "Dump",
    "NormallyOpen",
    "Pilot",
    "Igniter",
    "IgniterSequence",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
];

#[derive(Default)]
pub(crate) struct LaunchLock {
    /// Launch presses in the command worker's hands (held ones included).
    pressing: AtomicUsize,
    /// A Launch waits for the quick disconnect until this time; 0: none.
    waiting_until: AtomicU64,
    /// When the wait handed its Launch to the command worker, which has not
    /// taken it yet; 0: none.
    handed_at: AtomicU64,
    /// When the Launch was handed to the network; 0: none, or it has ended.
    sent_at: AtomicU64,
    /// The Valve Board has reported its sequence running since `sent_at`.
    reported: AtomicBool,
    /// ABORT presses and Valve Board recoveries when the lock last began.
    /// `aborts` is `u64::MAX` once an ABORT ended it.
    aborts: AtomicU64,
    recovered: AtomicU64,
    /// Board recoveries that reset the Valve Board, ever.
    recoveries: AtomicU64,
    /// The last state shown to the operators.
    shown: AtomicBool,
    #[cfg(test)]
    presses_taken: AtomicUsize,
}

/// Milliseconds on the steady clock, from an hour on: never 0.
fn now() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 3_600_000
}

fn lock(state: &AppState) -> &LaunchLock {
    &state.operator_queue.launch_lock
}

/// Ends for good what an ABORT or a Valve Board recovery ended: a later [`begin`] (a newer
/// press) must not bring back the old Launch's lock. Whether the lock's
/// baseline is still current.
fn settle(state: &AppState) -> bool {
    let lock = lock(state);
    let current = lock.aborts.load(SeqCst) == state.manual_abort_intent.presses()
        && lock.recovered.load(SeqCst) == lock.recoveries.load(SeqCst);
    let aborted = aborted(state);
    if current && !aborted {
        return true;
    }
    for slot in [&lock.sent_at, &lock.waiting_until, &lock.handed_at] {
        slot.store(0, SeqCst);
    }
    // Presses already in hand or admitted no longer count either; a newer
    // press begins again. Clearing the latch does not bring this one back.
    if aborted {
        lock.aborts.store(u64::MAX, SeqCst);
    }
    false
}

/// Remembers what ends the lock from here on: a newer ABORT press or Valve
/// Board recovery.
/// Also called when a Launch press is admitted at the door (`gpio_panel`).
pub(crate) fn begin(state: &AppState) {
    settle(state);
    let lock = lock(state);
    lock.aborts
        .store(state.manual_abort_intent.presses(), SeqCst);
    lock.recovered.store(lock.recoveries.load(SeqCst), SeqCst);
}

/// A board recovery has reset the Valve Board (its result is "reset",
/// `board_recovery::coordinator::run`): its launch sequence ended with it.
pub(crate) fn valve_board_recovered(state: &AppState) {
    lock(state).recoveries.fetch_add(1, SeqCst);
}
#[cfg(test)]
pub(crate) fn valve_board_recoveries_for_test(state: &AppState) -> u64 {
    lock(state).recoveries.load(SeqCst)
}

/// One Launch press in the command worker's hands. Dropping it ends its part.
pub(crate) struct Press(Arc<crate::operator_queue::Control>);
impl Drop for Press {
    fn drop(&mut self) {
        self.0.launch_lock.pressing.fetch_sub(1, SeqCst);
    }
}
impl std::fmt::Debug for Press {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("launch_lock::Press")
    }
}
pub(crate) fn press(state: &AppState) -> Press {
    begin(state);
    in_hand(state)
}
fn in_hand(state: &AppState) -> Press {
    let control = state.operator_queue.clone();
    control.launch_lock.pressing.fetch_add(1, SeqCst);
    #[cfg(test)]
    control.launch_lock.presses_taken.fetch_add(1, SeqCst);
    // A Launch handed over by the quick-disconnect wait is in hand now.
    control.launch_lock.handed_at.store(0, SeqCst);
    Press(control)
}
/// The command worker has taken a queued Launch press off its queue: in hand
/// for this whole iteration, the refusals before the Launch branch included.
/// It does not begin the lock again: a press queued before an ABORT stays
/// ended (the Launch branch's [`press`] begins it for a current one).
pub(crate) fn dequeued(state: &AppState, cmd: &TelemetryCommand) -> Option<Press> {
    match cmd {
        TelemetryCommand::QueuedOperator { command, .. }
            if matches!(
                **command,
                TelemetryCommand::Launch | TelemetryCommand::GroundStationLaunch
            ) =>
        {
            Some(in_hand(state))
        }
        _ => None,
    }
}

/// A Launch waits for the quick disconnect; renewed by every GSE tick while
/// it waits.
pub(crate) fn waits(state: &AppState) {
    let lock = lock(state);
    let now = now();
    if lock.waiting_until.load(SeqCst) <= now {
        begin(state);
    }
    lock.waiting_until.store(now + WAIT_MS, SeqCst);
}
/// The wait is over and its Launch is on the way to the command worker: the
/// lock holds until the worker has it ([`press`]), at most [`LONGEST_MS`].
pub(crate) fn handed(state: &AppState) {
    let lock = lock(state);
    lock.handed_at.store(now(), SeqCst);
    lock.waiting_until.store(0, SeqCst);
}
/// The handed-over Launch never reached the command worker's queue.
pub(crate) fn not_handed(state: &AppState) {
    lock(state).handed_at.store(0, SeqCst);
}
/// No Launch waits for the quick disconnect (any more): it was cancelled, or
/// handed over.
pub(crate) fn waits_no_longer(state: &AppState) {
    lock(state).waiting_until.store(0, SeqCst);
}

/// What [`sent`] replaced, for [`unsent`].
#[derive(Debug)]
pub(crate) struct Sent {
    at: u64,
    previous: u64,
    reported: bool,
}
/// The Launch is handed to the network now.
pub(crate) fn sent(state: &AppState) -> Sent {
    let lock = lock(state);
    // A press in hand began the lock when it was taken: an ABORT pressed
    // since then keeps it ended.
    if lock.pressing.load(SeqCst) == 0 {
        begin(state);
    }
    let at = now();
    let reported = lock.reported.swap(false, SeqCst);
    let previous = lock.sent_at.swap(at, SeqCst);
    Sent {
        at,
        previous,
        reported,
    }
}
/// The network took none of the Launch's packets: it reached no board. An
/// earlier Launch's lock (a later press refused meanwhile) goes on as before.
pub(crate) fn unsent(state: &AppState, sent: Sent) {
    let lock = lock(state);
    if lock
        .sent_at
        .compare_exchange(sent.at, sent.previous, SeqCst, SeqCst)
        .is_ok()
    {
        lock.reported.store(sent.reported, SeqCst);
    }
}

/// The Valve Board's report of its launch sequence. A report that it is not
/// running ends the lock only after one said it was: before the board takes
/// the Launch it reports "not running".
pub(crate) fn report(state: &AppState, running: bool) {
    let lock = lock(state);
    if running {
        lock.reported.store(true, SeqCst);
    } else if lock.reported.swap(false, SeqCst) {
        lock.sent_at.store(0, SeqCst);
    }
}

/// At the station's start: a Launch on record (or a record that cannot be
/// read) without a reset. How long ago it was is unknown, so the longest time
/// counts from now, and the Valve Board's first report that its sequence is
/// not running ends it.
pub(crate) fn restore(state: &AppState) {
    let locked = state.launch_history.lock().unwrap().launch_locked();
    if locked {
        sent(state);
        lock(state).reported.store(true, SeqCst);
    }
}

/// An ABORT, the station's own or a board's: what may be sent then is the
/// Abort latch's rule (`gse::abort_latch_output_refusal`).
fn aborted(state: &AppState) -> bool {
    state.abort_indicator_latched()
        || state.local_flight_state_snapshot() == crate::types::FlightState::Aborted
}

/// Whether the lock holds now.
pub(crate) fn active(state: &AppState) -> bool {
    // An ABORT press, a latched ABORT, an Aborted flight state or a reset
    // since the lock began ends it, admitted presses included.
    if !settle(state) {
        return false;
    }
    let lock = lock(state);
    let now = now();
    let within = |at: u64| at != 0 && now.saturating_sub(at) < LONGEST_MS;
    // A press admitted at the door and not yet in the worker's hands, or one
    // in its hands, waiting, handed over, or sent.
    state.launch_mode_gate.launch_admitted()
        || lock.pressing.load(SeqCst) != 0
        || now < lock.waiting_until.load(SeqCst)
        || within(lock.handed_at.load(SeqCst))
        || within(lock.sent_at.load(SeqCst))
}

/// Why this command by hand is refused now.
// Safety catalog (About safety): launch-valve-lock. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn refusal(state: &AppState, name: &str) -> Option<&'static str> {
    let reason = reason(name)?;
    active(state).then_some(reason)
}
fn reason(name: &str) -> Option<&'static str> {
    if LOCKED.contains(&name) {
        Some(REASON)
    } else if SEQUENCES.contains(&name) {
        Some(SEQUENCE_REASON)
    } else {
        None
    }
}
pub(crate) fn command_refusal(state: &AppState, cmd: &TelemetryCommand) -> Option<&'static str> {
    // The explicit closes share their toggle's control name.
    let name = match cmd {
        TelemetryCommand::NitrogenClose => "NitrogenClose",
        TelemetryCommand::NitrousClose => "NitrousClose",
        other => crate::sequences::command_name(other),
    };
    refusal(state, name)
}

/// The buttons, as the station serves them.
pub(crate) fn project_policy(state: &AppState, policy: &mut crate::sequences::ActionPolicyMsg) {
    if !active(state) {
        return;
    }
    for control in &mut policy.controls {
        if let Some(reason) = reason(&control.cmd) {
            control.enabled = false;
            control.disabled_reason = Some(reason.into());
            control.attempt_message = None;
            control.blink = crate::sequences::BlinkMode::None;
        }
    }
}

/// Every GSE tick: shows the operators when the lock begins or ends.
pub(crate) fn observe(state: &AppState) {
    let active = active(state);
    if lock(state).shown.swap(active, SeqCst) != active {
        log::info!(
            "valves and igniter by hand: {}",
            if active {
                "locked during launch"
            } else {
                "released"
            }
        );
        state.broadcast_action_policy_snapshot();
    }
}

#[cfg(test)]
pub(crate) fn age_for_test(state: &AppState, ms: u64) {
    let lock = lock(state);
    for slot in [&lock.sent_at, &lock.waiting_until, &lock.handed_at] {
        let at = slot.load(SeqCst);
        if at != 0 {
            slot.store(at.saturating_sub(ms).max(1), SeqCst);
        }
    }
}

#[cfg(test)]
pub(crate) fn presses_taken_for_test(state: &AppState) -> usize {
    lock(state).presses_taken.load(SeqCst)
}

#[cfg(test)]
mod tests;
