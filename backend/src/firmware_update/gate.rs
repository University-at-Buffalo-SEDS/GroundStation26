//! When the station refuses to talk to a board's OTA receiver at all.
//!
//! OTA (updates and receiver probes) runs only while nothing is under way:
//! everything that holds a station mode change (`station_mode_switch::
//! station_busy`: a pending or sent Launch, the countdown, a GSE sequence,
//! turbocharge, cold flow, an automatic abort being recorded, shutdown), and
//! besides that any launch clock (T+ included), a Valve Board fill/launch
//! sequence (also when its last report is no longer current), and every
//! flight state other than Startup and Idle. The check runs at admission and
//! again during the transfer; a refusal mid-transfer stops it before FINISH.
//! It never sends anything.
use crate::state::AppState;
use crate::types::FlightState;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Why OTA is refused right now, if it is.
pub(crate) fn ota_refusal(state: &AppState) -> Option<String> {
    let flight = state.local_flight_state_snapshot();
    if !matches!(flight, FlightState::Startup | FlightState::Idle) {
        return Some(format!(
            "the station is in {flight:?}; firmware updates run only in Startup or Idle"
        ));
    }
    if state.launch_clock_snapshot().kind != crate::telemetry_db::LaunchClockKind::Idle {
        return Some("the launch clock is running".into());
    }
    if state.launch_sequence_command_pending.load(Ordering::SeqCst) {
        return Some(crate::launch_mode_gate::LAUNCH_PENDING.into());
    }
    match state.operator_queue.fill_launch_activity() {
        Some(true) => return Some("a fill/launch sequence is active".into()),
        None if state.operator_queue.fill_launch_last_reported_active() => {
            return Some(
                "the fill/launch sequence state is unknown (the last Valve Board report said a sequence was active)"
                    .into(),
            );
        }
        _ => {}
    }
    crate::station_mode_switch::station_busy(state, false)
}

/// The gate a transfer re-checks while it runs.
pub(crate) type OtaGate = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub(crate) fn for_state(state: Arc<AppState>) -> OtaGate {
    Arc::new(move || ota_refusal(&state))
}

/// Runs the gate off the async workers (the GSE check may wait briefly).
pub(crate) async fn check(gate: &OtaGate) -> Result<(), String> {
    let gate = gate.clone();
    match tokio::task::spawn_blocking(move || gate()).await {
        Ok(None) => Ok(()),
        Ok(Some(reason)) => Err(format!(
            "stopped before the board committed anything: {reason}"
        )),
        Err(_) => Err("the OTA safety check failed; stopped".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refuses_outside_startup_idle_and_while_a_launch_is_pending() {
        let state = crate::state::tests::test_app_state().await;
        *state.state.lock().unwrap() = FlightState::Idle;
        assert_eq!(ota_refusal(&state), None);
        for flight in [
            FlightState::PreFill,
            FlightState::NitrousFill,
            FlightState::Armed,
            FlightState::Launch,
            FlightState::InFlight,
            FlightState::Landed,
            FlightState::Aborted,
        ] {
            *state.state.lock().unwrap() = flight;
            let reason = ota_refusal(&state).expect("refused");
            assert!(reason.contains("Startup or Idle"), "{reason}");
        }
        *state.state.lock().unwrap() = FlightState::Startup;
        assert_eq!(ota_refusal(&state), None);
        state
            .launch_sequence_command_pending
            .store(true, Ordering::SeqCst);
        assert_eq!(
            ota_refusal(&state).as_deref(),
            Some(crate::launch_mode_gate::LAUNCH_PENDING)
        );
        state
            .launch_sequence_command_pending
            .store(false, Ordering::SeqCst);
        let hold = state.launch_mode_gate.admit().unwrap();
        assert!(ota_refusal(&state).is_some());
        drop(hold);
        assert_eq!(ota_refusal(&state), None);
        let gate = for_state(state.clone());
        assert!(check(&gate).await.is_ok());
        *state.state.lock().unwrap() = FlightState::Armed;
        assert!(check(&gate).await.unwrap_err().contains("Armed"));
    }
}
