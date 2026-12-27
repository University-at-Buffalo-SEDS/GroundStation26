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
    /// Seeded at station start from the recording (`seed`): no 60 s expiry;
    /// it lasts until a pre-launch FC report, Launch unlock or Reset all.
    seeded: bool,
}

pub(crate) mod seed;

/// At least this often a still-reporting FC is recorded (`should_record`).
const RECORD_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
pub struct Tracker(
    Mutex<Option<Observation>>,
    Mutex<Hold>,
    /// The last FC report recorded to the telemetry DB: when, and its value.
    Mutex<Option<(std::time::Instant, u8)>>,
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
                        seeded: false,
                    };
                }
                if !hold.blocked {
                    hold.since = Some((std::time::Instant::now(), generation));
                }
            }
            _ => {}
        }
    }
    /// Whether this FC FLIGHT_STATE report goes to the telemetry DB: on a
    /// change of value, and at least every [`RECORD_EVERY`] otherwise.
    pub(crate) fn should_record(&self, value: u8) -> bool {
        let mut last = self.2.lock().unwrap();
        let now = std::time::Instant::now();
        let due = last.is_none_or(|(at, seen)| seen != value || at.elapsed() >= RECORD_EVERY);
        if due {
            *last = Some((now, value));
        }
        due
    }
    #[cfg(test)]
    pub(crate) fn seed_hold_for_test(&self, generation: u64) {
        self.seed_hold(generation);
    }
    /// Launch was unlocked: the hold ends, and an FC that still reports a
    /// post-launch phase holds again only after reporting a pre-launch one.
    pub(crate) fn release_hold(&self) {
        *self.1.lock().unwrap() = Hold {
            since: None,
            blocked: true,
            seeded: false,
        };
    }
    /// Station start after a recent post-launch FC report on record: holds
    /// until a pre-launch FC report, Launch unlock or Reset all, with no
    /// 60 s expiry (the FC may not be heard at all).
    fn seed_hold(&self, generation: u64) {
        *self.1.lock().unwrap() = Hold {
            since: Some((std::time::Instant::now(), generation)),
            blocked: false,
            seeded: true,
        };
    }
    /// The FC reported a post-launch phase within [`POST_LAUNCH_HOLD`] (or
    /// the hold was seeded at station start), in this automatic generation,
    /// and nothing ended the hold since.
    pub(crate) fn post_launch_hold(&self, generation: u64) -> bool {
        let hold = self.1.lock().unwrap();
        hold.since.is_some_and(|(at, held)| {
            held == generation && (hold.seeded || at.elapsed() <= POST_LAUNCH_HOLD)
        })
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
