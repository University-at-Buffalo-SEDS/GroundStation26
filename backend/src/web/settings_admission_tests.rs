//! Station settings (automatic zero, fill cutoff source, DAQ
//! ADC reference, calibration save) need only the permission to change them:
//! the Actions lock of an unfinished board recovery does not refuse them.
//! Fill targets stay behind it, and every safety refusal stays.
use super::recovery_direct_ingress_tests::fixture;
use super::*;
use std::sync::atomic::Ordering;

const AUTO_ZERO: usize = 1;
const FILL_SOURCE: usize = 2;
const MCP_VREF: usize = 3;
const CALIBRATION: usize = 4;
const ALL: [usize; 4] = [AUTO_ZERO, FILL_SOURCE, MCP_VREF, CALIBRATION];

fn file(which: usize) -> std::path::PathBuf {
    match which {
        AUTO_ZERO => std::env::var_os("GS_AUTO_ZERO_CONFIG").unwrap().into(),
        FILL_SOURCE => fill_targets::config_path(),
        _ => loadcell::calibration_file_for_test(),
    }
}

fn snapshot(state: &AppState, which: usize) -> serde_json::Value {
    match which {
        AUTO_ZERO => serde_json::to_value(state.auto_zero.lock().unwrap().settings()).unwrap(),
        FILL_SOURCE => serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap(),
        _ => serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap(),
    }
}

async fn change(state: &Arc<AppState>, headers: &HeaderMap, which: usize) -> (StatusCode, String) {
    let response = match which {
        AUTO_ZERO => {
            let value = crate::auto_zero::Settings {
                enabled: !state.auto_zero.lock().unwrap().settings().enabled,
                before_launch: false,
            };
            set_auto_zero(State(state.clone()), headers.clone(), Json(value.into()))
                .await
                .into_response()
        }
        FILL_SOURCE => {
            // An empty tank: the 1000 kg cell may then be chosen.
            state.gse.lock().unwrap().observe_pressure(Some(0.0));
            let mut value = state.fill_targets.lock().unwrap().clone();
            value.fill_source = match value.fill_source {
                fill_targets::FillSource::Kg50 => fill_targets::FillSource::Kg1000Absolute,
                fill_targets::FillSource::Kg1000Absolute => fill_targets::FillSource::Kg50,
            };
            set_fill_targets(
                State(state.clone()),
                headers.clone(),
                Json(serde_json::to_value(value).unwrap()),
            )
            .await
            .into_response()
        }
        MCP_VREF => {
            let vref = state.loadcell_calibration.lock().unwrap().mcp_vref_v;
            let next = if (vref - 2.2).abs() < 0.01 { 2.3 } else { 2.2 };
            set_mcp_reference(
                State(state.clone()),
                headers.clone(),
                Json(McpReferenceRequest {
                    mcp_vref_v: next,
                    note: None,
                }),
            )
            .await
            .into_response()
        }
        _ => {
            let mut calibration = loadcell::LoadcellCalibrationFile::default();
            calibration.ch1.m = Some(2.0);
            let base = state.loadcell_calibration.lock().unwrap().clone();
            set_loadcell_calibration(
                State(state.clone()),
                headers.clone(),
                Json(loadcell::CalibrationUpdate::based_on(
                    &base,
                    "ch1",
                    calibration,
                )),
            )
            .await
            .into_response()
        }
    };
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Runs `check` with the setting's file put back afterwards.
async fn with_restored<F: std::future::Future<Output = ()>>(which: usize, check: F) {
    let path = file(which);
    let before = std::fs::read(&path).ok();
    check.await;
    match before {
        Some(bytes) => std::fs::write(&path, bytes).unwrap(),
        None => {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn set_auth(
    root: &crate::recording_export::tests::TestDirectory,
    edit: impl Fn(&mut serde_json::Value),
) {
    let path = root.0.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut auth["users"][0]);
    std::fs::write(path, auth.to_string()).unwrap();
}

#[tokio::test]
async fn settings_are_accepted_while_board_recovery_keeps_actions_closed() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "settings_are_accepted_while_board_recovery_keeps_actions_closed",
    ) {
        return;
    }
    for which in ALL {
        let (_root, state, headers, _router, _) = fixture().await;
        with_restored(which, async {
            state
                .operator_admission_barrier
                .store(77, Ordering::Release);
            let before = snapshot(&state, which);
            let (status, body) = change(&state, &headers, which).await;
            assert_eq!(status, StatusCode::OK, "setting {which}: {body}");
            assert_ne!(snapshot(&state, which), before, "setting {which} saved");
            // The Actions lock is untouched: operator commands stay closed.
            assert_eq!(state.operator_admission_barrier.load(Ordering::Acquire), 77);
            assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
        })
        .await;
    }
}

#[tokio::test]
async fn fill_targets_stay_behind_the_actions_lock() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "fill_targets_stay_behind_the_actions_lock",
    ) {
        return;
    }
    let (_root, state, headers, _router, _) = fixture().await;
    with_restored(FILL_SOURCE, async {
        state
            .operator_admission_barrier
            .store(77, Ordering::Release);
        let before = snapshot(&state, FILL_SOURCE);
        for source_too in [false, true] {
            let mut value = state.fill_targets.lock().unwrap().clone();
            value.nitrous.target_mass_kg += 1.0;
            if source_too {
                value.fill_source = fill_targets::FillSource::Kg1000Absolute;
            }
            let response = set_fill_targets(
                State(state.clone()),
                headers.clone(),
                Json(serde_json::to_value(value).unwrap()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&body).contains("unfinished board recovery"),
                "{body:?}"
            );
        }
        assert_eq!(snapshot(&state, FILL_SOURCE), before);
    })
    .await;
}

#[tokio::test]
async fn settings_without_permission_are_refused() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "settings_without_permission_are_refused",
    ) {
        return;
    }
    for which in ALL {
        let (root, state, headers, _router, _) = fixture().await;
        // The fill source needs command permission; automatic
        // zero, the reference and calibration need calibration edit.
        set_auth(&root, |user| {
            if which == FILL_SOURCE {
                user["permissions"]["send_commands"] = serde_json::json!(false);
            } else {
                user["calibration_access"] = serde_json::json!({"view":true,"edit":false});
            }
        });
        with_restored(which, async {
            let before = snapshot(&state, which);
            let (status, body) = change(&state, &headers, which).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "setting {which}: {body}");
            assert_eq!(snapshot(&state, which), before);
        })
        .await;
    }
}

#[tokio::test]
async fn safety_refusals_still_refuse_settings() {
    if crate::operator_queue::isolated_case(module_path!(), "safety_refusals_still_refuse_settings")
    {
        return;
    }
    // A fill in progress: automatic zero and the fill source are refused.
    for which in [AUTO_ZERO, FILL_SOURCE] {
        let (_root, state, headers, _router, _) = fixture().await;
        with_restored(which, async {
            state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
            let before = snapshot(&state, which);
            let (status, body) = change(&state, &headers, which).await;
            assert_eq!(status, StatusCode::CONFLICT, "setting {which}: {body}");
            assert!(
                body.contains("during fill") || body.contains("Cancel the fill"),
                "setting {which}: {body}"
            );
            assert_eq!(snapshot(&state, which), before);
        })
        .await;
    }
    // A fill/launch sequence the Valve Board reports active: automatic zero,
    // the reference and calibration are refused like the input selections.
    for which in [AUTO_ZERO, MCP_VREF, CALIBRATION] {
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
        with_restored(which, async {
            let before = snapshot(&state, which);
            let (status, body) = change(&state, &headers, which).await;
            assert_eq!(status, StatusCode::CONFLICT, "setting {which}: {body}");
            assert!(
                body.contains("fill/launch sequence is active"),
                "setting {which}: {body}"
            );
            assert_eq!(snapshot(&state, which), before);
        })
        .await;
    }
    // Outside Startup/Idle/Landed/Recovery automatic zero is refused like the
    // input selections.
    let (_root, state, headers, _router, _) = fixture().await;
    with_restored(AUTO_ZERO, async {
        state.set_local_flight_state(crate::types::FlightState::Armed);
        let before = snapshot(&state, AUTO_ZERO);
        let (status, body) = change(&state, &headers, AUTO_ZERO).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.contains("the station is in Armed"), "{body}");
        assert_eq!(snapshot(&state, AUTO_ZERO), before);
    })
    .await;
    // A recording blocks a reference change, as before.
    let (_root, state, headers, _router, _) = fixture().await;
    state.set_recording_status(crate::telemetry_db::RecordingStatusMsg::new(
        crate::telemetry_db::RecordingModeWire::Recording,
        None,
    ));
    with_restored(MCP_VREF, async {
        let (status, body) = change(&state, &headers, MCP_VREF).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body.contains("Stop recording"), "{body}");
    })
    .await;
}
