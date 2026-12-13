//! Compares the GroundStation's durable 1000 kg input selection with the
//! input the DAQ is actually reporting, the same way as the 50 kg input
//! (`kg50_input_sync`, whose `Tracker` this reuses).
//!
//! The DAQ's report stream is the readback: it publishes
//! `DAQ_LOADCELL_CHAMBER` only while scanning AMP1 and tagged
//! `DAQ_KG1000_SELECTED` only while scanning P5. On a mismatch the
//! GroundStation wins and re-sends `DAQ_KG1000_INPUT`.
use crate::kg50_input_sync::Tracker;
use crate::loadcell::Kg1000Input;
use crate::state::AppState;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Kg1000Tracker = Tracker<Kg1000Input>;

/// Re-sends the selection while the board reports another input (see
/// `kg50_input_sync::service`).
pub async fn service(state: Arc<AppState>, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = shutdown.recv() => return,
        }
        let Some(router) = state
            .topology_router
            .get()
            .filter(|_| !crate::rrls::is_rrls())
        else {
            continue;
        };
        // The input changes only in Startup or Idle, never mid-sequence.
        if !matches!(
            state.local_flight_state_snapshot(),
            crate::types::FlightState::Startup | crate::types::FlightState::Idle
        ) {
            continue;
        }
        let selected = state.loadcell_calibration.lock().unwrap().kg1000_input;
        let now = Instant::now();
        let Some(plan) = state.kg1000_input_sync.resend_plan(selected, now) else {
            continue;
        };
        let Some(generation) = crate::gse::capture_operator_origin(&state) else {
            continue;
        };
        let Some(_claim) = crate::gse::claim_operator_dispatch(&state, generation) else {
            continue;
        };
        let Some(calibration) = restamp_if_due(&state, selected, now) else {
            continue;
        };
        state.kg1000_input_sync.note_resent();
        if let Some(warning) = plan.warning {
            log::warn!("{warning}");
            state.add_notification_with_persistence(warning, true);
        }
        match crate::network_variables::set_daq_kg1000_input(router, &calibration) {
            Ok(()) => log::info!(
                "DAQ reports a different 1000 kg input; re-sent selection {:?} (revision {})",
                calibration.kg1000_input,
                calibration.kg1000_input_stamp_ms
            ),
            Err(error) => log::warn!("re-sending DAQ 1000 kg input failed: {error}"),
        }
    }
}

/// The selection to re-send, re-stamped first when due (see
/// `kg50_input_sync::restamp_if_due`). None when the operator changed the
/// selection since the plan was made.
fn restamp_if_due(
    state: &AppState,
    selected: Kg1000Input,
    now: Instant,
) -> Option<crate::loadcell::LoadcellCalibrationFile> {
    let mut current = state.loadcell_calibration.lock().unwrap();
    if current.kg1000_input != selected {
        return None;
    }
    let wall = crate::telemetry_task::get_current_timestamp_ms();
    if !state
        .kg1000_input_sync
        .restamp_due(selected, current.kg1000_input_stamp_ms, wall, now)
    {
        return Some(current.clone());
    }
    let mut next = current.clone();
    next.kg1000_input_stamp_ms = wall.max(next.kg1000_input_stamp_ms.saturating_add(1));
    match crate::loadcell::save(&mut next) {
        Ok(()) => {
            *current = next;
            log::warn!(
                "DAQ kept reporting another 1000 kg input; re-stamped this station's selection {:?}",
                selected
            );
        }
        Err(error) => log::warn!("re-stamping the 1000 kg input selection failed: {error}"),
    }
    Some(current.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kg50_input_sync::SyncState;

    #[test]
    fn the_1000_kg_tracker_reports_a_board_on_the_other_input() {
        let tracker = Kg1000Tracker::default();
        assert_eq!(
            tracker.status(Kg1000Input::P5Differential).state,
            SyncState::NoReadback
        );
        tracker.observe(Kg1000Input::Amp1);
        let status = tracker.status(Kg1000Input::P5Differential);
        assert_eq!(status.state, SyncState::Syncing);
        assert_eq!(status.board_input, Some(Kg1000Input::Amp1));
        tracker.observe(Kg1000Input::P5Differential);
        assert_eq!(
            tracker.status(Kg1000Input::P5Differential).state,
            SyncState::Synced
        );
        assert_eq!(
            serde_json::to_value(tracker.status(Kg1000Input::P5Differential)).unwrap()["selected"],
            "p5_differential"
        );
    }
}
