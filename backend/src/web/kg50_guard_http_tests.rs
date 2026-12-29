//! Review M1: the 50 kg cell, which the 8.9 kg fill mass limit reads, is not
//! zeroed, spanned, re-fitted, moved to another input or re-referenced while
//! the tank may hold nitrous. The pre-fill re-tare on an empty, vented tank
//! still goes through; the 1000 kg cell is not affected.
use super::recovery_direct_ingress_tests::fixture;
use super::*;

fn calibrated() -> loadcell::LoadcellCalibrationFile {
    let mut cfg = loadcell::LoadcellCalibrationFile::amp_inputs_for_test();
    let kg50 = cfg.extra_channels.entry("kg50".into()).or_default();
    kg50.linear.m = Some(100.0);
    kg50.linear.b = Some(0.0);
    cfg
}

async fn text(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

const ZERO: usize = 0;
const SPAN: usize = 1;
const INPUT: usize = 2;
const SAVE: usize = 3;
const REFERENCE: usize = 4;
const KG1000_ZERO: usize = 5;

async fn change(state: &Arc<AppState>, headers: &HeaderMap, kind: usize) -> (StatusCode, String) {
    let base = state.loadcell_calibration.lock().unwrap().clone();
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let response = match kind {
        ZERO | KG1000_ZERO => capture_loadcell_zero(
            State(state.clone()),
            headers.clone(),
            Json(CaptureLoadcellPointReq {
                sensor_id: if kind == ZERO { "kg50" } else { "KG1000" }.into(),
                raw: 0.09,
                capture_started_ms: Some(now),
                revision: Some(base.revision),
                mcp_vref_v: Some(base.mcp_vref_v),
            }),
        )
        .await
        .into_response(),
        SPAN => capture_loadcell_span(
            State(state.clone()),
            headers.clone(),
            Json(CaptureLoadcellSpanReq {
                sensor_id: "kg50".into(),
                raw: 0.2,
                known_kg: 10.0,
                capture_started_ms: Some(now),
                revision: Some(base.revision),
                mcp_vref_v: Some(base.mcp_vref_v),
            }),
        )
        .await
        .into_response(),
        INPUT => set_kg50_input(
            State(state.clone()),
            headers.clone(),
            Json(Kg50InputRequest {
                input: loadcell::Kg50Input::P6Differential,
            }),
        )
        .await
        .into_response(),
        SAVE => {
            let mut edited = base.clone();
            edited.extra_channels.get_mut("kg50").unwrap().linear.m = Some(120.0);
            set_loadcell_calibration(
                State(state.clone()),
                headers.clone(),
                Json(loadcell::CalibrationUpdate::based_on(&base, "kg50", edited)),
            )
            .await
            .into_response()
        }
        _ => set_mcp_reference(
            State(state.clone()),
            headers.clone(),
            Json(McpReferenceRequest {
                mcp_vref_v: if (base.mcp_vref_v - 2.2).abs() < 0.01 {
                    2.3
                } else {
                    2.2
                },
                note: None,
            }),
        )
        .await
        .into_response(),
    };
    text(response).await
}

#[tokio::test]
async fn the_50_kg_cell_is_not_recalibrated_while_the_tank_may_hold_nitrous() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "the_50_kg_cell_is_not_recalibrated_while_the_tank_may_hold_nitrous",
    ) {
        return;
    }
    let (_root, state, headers, _router, _) = fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    state.gse.lock().unwrap().observe_pressure(None);
    for kind in [ZERO, SPAN, INPUT, SAVE, REFERENCE] {
        *state.loadcell_calibration.lock().unwrap() = calibrated();
        let before = state.loadcell_calibration.lock().unwrap().clone();
        // No tank pressure known: the tank may hold nitrous.
        let (status, body) = change(&state, &headers, kind).await;
        assert_eq!(status, StatusCode::CONFLICT, "kind {kind}: {body}");
        assert_eq!(body, crate::gse::kg50_guard::REFUSAL, "kind {kind}");
        assert_eq!(
            state.loadcell_calibration.lock().unwrap().revision,
            before.revision,
            "kind {kind}: nothing saved"
        );
        // Locked at the fill mass limit: refused also at 0 psi.
        crate::gse::mass_lock::trip_for_test(&state, 9.0);
        state.gse.lock().unwrap().observe_pressure(Some(0.0));
        let (status, body) = change(&state, &headers, kind).await;
        assert_eq!(status, StatusCode::CONFLICT, "kind {kind} locked: {body}");
        // Released and the tank empty and vented (fresh 0 psi): it goes.
        state.gse.lock().unwrap().mass_lock = Default::default();
        state.gse.lock().unwrap().observe_pressure(Some(0.0));
        let (status, body) = change(&state, &headers, kind).await;
        assert_eq!(status, StatusCode::OK, "kind {kind} empty tank: {body}");
        assert!(state.loadcell_calibration.lock().unwrap().revision > before.revision);
        state.gse.lock().unwrap().observe_pressure(None);
    }
    // The 1000 kg cell is not the fill mass limit's cell.
    *state.loadcell_calibration.lock().unwrap() = calibrated();
    crate::gse::mass_lock::trip_for_test(&state, 9.0);
    let (status, body) = change(&state, &headers, KG1000_ZERO).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
