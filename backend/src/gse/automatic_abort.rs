//! Automatic-abort ownership. An automatic abort is claimed and sent without
//! the GSE lock, the dispatch gate or a disk: all three can be held by a write
//! that does not finish. The claim is latched in RAM first (Launch and Fire are
//! refused from then on), the ABORT is sent, and the durable record follows on
//! a thread of its own.
//!
//! Against a Launch: both are admitted under this owner's RAM lock, so one is
//! always first. A claim that is first refuses the Launch. A Launch that is
//! first holds `LaunchHold` from before its first write until its outcome can
//! be read (the Fire stage, or the journal's inhibition): until then an abort
//! is neither sent nor refused (`Decision::LaunchSaving`), and is decided
//! again afterwards. Automatic aborts stop at Launch admission; a Launch whose
//! save fails was not one.
use super::*;
use std::sync::{MutexGuard, PoisonError, TryLockError, mpsc};

/// Test seam: work another thread does at one point of this thread's path.
#[cfg(test)]
pub(crate) mod between {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum Point {
        /// A claim has read the journal and the flight state, not taken yet.
        ClaimTaken,
        /// Fire passed its checks and is about to be admitted.
        FireAdmitted,
        /// The overpressure monitor read whether a Launch is on, not decided yet.
        OverpressureDecided,
    }
    type Work = Box<dyn FnOnce() + Send>;
    thread_local! {
        static AT: std::cell::RefCell<Option<(Point, Work)>> = const { std::cell::RefCell::new(None) };
    }
    /// Once, on this thread, at `point`: `work` runs on a thread of its own and
    /// is waited for.
    pub(crate) fn at(point: Point, work: impl FnOnce() + Send + 'static) {
        AT.with(|at| *at.borrow_mut() = Some((point, Box::new(work))));
    }
    pub(crate) fn here(point: Point) {
        let work = AT.with(|at| {
            let mut at = at.borrow_mut();
            at.as_ref()
                .is_some_and(|(at, _)| *at == point)
                .then(|| at.take().unwrap().1)
        });
        if let Some(work) = work {
            crate::runtime_mode::spawn_thread("between", work)
                .unwrap()
                .join()
                .unwrap();
        }
    }
}

/// Bounded RAM only; a panic inside leaves nothing half written.
fn ram<T>(lock: &std::sync::Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}
type Record = Box<dyn FnOnce() + Send>;
/// The recorder thread, and records waiting for one when it could not be
/// started. A record is never written by the thread that sent its abort.
#[derive(Default)]
struct Records {
    sender: Option<mpsc::Sender<Record>>,
    waiting: Vec<Record>,
    /// Test seam: refuse this many thread starts.
    #[cfg(test)]
    refuse: usize,
}
impl Records {
    fn deliver(&mut self) {
        if self.sender.is_none() {
            #[cfg(test)]
            if self.refuse > 0 {
                self.refuse -= 1;
                log::error!("Automatic abort recorder thread could not be started: test");
                return;
            }
            self.sender = start_recorder();
        }
        let Some(sender) = self.sender.clone() else {
            return;
        };
        for record in std::mem::take(&mut self.waiting) {
            if let Err(unsent) = sender.send(record) {
                // The thread is gone: start another with the next attempt.
                self.waiting.push(unsent.0);
                self.sender = None;
            }
        }
    }
}

#[derive(Default)]
struct Claims {
    /// A claim, or a Clear of one, that is not finished: until it is, its
    /// record is not on disk. Holds Launch, Fire, Clear and Reset.
    in_flight: bool,
    /// Claimed, and the runtime does not say so yet.
    unapplied: bool,
    /// Launches being saved now, and all there ever were.
    saving: usize,
    launches: u64,
    /// A station mode change is replacing the runtime's qualification.
    switching: bool,
    /// The in-flight owner is a Clear: the claim it clears may be gone soon.
    clearing: bool,
}
/// The runtime's qualification as of the last release of the GSE lock.
#[derive(Default)]
struct Published {
    claimed: bool,
    fire_committed: bool,
}
#[derive(Default)]
pub(crate) struct AbortOwner {
    claims: std::sync::Mutex<Claims>,
    published: std::sync::Mutex<Published>,
    finished: std::sync::Condvar,
    records: std::sync::Mutex<Records>,
    /// Cycles the abort watch finished deciding.
    #[cfg(test)]
    pub(crate) cycles: std::sync::atomic::AtomicUsize,
}
impl AbortOwner {
    pub(super) fn adopt(&self, rt: &mut Runtime) {
        let mut claims = ram(&self.claims);
        if std::mem::take(&mut claims.unapplied) {
            latch(rt);
            ram(&self.published).claimed = true;
        }
    }
    pub(super) fn publish(&self, rt: &Runtime) {
        let mut published = ram(&self.published);
        published.claimed = rt.operational.saved.automatic_abort_claimed;
        published.fire_committed = rt.operational.saved.qualification.stage()
            == gse_sequence::qualification::MissionStage::Fire;
    }
    /// A claim being sent or recorded, or a Clear being saved.
    pub(crate) fn in_flight(&self) -> bool {
        ram(&self.claims).in_flight
    }
    /// No claim is latched, being sent or recorded, or being cleared, and no
    /// mode change is replacing the runtime that says so.
    fn ended(&self) -> bool {
        let claims = ram(&self.claims);
        !claims.in_flight && !claims.switching && !self.claimed(&claims)
    }
    /// A Launch is being saved: whether it is one is not decided yet.
    pub(super) fn launch_saving(&self) -> bool {
        ram(&self.claims).saving != 0
    }
    /// The Launches admitted so far. None while one is being saved.
    pub(super) fn launches(&self) -> Option<u64> {
        let claims = ram(&self.claims);
        (claims.saving == 0).then_some(claims.launches)
    }
    pub(super) fn fire_committed(&self) -> bool {
        !crate::runtime_mode::is_hitl() && ram(&self.published).fire_committed
    }
    fn claimed(&self, claims: &Claims) -> bool {
        claims.unapplied || ram(&self.published).claimed
    }
    fn open(&self, claims: &Claims, hitl: bool) -> Result<u64, Closed> {
        if claims.clearing {
            Err(Closed::Busy)
        } else if !hitl && self.claimed(claims) {
            Err(Closed::Refused)
        } else if claims.in_flight {
            // Another abort being recorded, or a Clear being saved.
            Err(Closed::Busy)
        } else if claims.saving != 0 || claims.switching {
            Err(Closed::Later)
        } else if !hitl && ram(&self.published).fire_committed {
            Err(Closed::Refused)
        } else {
            Ok(claims.launches)
        }
    }
    /// What an abort may still become: the Launches admitted so far, to be
    /// compared when it is taken.
    fn check(&self, hitl: bool) -> Result<u64, Closed> {
        self.open(&ram(&self.claims), hitl)
    }
    fn take(
        &self,
        hitl: bool,
        launches: u64,
        token: crate::runtime_mode::ModeToken,
    ) -> Result<bool, Closed> {
        let mut claims = ram(&self.claims);
        // Still the mode it was decided in: a switch that is not excluded by
        // `open` either has not stored its mode yet, or is finished.
        if self.open(&claims, hitl)? != launches || !token.is_current() {
            return Ok(false);
        }
        claims.in_flight = true;
        claims.unapplied = !hitl;
        Ok(true)
    }
    /// Admit a Launch before its first write. `fire`: a claim that was never
    /// cleared refuses it too.
    pub(super) fn admit_launch(self: &Arc<Self>, fire: bool) -> Option<LaunchHold> {
        let mut claims = ram(&self.claims);
        if claims.in_flight || (fire && self.claimed(&claims)) {
            return None;
        }
        claims.saving += 1;
        claims.launches += 1;
        Some(LaunchHold(self.clone()))
    }
    pub(super) fn launch_refused(&self, fire: bool) -> bool {
        let claims = ram(&self.claims);
        claims.in_flight || (fire && self.claimed(&claims))
    }
    /// For a Clear, which excludes new aborts and Fire while it runs.
    fn reserve(&self) -> bool {
        let mut claims = ram(&self.claims);
        if claims.in_flight {
            return false;
        }
        claims.in_flight = true;
        claims.clearing = true;
        true
    }
    fn release(&self) {
        let mut claims = ram(&self.claims);
        claims.in_flight = false;
        claims.clearing = false;
        drop(claims);
        self.finished.notify_all();
    }
    /// Run on the recorder thread, in order. It may wait on a disk. If no
    /// thread can be started, it waits (the claim stays in flight and
    /// latched) until one can: `start` is tried again by the overpressure
    /// thread and by every later record.
    pub(crate) fn record(&self, record: impl FnOnce() + Send + 'static) {
        let mut records = ram(&self.records);
        records.waiting.push(Box::new(record));
        records.deliver();
        if !records.waiting.is_empty() {
            log::error!(
                "{} automatic abort record(s) wait for a recorder thread; Launch and Fire stay refused",
                records.waiting.len()
            );
        }
    }
    /// Before it is needed, so that an abort starts no thread; and again
    /// after a start failed.
    pub(crate) fn start(&self) {
        ram(&self.records).deliver();
    }
    #[cfg(test)]
    pub(crate) fn refuse_recorder_starts(&self, starts: usize) {
        ram(&self.records).refuse = starts;
    }
    /// Wait until no claim or Clear is unfinished. False: not in time.
    pub(crate) fn finished_within(&self, timeout: std::time::Duration) -> bool {
        let (claims, timeout) = self
            .finished
            .wait_timeout_while(ram(&self.claims), timeout, |claims| claims.in_flight)
            .unwrap_or_else(PoisonError::into_inner);
        drop(claims);
        !timeout.timed_out()
    }
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        assert!(
            self.finished_within(std::time::Duration::from_secs(30)),
            "the automatic abort was not recorded"
        );
    }
}
fn start_recorder() -> Option<mpsc::Sender<Record>> {
    let (sender, records) = mpsc::channel::<Record>();
    std::thread::Builder::new()
        .name("auto_abort_record".to_string())
        .spawn(move || {
            for record in records {
                // A failed record must not cost the next one.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(record));
            }
        })
        .inspect_err(|error| {
            log::error!("Automatic abort recorder thread could not be started: {error}")
        })
        .ok()?;
    Some(sender)
}
enum Closed {
    Refused,
    Busy,
    Later,
}
fn latch(rt: &mut Runtime) {
    rt.operational.saved.automatic_abort_claimed = true;
    rt.operational.running = false;
    rt.engine.claimed = true;
    rt.engine.status.phase = Phase::Fault;
    rt.engine.status.message =
        "Automatic abort requested; clear GSE abort before another operation".into();
}

/// A Launch whose outcome is not decided yet. Declared before the runtime
/// guard, so that the guard publishes the outcome before this is released.
pub(super) struct LaunchHold(Arc<AbortOwner>);
impl Drop for LaunchHold {
    fn drop(&mut self) {
        ram(&self.0.claims).saving -= 1;
    }
}
/// Keeps automatic aborts undecided while a mode change replaces the
/// qualification they are latched in.
pub(crate) struct ModeSwitchHold(Arc<AbortOwner>);
impl Drop for ModeSwitchHold {
    fn drop(&mut self) {
        ram(&self.0.claims).switching = false;
    }
}
pub(crate) fn hold_for_mode_switch(state: &AppState) -> Result<ModeSwitchHold, String> {
    let mut claims = ram(&state.gse.abort.claims);
    if claims.in_flight {
        return Err("an automatic abort is being recorded".into());
    }
    claims.switching = true;
    drop(claims);
    Ok(ModeSwitchHold(state.gse.abort.clone()))
}

struct InFlight {
    owner: Arc<AbortOwner>,
    operator_claim: Option<OperatorDispatchClaim>,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        // Its dispatch lease ends first: nothing finished still holds one.
        drop(self.operator_claim.take());
        self.owner.release();
    }
}
/// An admitted automatic abort (or a Clear) and its dispatch. Dropping an
/// abort's claim hands its record to the recorder thread; it stays in flight
/// until the record is on disk or its save failed.
pub(crate) struct AutomaticAbortClaim {
    runtime: Arc<Owner>,
    in_flight: Option<InFlight>,
    durable: bool,
}
impl Drop for AutomaticAbortClaim {
    fn drop(&mut self) {
        let in_flight = self.in_flight.take();
        if !self.durable {
            return;
        }
        let runtime = self.runtime.clone();
        self.runtime.abort.record(move || {
            let _in_flight = in_flight;
            // Taking the lock puts the claim into the runtime, so this save
            // has it, and so has every later one. A save that began before
            // ends before this one: no older record overwrites it.
            let mut rt = runtime.lock().unwrap_or_else(PoisonError::into_inner);
            // Storage failure cannot suppress the critical abort. The RAM latch
            // and persist_error still block Fire; durability is not claimed on
            // I/O error.
            let saved = rt.operational.persist();
            drop(rt);
            if let Err(error) = saved {
                log::error!(
                    "Automatic abort could not be persisted; abort sent, Fire blocked: {error}"
                );
            }
        });
    }
}

// Safety catalog (About safety): no-automatic-abort-after-launch. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn stage_allows_automatic_abort(stage: FlightState) -> bool {
    matches!(
        stage,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    )
}

/// How long the Flight Computer's last reported post-launch phase keeps the
/// automatic aborts refused after it was received. The FC reports its state
/// several times a second in flight; an FC unheard for this long (switched off
/// after a recovery, or out of radio range) no longer holds them.
pub(crate) const FC_POST_LAUNCH_HOLD_MS: u64 = 60_000;

/// The Flight Computer reported a launch, flight, landed or recovery phase in
/// the last [`FC_POST_LAUNCH_HOLD_MS`] (its BOARD_STATE_STATUS or its own
/// FLIGHT_STATE, `fc_phase`), whatever the station's own state says. After a
/// station restart mid-flight with the launch journal lost, the station boots
/// in Startup and its own state may not follow the FC at once (or at all,
/// after an Aborted restore); this keeps every automatic abort and automatic
/// valve action refused meanwhile (Rylan 2026-12-26: "auto abort should not
/// trigger after launch"). A manual Abort is never affected.
// Safety catalog (About safety): no-automatic-abort-after-launch. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn fc_reports_post_launch(state: &AppState) -> bool {
    let now = crate::telemetry_task::get_current_timestamp_ms();
    state.fc_phase.snapshot().is_some_and(|seen| {
        matches!(
            seen.phase,
            FlightState::Launch
                | FlightState::Ascent
                | FlightState::Coast
                | FlightState::Apogee
                | FlightState::Descent
                | FlightState::Reefing
                | FlightState::InFlight
                | FlightState::Landed
                | FlightState::Recovery
        ) && now.saturating_sub(seen.received_ms) <= FC_POST_LAUNCH_HOLD_MS
    })
}

pub(crate) enum Decision {
    Claimed(AutomaticAbortClaim),
    /// A disconnect abort while in Startup, where none is armed.
    Startup(FlightState),
    /// A Launch is being saved. Whether this abort may go depends on the
    /// outcome: decide again later.
    LaunchSaving,
    /// Another abort's record, or a Clear, is being saved: not now, and
    /// perhaps once it is done.
    Busy,
    Unavailable,
}
#[cfg(test)]
impl Decision {
    fn claimed(self) -> Option<AutomaticAbortClaim> {
        match self {
            Self::Claimed(claim) => Some(claim),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) fn claim_automatic_abort(state: &AppState) -> Option<AutomaticAbortClaim> {
    claim_automatic_abort_for_generation(state, automatic_generation(state))
}

#[cfg(test)]
pub(crate) fn claim_automatic_abort_for_generation(
    state: &AppState,
    generation: u64,
) -> Option<AutomaticAbortClaim> {
    decide_automatic_abort(state, generation).claimed()
}

pub(crate) fn decide_automatic_abort(state: &AppState, generation: u64) -> Decision {
    claim_from_source(state, false, generation, None)
}

#[cfg(test)]
pub(crate) fn claim_liveness_abort(state: &AppState) -> Decision {
    claim_from_source(state, true, automatic_generation(state), None)
}

/// `token`: the station mode the disconnect was seen in.
pub(crate) fn decide_liveness_abort(
    state: &AppState,
    token: crate::runtime_mode::ModeToken,
) -> Decision {
    claim_from_source(state, true, automatic_generation(state), Some(token))
}

/// The last automatic abort is over: its claim was cleared (Clear GSE abort,
/// Reset all boards) and no reset or recovery is open. A reset drops the claim
/// part-way and can still fail; its barrier stays closed until it is finished.
/// The claim is read first, because the barrier is closed before a reset
/// touches the claim.
pub(crate) fn automatic_abort_ended(state: &AppState) -> bool {
    state.gse.abort.ended()
        && state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::SeqCst)
            == 0
}

/// True from the Launch press on until Launch is unlocked again: Fire is
/// committed, Launch is locked by a real attempt (the launch journal), the
/// station is in a launch, flight, landed or recovery state, or the Flight
/// Computer reports one ([`fc_reports_post_launch`]). Launch is
/// unlocked again only by the station's own release (every board reads back
/// healthy in Startup or Idle, which Reset all boards also reaches) or by the
/// undo of a Launch that reached no board; the station is then before a new
/// launch. None when that cannot be read at once (a Launch is being saved,
/// or the journal is busy): undecided. Reads only; never waits or spins.
pub(crate) fn launch_happened(state: &AppState) -> Option<bool> {
    let owner = &state.gse.abort;
    if owner.fire_committed()
        || fc_reports_post_launch(state)
        || matches!(
            state.local_flight_state_snapshot(),
            FlightState::Launch
                | FlightState::Ascent
                | FlightState::Coast
                | FlightState::Apogee
                | FlightState::Descent
                | FlightState::Reefing
                | FlightState::InFlight
                | FlightState::Landed
                | FlightState::Recovery
        )
    {
        return Some(true);
    }
    if owner.launch_saving() {
        return None;
    }
    match state.launch_history.try_lock() {
        Ok(history) => Some(history.launch_locked()),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner().launch_locked()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Never waits for a disk, or for a lock that is held across a disk write.
fn claim_from_source(
    state: &AppState,
    liveness: bool,
    generation: u64,
    token: Option<crate::runtime_mode::ModeToken>,
) -> Decision {
    let Some(operator_claim) = claim_abort_dispatch(state, generation) else {
        return Decision::Unavailable;
    };
    let owner = &state.gse.abort;
    loop {
        let mode = crate::runtime_mode::token();
        if token.is_some_and(|token| token != mode) {
            return Decision::Unavailable;
        }
        let hitl = mode.mode == crate::station_mode::Mode::Hitl;
        // Preserve the original general-claim short circuit: a held/latched
        // claim must not acquire the flight-state mutex unnecessarily.
        let launches = match owner.check(hitl) {
            Ok(launches) => launches,
            Err(Closed::Later) => return Decision::LaunchSaving,
            Err(Closed::Busy) => return Decision::Busy,
            Err(Closed::Refused) => return Decision::Unavailable,
        };
        match launch_inhibited(state) {
            Some(false) => {}
            Some(true) => return Decision::Unavailable,
            // A Launch admitted meanwhile: the check above says so.
            None => continue,
        }
        let stage = state.local_flight_state_snapshot();
        // Source-specific eligibility is checked at the same serialized claim
        // decision as the latch. Disconnect aborts arm from the Idle
        // mission phase onward; only Startup is exempt.
        if liveness
            && crate::mission_phase::safety_phase(stage)
                == crate::mission_phase::MissionPhase::Startup
        {
            return Decision::Startup(stage);
        }
        if !stage_allows_automatic_abort(stage) || fc_reports_post_launch(state) {
            return Decision::Unavailable;
        }
        #[cfg(test)]
        between::here(between::Point::ClaimTaken);
        match owner.take(hitl, launches, mode) {
            Ok(true) => {
                return Decision::Claimed(AutomaticAbortClaim {
                    runtime: state.gse.clone(),
                    in_flight: Some(InFlight {
                        owner: owner.clone(),
                        operator_claim: Some(operator_claim),
                    }),
                    durable: !hitl,
                });
            }
            // A Launch or a mode change came and went since the check.
            Ok(false) => continue,
            Err(Closed::Later) => return Decision::LaunchSaving,
            Err(Closed::Busy) => return Decision::Busy,
            Err(Closed::Refused) => return Decision::Unavailable,
        }
    }
}

/// A Launch is on record. None: a Launch is being saved, which holds this
/// record across its disk write (and nothing else does).
pub(super) fn launch_inhibited(state: &AppState) -> Option<bool> {
    loop {
        match state.launch_history.try_lock() {
            Ok(history) => return Some(history.automatic_actions_inhibited()),
            Err(TryLockError::Poisoned(poisoned)) => {
                return Some(poisoned.into_inner().automatic_actions_inhibited());
            }
            Err(TryLockError::WouldBlock) if state.gse.abort.launch_saving() => return None,
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_micros(200))
            }
        }
    }
}

/// The boundary every automatic abort passes, and the automatic valve actions
/// before Launch. Waits for nothing. None: a Launch is being saved.
pub(super) fn abort_boundary(state: &AppState) -> Option<bool> {
    within_abort_boundary(state, || ()).map(|within| within.is_some())
}
/// `apply` (atomics only) runs inside the boundary or not at all: no Launch is
/// admitted between the check and it.
pub(super) fn within_abort_boundary<T>(
    state: &AppState,
    apply: impl FnOnce() -> T,
) -> Option<Option<T>> {
    let owner = &state.gse.abort;
    let hitl = crate::runtime_mode::is_hitl();
    loop {
        let before = {
            let claims = ram(&owner.claims);
            if claims.saving != 0 || claims.switching {
                return None;
            }
            claims.launches
        };
        let Some(inhibited) = launch_inhibited(state) else {
            return None;
        };
        if inhibited
            || (!hitl && owner.fire_committed())
            || !stage_allows_automatic_abort(state.local_flight_state_snapshot())
            || fc_reports_post_launch(state)
        {
            return Some(None);
        }
        let claims = ram(&owner.claims);
        if claims.launches == before && claims.saving == 0 {
            return Some(Some(apply()));
        }
    }
}

/// Claimed, before any of its slower bookkeeping: latch, queue and transmit.
/// Only transmits: received packets are the router worker's, and their
/// handlers wait for station state.
pub(crate) fn send_claimed(
    state: &AppState,
    router: &Arc<sedsnet::router::Router>,
    claim: &AutomaticAbortClaim,
    reason: &str,
    cause: crate::abort_retirement::AbortCause,
) -> sedsnet::TelemetryResult<()> {
    debug_assert!(claim.in_flight.is_some());
    // A radio statistics read gives the radio back at once.
    crate::comms::radio_link_stats::note_abort_requested();
    state.set_abort_indicator_latched(true);
    crate::telemetry_task::queue_automatic_abort_packet(router, reason, cause)?;
    if let Err(error) = crate::telemetry_task::dispatch_abort_tx(router) {
        log::error!("failed to flush automatic abort: {error:?}");
    }
    Ok(())
}

/// For a Clear: excludes automatic aborts and Fire until it is dropped. None
/// while an abort is being sent or recorded.
pub(super) fn reserve_abort_clear(state: &AppState) -> Option<AutomaticAbortClaim> {
    state.gse.abort.reserve().then(|| AutomaticAbortClaim {
        runtime: state.gse.clone(),
        // Existing explicit clear already owns its outer dispatch reservation.
        in_flight: Some(InFlight {
            owner: state.gse.abort.clone(),
            operator_claim: None,
        }),
        durable: false,
    })
}

#[cfg(test)]
mod disk_stall_tests;

#[cfg(test)]
pub(super) mod tests;

#[cfg(test)]
mod launch_inhibition_tests {
    use super::*;

    #[tokio::test]
    async fn launch_inhibits_automatic_abort_despite_delayed_state_and_clock_reset() {
        let state = crate::state::tests::test_app_state().await;
        crate::gse::qualified_launch_proofs_for_test(&state);
        state.set_local_flight_state(FlightState::Armed);
        super::super::inhibit_automatic_actions_for_launch(&state).unwrap();
        for stage in [
            FlightState::Armed,
            FlightState::Idle,
            FlightState::Startup,
            FlightState::Launch,
        ] {
            // A still-active fill with missing pressure would otherwise fault and
            // automatically close/open valves on the next real controller tick.
            state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
            state.set_preexisting_flight_state_for_test(stage);
            state.reset_launch_clock();
            assert!(!super::super::automatic_abort_allowed(&state));
            assert!(claim_automatic_abort(&state).is_none());
            for command in [
                TelemetryCommand::AutomaticNitrogenClose {
                    generation: crate::gse::automatic_generation(&state),
                },
                TelemetryCommand::AutomaticNitrousClose {
                    generation: crate::gse::automatic_generation(&state),
                },
            ] {
                assert!(crate::telemetry_task::command_at_dispatch(&state, command).is_none());
            }
            assert!(
                crate::telemetry_task::command_at_dispatch(&state, TelemetryCommand::Abort)
                    .is_some()
            );
            assert!(
                super::super::inhibit_automatic_actions_for_launch(&state).is_err(),
                "T-clock reset cannot admit launch twice"
            );
            super::super::tick(&state, false);
            super::super::pause_fill_for_recoverable_fault(&state, "late board error");
            super::super::start_fill_after_automatic_zero(
                &state,
                crate::gse::automatic_generation(&state),
            );
            super::super::report_safety(&state);
            assert_eq!(
                state.gse.lock().unwrap().engine.status.phase,
                Phase::Filling,
                "post-launch automatic tick/cancel must not change valve sequencing"
            );
        }
    }

    #[tokio::test]
    async fn launch_cannot_overtake_an_admitted_automatic_abort() {
        let state = crate::state::tests::test_app_state().await;
        state.set_local_flight_state(FlightState::Armed);
        let claim = claim_automatic_abort(&state).expect("prelaunch automatic abort admission");
        assert!(super::super::inhibit_automatic_actions_for_launch(&state).is_err());
        drop(claim);
    }
}
