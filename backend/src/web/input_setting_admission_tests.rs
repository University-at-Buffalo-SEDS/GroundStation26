//! Station input settings (load-cell inputs, chamber PT) need only the
//! calibration permission: the Actions lock of an unfinished board recovery
//! does not apply. The safety refusals (recording or capture running, zero
//! capture running, fill/launch active) and the permission check stay.
use super::recovery_direct_ingress_tests::fixture;
use super::*;
use std::sync::atomic::Ordering;

async fn change(state: &Arc<AppState>, headers: &HeaderMap, which: usize) -> (StatusCode, String) {
    let response = match which {
        0 => set_kg50_input(
            State(state.clone()),
            headers.clone(),
            Json(Kg50InputRequest {
                input: loadcell::Kg50Input::Amp2,
            }),
        )
        .await
        .into_response(),
        1 => set_kg1000_input(
            State(state.clone()),
            headers.clone(),
            Json(Kg1000InputRequest {
                input: loadcell::Kg1000Input::Amp1,
            }),
        )
        .await
        .into_response(),
        _ => set_chamber_pt(
            State(state.clone()),
            headers.clone(),
            Json(ChamberPtRequest { installed: false }),
        )
        .await
        .into_response(),
    };
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn changed(state: &AppState, which: usize) -> bool {
    let cfg = state.loadcell_calibration.lock().unwrap();
    match which {
        // Away from the P6/P5 defaults a new station starts on.
        0 => cfg.kg50_input == loadcell::Kg50Input::Amp2,
        1 => cfg.kg1000_input == loadcell::Kg1000Input::Amp1,
        _ => !cfg.chamber_pt_installed,
    }
}

fn restore_file(before: &Option<Vec<u8>>) {
    let path = loadcell::calibration_file_for_test();
    match before {
        Some(bytes) => std::fs::write(&path, bytes).unwrap(),
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[tokio::test]
async fn input_settings_are_accepted_while_board_recovery_keeps_actions_closed() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_are_accepted_while_board_recovery_keeps_actions_closed",
    ) {
        return;
    }
    for which in 0..3 {
        let (_root, state, headers, _router, _) = fixture().await;
        let before = std::fs::read(loadcell::calibration_file_for_test()).ok();
        state
            .operator_admission_barrier
            .store(77, Ordering::Release);
        let (status, body) = change(&state, &headers, which).await;
        assert_eq!(status, StatusCode::OK, "input {which}: {body}");
        assert!(changed(&state, which), "input {which} saved");
        // The Actions lock is untouched: operator commands stay closed.
        assert_eq!(state.operator_admission_barrier.load(Ordering::Acquire), 77);
        assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
        restore_file(&before);
    }
}

#[tokio::test]
async fn input_settings_are_refused_with_the_reason_while_a_recording_runs() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_are_refused_with_the_reason_while_a_recording_runs",
    ) {
        return;
    }
    for which in 0..2 {
        let (_root, state, headers, _router, _) = fixture().await;
        state.set_recording_status(crate::telemetry_db::RecordingStatusMsg::new(
            crate::telemetry_db::RecordingModeWire::Recording,
            None,
        ));
        assert!(
            state
                .recording_status_snapshot()
                .blocks_physical_input_change()
        );
        let (status, body) = change(&state, &headers, which).await;
        assert_eq!(status, StatusCode::CONFLICT, "input {which}");
        assert!(body.contains("Stop recording"), "input {which}: {body}");
        assert!(!changed(&state, which));
    }
}

#[tokio::test]
async fn input_settings_are_refused_while_a_fill_or_launch_sequence_is_active() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_are_refused_while_a_fill_or_launch_sequence_is_active",
    ) {
        return;
    }
    for which in 0..3 {
        let (_root, state, headers, _router, _) = fixture().await;
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "VB",
            crate::telemetry_task::get_current_timestamp_ms(),
            std::sync::Arc::from(&[6, 1][..]),
        )
        .unwrap();
        crate::telemetry_task::apply_umbilical_status_at_ingress(&state, &packet);
        assert!(state.operator_queue.fill_launch_active());
        let (status, body) = change(&state, &headers, which).await;
        assert_eq!(status, StatusCode::CONFLICT, "input {which}");
        assert!(
            body.contains("fill/launch sequence is active"),
            "input {which}: {body}"
        );
        assert!(!changed(&state, which));
    }
}

#[tokio::test]
async fn input_settings_fail_closed_when_the_last_active_sequence_report_went_stale() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_fail_closed_when_the_last_active_sequence_report_went_stale",
    ) {
        return;
    }
    for which in 0..3 {
        let (_root, state, headers, _router, _) = fixture().await;
        state
            .operator_queue
            .expire_active_fill_launch_report_for_test();
        assert_eq!(state.operator_queue.fill_launch_activity(), None);
        let (status, body) = change(&state, &headers, which).await;
        assert_eq!(status, StatusCode::CONFLICT, "input {which}");
        assert!(body.contains("state is unknown"), "input {which}: {body}");
        assert!(!changed(&state, which));
    }
}

#[tokio::test]
async fn input_settings_are_refused_outside_startup_idle_landed_and_recovery() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_are_refused_outside_startup_idle_landed_and_recovery",
    ) {
        return;
    }
    use crate::types::FlightState;
    for flight in [
        FlightState::NitrousFill,
        FlightState::Armed,
        FlightState::Aborted,
    ] {
        let (_root, state, headers, _router, _) = fixture().await;
        *state.state.lock().unwrap() = flight;
        let (status, body) = change(&state, &headers, 0).await;
        assert_eq!(status, StatusCode::CONFLICT, "{flight:?}");
        assert!(body.contains(&format!("{flight:?}")), "{flight:?}: {body}");
        assert!(!changed(&state, 0));
    }
}

#[tokio::test]
async fn input_settings_without_calibration_permission_are_refused() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "input_settings_without_calibration_permission_are_refused",
    ) {
        return;
    }
    for which in 0..3 {
        let (root, state, headers, _router, _) = fixture().await;
        let auth_path = root.0.join("auth.json");
        let mut auth: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&auth_path).unwrap()).unwrap();
        auth["users"][0]["calibration_access"] = serde_json::json!({"view":true,"edit":false});
        std::fs::write(auth_path, auth.to_string()).unwrap();
        let (status, body) = change(&state, &headers, which).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "input {which}: {body}");
        assert!(!changed(&state, which));
    }
}
