//! When the station refuses to talk to a board's OTA receiver at all.
//!
//! OTA (updates and receiver probes) runs only while nothing is under way:
//! everything that holds a station mode change (`station_mode_switch::
//! station_busy`: a pending or sent Launch, the countdown, a GSE sequence,
//! turbocharge, cold flow, an automatic abort being recorded, shutdown), and
//! besides that any launch clock (T+ included), a Valve Board fill/launch
//! sequence (also when its last report is no longer current), and every
//! flight state other than Startup and Idle. The boards' own reports count
//! too: an FC phase past Idle, AB/VB still latched in Launch, a board that
//! reports Abort, and a Valve Board that is in the address book but has not
//! reported its sequence state since the station started. The check runs at
//! admission, before BEGIN, before every chunk and before FINISH; a refusal
//! mid-transfer stops it before the next chunk. It only reads; it never sends
//! anything.
use crate::state::AppState;
use crate::types::FlightState;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Why OTA is refused right now, if it is.
pub(crate) fn ota_refusal(state: &AppState) -> Option<String> {
    let valve_board_listed = state.topology_router.get().is_some_and(|router| {
        router
            .resolve_hostname(crate::types::Board::ValveBoard.sender_id())
            .is_some()
    });
    ota_refusal_with(state, valve_board_listed)
}

fn ota_refusal_with(state: &AppState, valve_board_listed: bool) -> Option<String> {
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
    // The boards' own reports (the readers of the HITL reset block).
    if let Some(fc) = state.fc_phase.snapshot().map(|seen| seen.phase)
        && !matches!(fc, FlightState::Startup | FlightState::Idle)
    {
        return Some(format!(
            "the FC reports {}; firmware updates run only while it is in Startup or Idle",
            crate::mission_phase::detailed_label(fc)
        ));
    }
    let latched = crate::board_recovery::latched_launch_boards(state);
    if !latched.is_empty() {
        return Some(format!("{} still report Launch", latched.join(" and ")));
    }
    if state.board_abort.masks().0 != 0 {
        return Some(
            crate::board_abort::blocked_message(state)
                .unwrap_or_else(|| "a board reports Abort".into()),
        );
    }
    match state.operator_queue.fill_launch_activity() {
        Some(true) => return Some("a fill/launch sequence is active".into()),
        None if state.operator_queue.fill_launch_last_reported_active() => {
            return Some(
                "the fill/launch sequence state is unknown (the last Valve Board report said a sequence was active)"
                    .into(),
            );
        }
        None if valve_board_listed && !state.operator_queue.fill_launch_ever_reported() => {
            return Some(
                "the fill/launch sequence state is unknown (the Valve Board has not reported it since the station started)"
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
    match refusal(gate).await {
        None => Ok(()),
        Some(reason) => Err(format!(
            "stopped before the board committed anything: {reason}"
        )),
    }
}

/// The gate's reason, run off the async workers; a failed check refuses.
pub(crate) async fn refusal(gate: &OtaGate) -> Option<String> {
    let gate = gate.clone();
    tokio::task::spawn_blocking(move || gate())
        .await
        .unwrap_or_else(|_| Some("the OTA safety check failed".into()))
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

    async fn idle_state() -> Arc<AppState> {
        let state = crate::state::tests::test_app_state().await;
        *state.state.lock().unwrap() = FlightState::Idle;
        assert_eq!(ota_refusal_with(&state, false), None);
        state
    }

    #[tokio::test]
    async fn the_boards_own_reports_refuse_too() {
        let state = idle_state().await;
        crate::fc_phase::observe(
            &state,
            FlightState::Armed as u8,
            crate::fc_phase::Source::FcFlightState,
            1,
        );
        assert!(ota_refusal(&state).unwrap().contains("FC reports"));
        let state = idle_state().await;
        crate::fc_phase::observe(
            &state,
            FlightState::Idle as u8,
            crate::fc_phase::Source::FcFlightState,
            1,
        );
        assert_eq!(ota_refusal(&state), None);

        let state = idle_state().await;
        crate::board_recovery::observe_board_state_for_test(
            &state,
            crate::types::Board::ValveBoard,
            FlightState::Launch as u8,
        );
        assert!(ota_refusal(&state).unwrap().contains("still report Launch"));

        let state = idle_state().await;
        state.board_abort.observe_abort(
            crate::types::Board::ValveBoard,
            std::time::Instant::now(),
            1234,
        );
        assert_ne!(state.board_abort.masks().0, 0);
        assert!(ota_refusal(&state).is_some());
    }

    #[tokio::test]
    async fn a_listed_valve_board_that_never_reported_is_unknown() {
        let state = idle_state().await;
        assert!(!state.operator_queue.fill_launch_ever_reported());
        assert_eq!(
            ota_refusal_with(&state, true).as_deref(),
            Some(
                "the fill/launch sequence state is unknown (the Valve Board has not reported it since the station started)"
            )
        );
        // Without a Valve Board in the address book there is nothing to wait for.
        assert_eq!(ota_refusal_with(&state, false), None);
    }

    #[tokio::test]
    async fn valve_board_fill_launch_reports_gate_ota() {
        let state = idle_state().await;
        state
            .operator_queue
            .current_fill_launch_report_for_test(true);
        assert_eq!(
            ota_refusal_with(&state, true).as_deref(),
            Some("a fill/launch sequence is active")
        );
        state
            .operator_queue
            .current_fill_launch_report_for_test(false);
        assert_eq!(ota_refusal_with(&state, true), None);

        // An expired report that said "inactive" does not block.
        state
            .operator_queue
            .expire_inactive_fill_launch_report_for_test();
        assert_eq!(state.operator_queue.fill_launch_activity(), None);
        assert_eq!(ota_refusal_with(&state, true), None);

        // An expired report that said "active" is unknown and refuses. The
        // inactive helper above already let the lease clock pass 1 ms, so the
        // active lease (ending at 0 ms) is expired too.
        state
            .operator_queue
            .expire_active_fill_launch_report_for_test();
        assert_eq!(state.operator_queue.fill_launch_activity(), None);
        assert_eq!(
            ota_refusal_with(&state, true).as_deref(),
            Some(
                "the fill/launch sequence state is unknown (the last Valve Board report said a sequence was active)"
            )
        );
    }
}
