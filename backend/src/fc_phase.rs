//! The Flight Computer's detailed phase (Ascent, Coast, Apogee, Descent,
//! Reefing, Landed, Recovery...).
//!
//! Under the state-split contract the network FLIGHT_STATE carries only
//! InFlight (16) for Ascent..Reefing and Landed (13) for Landed and Recovery.
//! The detailed phase reaches the GS only through the FC's own state report:
//! its BOARD_STATE_STATUS readback (byte 2), or a retired detailed FLIGHT_STATE
//! from old FC firmware. The GS shows "In flight" with this phase beside it,
//! and the deployment notifications follow its edges.
use crate::types::FlightState;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The FC's BOARD_STATE_STATUS readback.
    FcStateReport,
    /// The FC's own FLIGHT_STATE report.
    FcFlightState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub phase: FlightState,
    pub source: Source,
    /// Wall-clock receipt time (ms).
    pub received_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FcPhaseDto {
    pub value: u8,
    pub label: String,
    pub source: Source,
    pub age_ms: u64,
}

/// How long the Flight Computer's last post-launch report keeps automatic
/// aborts refused (`gse::fc_reports_post_launch`). The FC reports its state
/// several times a second in flight; an FC unheard for this long (switched off
/// after a recovery, or out of radio range) no longer holds them.
pub(crate) const POST_LAUNCH_HOLD: std::time::Duration = std::time::Duration::from_secs(60);

/// The FC's post-launch hold: when it last reported a launch, flight, landed
/// or recovery phase (monotonic), in which automatic generation (Reset all).
#[derive(Default)]
struct Hold {
    since: Option<(std::time::Instant, u64)>,
    /// Released (Launch unlocked, or Reset all): a post-launch report holds
    /// again only after the FC has reported a pre-launch phase.
    blocked: bool,
    /// Seeded at station start from the recording (`seed`), with the phase
    /// on record: no 60 s expiry; it lasts until a pre-launch FC report,
    /// Launch unlock or Reset all.
    seeded: Option<u8>,
}

/// How an `fc_phase_report` row came to be (its `kind` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// A FLIGHT_STATE the FC sent.
    Live = 0,
    /// No FC report: the phase of a seeded hold still active, carried forward
    /// so a further restart seeds again (`Tracker::carry_write`).
    Carried = 1,
    /// The FC's phase restated as a new segment opens while a hold lasts
    /// (`Tracker::segment_start_write`).
    Restated = 2,
    /// Not an FC report: the recording still ran, every [`RECORD_EVERY`]
    /// while nothing else was written (`Tracker::alive_write`), so the seed
    /// judges how long the FC had been silent when recording stopped by the
    /// same host clock as the FC rows.
    Alive = 3,
    /// Not an FC report: the hold was ended (Reset all or Launch unlocked),
    /// so a restart does not seed it again (`Tracker::ended_write`). An FC
    /// post-launch report after it seeds nothing until a pre-launch one.
    Ended = 4,
}

/// The phase of a hold seeded because the station could not tell how the
/// recording ended (unreadable, or the segment written last unknown): held
/// fail-closed, and carried forward with this value.
pub(crate) const UNSURE_PHASE: u8 = 0xFF;

/// What was last written to `fc_phase_report`.
#[derive(Default)]
struct Recorder {
    /// Any row, live or not.
    written: Option<std::time::Instant>,
    /// The last live report recorded: when, and its value.
    live: Option<(std::time::Instant, u8)>,
    /// An ended marker was written this run and the FC has not reported a
    /// pre-launch phase since: each new segment restates it.
    ended: bool,
}

/// One `fc_phase_report` row, stamped now: wall clock, and the computer's
/// boot id and time since boot, which judge its age at a start in the same
/// boot whatever the wall clock does (`seed`).
fn report_row(f_state: u8, kind: RowKind) -> crate::telemetry_db::DbWrite {
    crate::telemetry_db::DbWrite::FcPhase {
        timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        f_state: f_state as i64,
        mono_ms: seed::uptime_ms().and_then(|ms| i64::try_from(ms).ok()),
        boot_id: seed::boot_id(),
        kind: kind as i64,
    }
}

pub(crate) mod seed;

/// At least this often a still-reporting FC is recorded (`should_record`).
const RECORD_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
pub struct Tracker(
    Mutex<Option<Observation>>,
    Mutex<Hold>,
    /// What was last written to `fc_phase_report`.
    Mutex<Recorder>,
    /// The current layout names no Flight Computer: a seeded hold does not
    /// count meanwhile (`note_layout`).
    std::sync::atomic::AtomicBool,
    /// Nitrogen and Nitrous opens the operator confirmed during a seeded
    /// hold, admitted and not yet dispatched (`gse::overpressure`).
    Mutex<[Option<std::time::Instant>; 2]>,
    /// The ring held FC rows at station start (`seed`).
    std::sync::atomic::AtomicBool,
);

impl Tracker {
    pub fn snapshot(&self) -> Option<Observation> {
        *self.0.lock().unwrap()
    }
    pub fn dto(&self, now_ms: u64) -> Option<FcPhaseDto> {
        self.snapshot().map(|seen| FcPhaseDto {
            value: seen.phase as u8,
            label: crate::mission_phase::detailed_label(seen.phase).to_string(),
            source: seen.source,
            age_ms: now_ms.saturating_sub(seen.received_ms),
        })
    }
    /// Any FC report, Idle and the fill states included: a pre-launch phase
    /// ends the hold at once, a post-launch one (re)starts it unless released.
    fn note_hold(&self, value: u8, generation: u64) {
        use FlightState as F;
        let Some(phase) = crate::types::u8_to_flight_state(value) else {
            return;
        };
        let mut hold = self.1.lock().unwrap();
        match phase {
            F::Startup
            | F::Idle
            | F::PreFill
            | F::FillTest
            | F::NitrogenFill
            | F::NitrousFill
            | F::Armed => *hold = Hold::default(),
            F::Launch
            | F::Ascent
            | F::Coast
            | F::Apogee
            | F::Descent
            | F::Reefing
            | F::InFlight
            | F::Landed
            | F::Recovery => {
                if hold.since.is_some_and(|(_, held)| held != generation) {
                    // Reset all since: the same as a release.
                    *hold = Hold {
                        since: None,
                        blocked: true,
                        seeded: None,
                    };
                }
                if !hold.blocked {
                    hold.since = Some((std::time::Instant::now(), generation));
                }
            }
            _ => {}
        }
    }
    /// The FC's own FLIGHT_STATE as received, before any acceptance gate:
    /// it feeds the post-launch hold.
    pub(crate) fn note_report(&self, value: u8, generation: u64) {
        self.note_hold(value, generation);
    }
    /// The row for this live FC FLIGHT_STATE report, if it is due: on a
    /// change of value, and at least every [`RECORD_EVERY`] otherwise.
    pub(crate) fn live_report_write(&self, value: u8) -> Option<crate::telemetry_db::DbWrite> {
        let mut last = self.2.lock().unwrap();
        let now = std::time::Instant::now();
        let due = last
            .live
            .is_none_or(|(at, seen)| seen != value || at.elapsed() >= RECORD_EVERY);
        due.then(|| {
            last.live = Some((now, value));
            last.written = Some(now);
            if value <= FlightState::Armed as u8 {
                last.ended = false;
            }
            report_row(value, RowKind::Live)
        })
    }
    /// The phase a carried or restated row states while a seeded hold is
    /// active: the FC's last live report if any (a pre-launch one would have
    /// ended the hold), else the phase on record.
    fn held_phase(&self, generation: u64, last: &Recorder) -> Option<u8> {
        let seeded = self.1.lock().unwrap().seeded;
        let phase = seeded?;
        self.post_launch_hold(generation)
            .then(|| last.live.map_or(phase, |(_, value)| value))
    }
    /// A carried row, every [`RECORD_EVERY`] while a seeded hold is active
    /// and no FC report was recorded in that time, so a further restart
    /// seeds again. Never written once the hold has ended.
    pub(crate) fn carry_write(&self, generation: u64) -> Option<crate::telemetry_db::DbWrite> {
        let mut last = self.2.lock().unwrap();
        if last.written.is_some_and(|at| at.elapsed() < RECORD_EVERY) {
            return None;
        }
        let phase = self.held_phase(generation, &last)?;
        last.written = Some(std::time::Instant::now());
        Some(report_row(phase, RowKind::Carried))
    }
    /// The first row of a new segment. While a hold lasts: the FC's last
    /// report restated whatever its age, or else the seeded phase carried.
    /// After a hold was ended: the ended marker again. Otherwise the FC's
    /// live report of the last [`RECORD_EVERY`] restated.
    pub(crate) fn segment_start_write(
        &self,
        generation: u64,
    ) -> Option<crate::telemetry_db::DbWrite> {
        let mut last = self.2.lock().unwrap();
        let seeded = self.1.lock().unwrap().seeded;
        let row = if self.post_launch_hold(generation) {
            // Whenever a hold lasts, whatever the age of the FC's last report.
            match (last.live, seeded) {
                (Some((_, value)), _) => report_row(value, RowKind::Restated),
                (None, Some(phase)) => report_row(phase, RowKind::Carried),
                (None, None) => return None,
            }
        } else if last.ended && self.released(generation) {
            report_row(0, RowKind::Ended)
        } else {
            match last.live {
                Some((at, value)) if at.elapsed() < RECORD_EVERY => {
                    report_row(value, RowKind::Restated)
                }
                // Once FC rows exist (this run, or in the ring at start),
                // every segment starts with one: a segment the ring pointer
                // names without the FC table then means its start rows were
                // lost (`seed`).
                _ if last.written.is_some()
                    || self.5.load(std::sync::atomic::Ordering::Acquire) =>
                {
                    report_row(0, RowKind::Alive)
                }
                _ => return None,
            }
        };
        last.written = Some(std::time::Instant::now());
        Some(row)
    }
    /// An alive row, every [`RECORD_EVERY`] while nothing else was written,
    /// once this run has written any FC row.
    pub(crate) fn alive_write(&self) -> Option<crate::telemetry_db::DbWrite> {
        let mut last = self.2.lock().unwrap();
        if last.written.is_none_or(|at| at.elapsed() < RECORD_EVERY) {
            return None;
        }
        last.written = Some(std::time::Instant::now());
        Some(report_row(0, RowKind::Alive))
    }
    /// The ended marker as the hold is released (Reset all, Launch unlock),
    /// once this run has written any FC row. The FC's next report is then
    /// recorded at once, not up to [`RECORD_EVERY`] later.
    pub(crate) fn ended_write(&self) -> Option<crate::telemetry_db::DbWrite> {
        let mut last = self.2.lock().unwrap();
        last.written?;
        last.written = Some(std::time::Instant::now());
        last.live = None;
        last.ended = true;
        Some(report_row(0, RowKind::Ended))
    }
    /// The hold was released (Launch unlock) or ended by Reset all (another
    /// automatic generation) and the FC has not reported pre-launch since.
    fn released(&self, generation: u64) -> bool {
        let hold = self.1.lock().unwrap();
        hold.blocked || hold.since.is_some_and(|(_, held)| held != generation)
    }
    /// A hold seeded fail-closed: the station could not tell how the
    /// recording ended.
    fn seed_unsure_hold(&self, generation: u64) {
        self.seed_hold(generation, UNSURE_PHASE);
    }
    #[cfg(test)]
    pub(crate) fn seed_hold_for_test(&self, generation: u64) {
        self.seed_hold(generation, FlightState::InFlight as u8);
    }
    #[cfg(test)]
    pub(crate) fn age_records_for_test(&self, by: std::time::Duration) {
        let mut last = self.2.lock().unwrap();
        if let Some(at) = &mut last.written {
            *at = at
                .checked_sub(by)
                .expect("monotonic clock past the test age");
        }
        if let Some((at, _)) = &mut last.live {
            *at = at
                .checked_sub(by)
                .expect("monotonic clock past the test age");
        }
    }
    /// Launch was unlocked: the hold ends, and an FC that still reports a
    /// post-launch phase holds again only after reporting a pre-launch one.
    pub(crate) fn release_hold(&self) {
        *self.1.lock().unwrap() = Hold {
            since: None,
            blocked: true,
            seeded: None,
        };
    }
    /// Station start after a recent post-launch FC report on record: holds
    /// until a pre-launch FC report, Launch unlock or Reset all, with no
    /// 60 s expiry (the FC may not be heard at all).
    fn seed_hold(&self, generation: u64, phase: u8) {
        // Seeded only with the FC in the layout (`seed::fc_in_mode`).
        self.3.store(false, std::sync::atomic::Ordering::Release);
        *self.1.lock().unwrap() = Hold {
            since: Some((std::time::Instant::now(), generation)),
            blocked: false,
            seeded: Some(phase),
        };
    }
    /// Whether the current layout's expected boards include the Flight
    /// Computer. Without one a seeded hold does not count (it is kept, and
    /// counts again once the FC is back in the layout). Refreshed each second
    /// while a hold is seeded (`seed::carry_forward_once`), so no hot path
    /// reads the layout file.
    pub(crate) fn note_layout(&self, boards: &std::collections::HashSet<crate::types::Board>) {
        self.3.store(
            !boards.contains(&crate::types::Board::FlightComputer),
            std::sync::atomic::Ordering::Release,
        );
    }
    /// A hold is seeded (active or not): the layout is worth watching.
    pub(crate) fn seeded(&self) -> bool {
        self.1.lock().unwrap().seeded.is_some()
    }
    /// A hold seeded at station start is active in this automatic generation.
    pub(crate) fn seeded_hold(&self, generation: u64) -> bool {
        let seeded = self.1.lock().unwrap().seeded.is_some();
        seeded && self.post_launch_hold(generation)
    }
    /// The FC reported a post-launch phase within [`POST_LAUNCH_HOLD`] (or
    /// the hold was seeded at station start), in this automatic generation,
    /// and nothing ended the hold since.
    pub(crate) fn post_launch_hold(&self, generation: u64) -> bool {
        let hold = self.1.lock().unwrap();
        hold.since.is_some_and(|(at, held)| {
            // A seeded hold has no expiry, and does not count in test fire
            // or while the current layout has no Flight Computer.
            held == generation
                && if hold.seeded.is_some() {
                    !crate::runtime_mode::is_test_fire()
                        && !self.3.load(std::sync::atomic::Ordering::Acquire)
                } else {
                    at.elapsed() <= POST_LAUNCH_HOLD
                }
        })
    }
    /// A confirmed supply open was admitted: its dispatch may send it.
    pub(crate) fn permit_supply_open(&self, supply: usize) {
        if let Some(slot) = self.4.lock().unwrap().get_mut(supply) {
            *slot = Some(std::time::Instant::now());
        }
    }
    /// The ring held FC rows at station start: every new segment starts
    /// with an FC row (`segment_start_write`).
    pub(crate) fn note_ring_has_fc(&self) {
        self.5.store(true, std::sync::atomic::Ordering::Release);
    }
    /// Drops a supply's open permit: a dispatch of that supply that does not
    /// open it (a close, a toggle that closes) leaves none behind.
    pub(crate) fn clear_supply_open_permit(&self, supply: usize) {
        if let Some(slot) = self.4.lock().unwrap().get_mut(supply) {
            *slot = None;
        }
    }
    /// Takes a supply open's permit if one was admitted within `within`.
    pub(crate) fn take_supply_open_permit(
        &self,
        supply: usize,
        within: std::time::Duration,
    ) -> bool {
        self.4
            .lock()
            .unwrap()
            .get_mut(supply)
            .and_then(Option::take)
            .is_some_and(|at| at.elapsed() <= within)
    }
    #[cfg(test)]
    pub(crate) fn layout_lacks_fc_for_test(&self) -> bool {
        self.3.load(std::sync::atomic::Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn age_hold_for_test(&self, by: std::time::Duration) {
        if let Some((at, _)) = &mut self.1.lock().unwrap().since {
            *at = at
                .checked_sub(by)
                .expect("monotonic clock past the test age");
        }
    }
    /// Records one FC report. Returns the previous phase when it changed.
    fn record(&self, next: FlightState, source: Source, now_ms: u64) -> Option<FlightState> {
        let mut slot = self.0.lock().unwrap();
        let previous = slot.map(|seen| seen.phase);
        // A bare InFlight (the network value) never hides a detailed in-flight
        // phase the FC already reported: it says nothing newer than it.
        let phase = match (previous, next) {
            (Some(prev), FlightState::InFlight) if prev.is_in_flight() => prev,
            _ => next,
        };
        *slot = Some(Observation {
            phase,
            source,
            received_ms: now_ms,
        });
        (previous != Some(phase)).then_some(previous).flatten()
    }
}

/// States the FC itself can be in (its global-state mapping), detailed or not.
fn fc_state(value: u8) -> Option<FlightState> {
    use FlightState as F;
    crate::types::u8_to_flight_state(value).filter(|state| {
        !matches!(
            state,
            F::Idle | F::PreFill | F::FillTest | F::NitrogenFill | F::NitrousFill
        )
    })
}

/// One FC state report. Deployment notifications follow the detailed edges
/// (Apogee->Descent drogue, Descent->Reefing main) the FC reports here.
pub fn observe(state: &crate::state::AppState, value: u8, source: Source, event_ms: i64) {
    state
        .fc_phase
        .note_hold(value, crate::gse::automatic_generation(state));
    let Some(next) = fc_state(value) else {
        return;
    };
    let now = crate::telemetry_task::get_current_timestamp_ms();
    let before = state.fc_phase.snapshot().map(|seen| seen.phase);
    let previous = state.fc_phase.record(next, source, now);
    // The FC in flight: PILOT opened (abort_after_pilot counts it only for a
    // Launch this station admitted; in HITL only after a phase transition).
    crate::abort_after_pilot::note_fc_phase(state, next);
    if let (Some(previous), Some(current)) = (previous, state.fc_phase.snapshot()) {
        crate::recovery_events::observe_fc_state(state, previous, current.phase, event_ms);
    }
    if let Some(current) = state.fc_phase.snapshot() {
        crate::sd_download::fc::observe_phase(state, current.phase);
    }
    if let Some(current) = state.fc_phase.snapshot()
        && before != Some(current.phase)
    {
        crate::flight_review::fc_phase_changed(state, current.phase, source, event_ms);
    }
    if before != state.fc_phase.snapshot().map(|seen| seen.phase) {
        let _ = state.state_tx.send(crate::web::FlightStateMsg {
            state: state.local_flight_state_snapshot(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FlightState as F;

    #[test]
    fn a_bare_in_flight_keeps_the_detailed_phase_and_labels_follow_it() {
        let tracker = Tracker::default();
        assert_eq!(tracker.record(F::Launch, Source::FcFlightState, 1), None);
        assert_eq!(
            tracker.record(F::InFlight, Source::FcFlightState, 2),
            Some(F::Launch)
        );
        assert_eq!(tracker.snapshot().unwrap().phase, F::InFlight);
        assert_eq!(
            tracker.record(F::Descent, Source::FcStateReport, 3),
            Some(F::InFlight)
        );
        assert_eq!(tracker.record(F::InFlight, Source::FcFlightState, 4), None);
        let dto = tracker.dto(10).unwrap();
        assert_eq!(
            (dto.value, dto.label.as_str(), dto.age_ms),
            (11, "Descent", 6)
        );
        assert_eq!(
            tracker.record(F::Landed, Source::FcFlightState, 5),
            Some(F::Descent)
        );
    }

    #[test]
    fn station_only_fill_states_are_never_an_fc_phase() {
        for value in [1u8, 2, 3, 4, 5, 17] {
            assert_eq!(fc_state(value), None, "{value}");
        }
        for value in [0u8, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16] {
            assert!(fc_state(value).is_some(), "{value}");
        }
    }

    #[tokio::test]
    async fn fc_reports_raise_the_deployment_notifications_from_detailed_edges() {
        let state = crate::state::tests::test_app_state().await;
        observe(&state, F::Launch as u8, Source::FcFlightState, 1_000);
        observe(&state, F::InFlight as u8, Source::FcFlightState, 2_000);
        observe(&state, F::Apogee as u8, Source::FcStateReport, 3_000);
        assert!(!crate::recovery_events::already_deployed(
            &state,
            crate::recovery_events::Deployment::Drogue
        ));
        observe(&state, F::Descent as u8, Source::FcStateReport, 4_000);
        assert!(crate::recovery_events::already_deployed(
            &state,
            crate::recovery_events::Deployment::Drogue
        ));
        observe(&state, F::InFlight as u8, Source::FcFlightState, 5_000);
        assert!(!crate::recovery_events::already_deployed(
            &state,
            crate::recovery_events::Deployment::Main
        ));
        observe(&state, F::Reefing as u8, Source::FcStateReport, 6_000);
        assert!(crate::recovery_events::already_deployed(
            &state,
            crate::recovery_events::Deployment::Main
        ));
    }
}
