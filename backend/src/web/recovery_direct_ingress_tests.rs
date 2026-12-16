use super::*;
use futures::FutureExt;
use std::sync::atomic::Ordering;
pub(super) async fn fixture() -> (
    crate::recording_export::tests::TestDirectory,
    Arc<AppState>,
    HeaderMap,
    Arc<sedsnet::router::Router>,
    Arc<std::sync::Mutex<Vec<sedsnet::packet::Packet>>>,
) {
    let (root, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let auth_path = root.0.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth_path).unwrap()).unwrap();
    auth["users"][0]["calibration_access"] = serde_json::json!({"view":true,"edit":true});
    std::fs::write(auth_path, auth.to_string()).unwrap();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = observed.clone();
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            move |packet| {
                sink.lock().unwrap().push(packet.clone());
                Ok(())
            },
        )])
        .with_sender("GS"),
    ));
    state.topology_router.set(router.clone()).unwrap();
    (root, state, headers, router, observed)
}
fn cross_epoch(state: &AppState) {
    state
        .operator_admission_barrier
        .store(77, Ordering::Release);
    state.automatic_generation.fetch_add(1, Ordering::AcqRel);
    state.operator_admission_barrier.store(0, Ordering::Release);
}
async fn calibration_request(
    state: Arc<AppState>,
    headers: HeaderMap,
    kind: usize,
) -> axum::response::Response {
    let (revision, vref) = {
        let base = state.loadcell_calibration.lock().unwrap();
        (base.revision, base.mcp_vref_v)
    };
    match kind {
        0 => {
            let mut calibration = loadcell::LoadcellCalibrationFile::default();
            calibration.ch1.m = Some(2.0);
            let base = state.loadcell_calibration.lock().unwrap().clone();
            set_loadcell_calibration(
                State(state),
                headers,
                Json(loadcell::CalibrationUpdate::based_on(
                    &base,
                    "ch1",
                    calibration,
                )),
            )
            .await
            .into_response()
        }
        1 => set_kg50_input(
            State(state),
            headers,
            Json(Kg50InputRequest {
                input: loadcell::Kg50Input::P6Differential,
            }),
        )
        .await
        .into_response(),
        2 => capture_loadcell_zero(
            State(state),
            headers,
            Json(CaptureLoadcellPointReq {
                sensor_id: "KG1000".into(),
                raw: 0.123,
                capture_started_ms: None,
                revision: Some(revision),
                mcp_vref_v: Some(vref),
            }),
        )
        .await
        .into_response(),
        3 => capture_loadcell_span(
            State(state),
            headers,
            Json(CaptureLoadcellSpanReq {
                sensor_id: "KG1000".into(),
                raw: 1.234,
                known_kg: 1.0,
                capture_started_ms: None,
                revision: Some(revision),
                mcp_vref_v: Some(vref),
            }),
        )
        .await
        .into_response(),
        4 => capture_thermal_zero(
            State(state),
            headers,
            Json(ThermalZeroReq {
                sensor_id: "KG1000".into(),
            }),
        )
        .await
        .into_response(),
        _ => {
            let id = state.loadcell_processing.status().session_id;
            long_zero_apply(
                State(state),
                headers,
                Json(LongZeroApply {
                    session_id: id,
                    apply_thermal: false,
                    tau_ms: 100.0,
                }),
            )
            .await
            .into_response()
        }
    }
}
#[tokio::test]
async fn kg50_input_selection_persists_and_is_compared_with_the_board_report() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "kg50_input_selection_persists_and_is_compared_with_the_board_report",
    ) {
        return;
    }
    use crate::kg50_input_sync::SyncState;
    use loadcell::Kg50Input;
    let (_root, state, headers, router, _) = fixture().await;
    let ty = crate::telemetry_schema::data_type("DAQ_KG50_INPUT");
    router
        .enable_network_variable(ty, sedsnet::router::NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let status = |state: &Arc<AppState>| {
        let selected = state.loadcell_calibration.lock().unwrap().kg50_input;
        state.kg50_input_sync.status(selected)
    };
    assert_eq!(status(&state).state, SyncState::NoReadback);
    state.kg50_input_sync.observe(Kg50Input::Amp2);
    assert_eq!(status(&state).state, SyncState::Synced);
    let previous_stamp = {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        // A revision ahead of the wall clock must still move forwards.
        cfg.kg50_input_stamp_ms = u64::MAX / 2;
        cfg.kg50_input_stamp_ms
    };
    let response = set_kg50_input(
        State(state.clone()),
        headers,
        Json(Kg50InputRequest {
            input: Kg50Input::P6Differential,
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let saved = state.loadcell_calibration.lock().unwrap().clone();
    assert_eq!(saved.kg50_input, Kg50Input::P6Differential);
    assert_eq!(saved.kg50_input_stamp_ms, previous_stamp + 1);
    assert_eq!(
        loadcell::load_or_default().kg50_input,
        Kg50Input::P6Differential,
        "a restarted station reads the same selection"
    );
    let sent = router.get_cached_network_variable(ty).unwrap().unwrap();
    assert_eq!(sent.payload()[..], [1]);
    assert_eq!(sent.timestamp(), saved.kg50_input_stamp_ms);
    // The board has not switched yet, so the UI must not claim it has.
    let reply = status(&state);
    assert_eq!(reply.state, SyncState::Syncing);
    assert_eq!(reply.board_input, Some(Kg50Input::Amp2));
    state.kg50_input_sync.observe(Kg50Input::P6Differential);
    assert_eq!(status(&state).state, SyncState::Synced);
    let wire = serde_json::to_value(status(&state)).unwrap();
    assert_eq!(wire["selected"], "p6_differential");
    assert_eq!(wire["board_input"], "p6_differential");
    assert_eq!(wire["state"], "synced");
}
#[tokio::test]
async fn mcp_reference_setting_converts_and_resends_the_calibration() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "mcp_reference_setting_converts_and_resends_the_calibration",
    ) {
        return;
    }
    let (_root, state, headers, router, _) = fixture().await;
    for name in [
        "DAQ_MCP_REFERENCE",
        "DAQ_LOADCELL_CALIBRATION",
        "DAQ_KG50_CALIBRATION",
        "DAQ_THERMAL_CALIBRATION",
        "DAQ_FILTER_CALIBRATION",
        "DAQ_KG50_INPUT",
    ] {
        router
            .enable_network_variable(
                crate::telemetry_schema::data_type(name),
                sedsnet::router::NetworkVariablePermissions::READ_WRITE,
            )
            .unwrap();
    }
    let floats = |name: &str| -> Vec<f32> {
        let ty = crate::telemetry_schema::data_type(name);
        let packet = router.get_cached_network_variable(ty).unwrap().unwrap();
        packet
            .payload()
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    };
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        assert_eq!(cfg.mcp_vref_v, 2.4, "nominal by default");
        let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
        ch1.linear = loadcell::ChannelLinear {
            m: Some(1200.0),
            b: Some(0.0),
        };
        ch1.fit = None;
        ch1.zero_raw = None;
        ch1.fitted_mcp_vref_v = Some(2.4);
        loadcell::normalize_calibration(&mut cfg);
    }
    for bad in [1.8, 2.7, f32::NAN] {
        let response = set_mcp_reference(
            State(state.clone()),
            headers.clone(),
            Json(McpReferenceRequest {
                mcp_vref_v: bad,
                note: None,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let note = "measured approx.; re-measure after the December repair";
    let response = set_mcp_reference(
        State(state.clone()),
        headers.clone(),
        Json(McpReferenceRequest {
            mcp_vref_v: 2.2,
            note: Some(note.into()),
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let saved = state.loadcell_calibration.lock().unwrap().clone();
    assert_eq!(saved.mcp_vref_v, 2.2);
    assert_eq!(
        loadcell::load_or_default().mcp_vref_v,
        2.2,
        "a restarted station reads the same setting"
    );
    let r = 2.2_f64 / 2.4;
    assert!((saved.ch1.m.unwrap() as f64 - 1200.0 / r).abs() < 1e-2);
    assert_eq!(floats("DAQ_MCP_REFERENCE"), vec![2.2]);
    assert_eq!(
        floats("DAQ_LOADCELL_CALIBRATION")[0],
        saved.ch1.m.unwrap(),
        "converted slope sent"
    );
    let body = axum::body::to_bytes(
        get_mcp_reference(State(state.clone()))
            .await
            .into_response()
            .into_body(),
        4096,
    )
    .await
    .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["mcp_vref_note"], note);
    // Omitting the note keeps it; the calibration file JSON carries both.
    let response = set_mcp_reference(
        State(state.clone()),
        headers.clone(),
        Json(serde_json::from_value(serde_json::json!({"mcp_vref_v": 2.2})).unwrap()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let file = serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap();
    assert_eq!(file["mcp_vref_note"], note);
    assert_eq!(file["mcp_vref_v"].as_f64().unwrap() as f32, 2.2);
    assert_eq!(reply["nominal_v"].as_f64().unwrap() as f32, 2.4);
    assert_eq!(reply["mcp_vref_v"].as_f64().unwrap() as f32, 2.2);
}
#[tokio::test]
async fn calibration_writes_are_revisioned_and_keep_the_reference_they_were_taken_at() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "calibration_writes_are_revisioned_and_keep_the_reference_they_were_taken_at",
    ) {
        return;
    }
    let (_root, state, headers, _router, _) = fixture().await;
    let current = || state.loadcell_calibration.lock().unwrap().clone();
    async fn text(response: Response) -> (StatusCode, String) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }
    let edit = |base: &loadcell::LoadcellCalibrationFile, m: f32| {
        let mut cfg = base.clone();
        let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
        ch1.linear = loadcell::ChannelLinear {
            m: Some(m),
            b: Some(0.0),
        };
        ch1.fit = None;
        ch1.points.clear();
        ch1.zero_raw = None;
        cfg
    };
    let save = |update: loadcell::CalibrationUpdate| {
        set_loadcell_calibration(State(state.clone()), headers.clone(), Json(update))
    };

    // A fresh save is a new revision, in memory, in the reply and on disk.
    let loaded = current();
    let r0 = loaded.revision;
    let response = save(loadcell::CalibrationUpdate::based_on(
        &loaded,
        "ch1",
        edit(&loaded, 900.0),
    ))
    .await;
    let (status, body) = text(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reply: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["revision"], r0 + 1);
    assert_eq!(current().revision, r0 + 1);
    assert_eq!(loadcell::load_or_default().revision, r0 + 1);

    // The same edit again is stale: refused with a reload message, nothing changes.
    let before = serde_json::to_value(current()).unwrap();
    let (status, body) = text(
        save(loadcell::CalibrationUpdate::based_on(
            &loaded,
            "ch1",
            edit(&loaded, 950.0),
        ))
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.contains("changed on the station since it was loaded") && body.contains("reload"),
        "{body}"
    );
    assert_eq!(serde_json::to_value(current()).unwrap(), before);

    // No revision (a client from before revisions): 428, nothing changes.
    let mut missing =
        loadcell::CalibrationUpdate::based_on(&current(), "ch1", edit(&loaded, 950.0));
    missing.revision = None;
    assert_eq!(
        save(missing).await.status(),
        StatusCode::PRECONDITION_REQUIRED
    );
    // No reference for a load cell: 422.
    let mut unknown =
        loadcell::CalibrationUpdate::based_on(&current(), "ch1", edit(&loaded, 950.0));
    unknown.fitted_mcp_vref_v = None;
    assert_eq!(
        save(unknown).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(serde_json::to_value(current()).unwrap(), before);

    // Changing the reference is a write; the editor's earlier load is stale.
    let before_reference = current();
    let response = set_mcp_reference(
        State(state.clone()),
        headers.clone(),
        Json(McpReferenceRequest {
            mcp_vref_v: 2.2,
            note: None,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let converted = current();
    assert_eq!(converted.revision, before_reference.revision + 1);
    assert!(converted.mcp_vref_changed_ms > 0);
    assert_eq!(converted.extra_channels["ch1"].fitted_mcp_vref_v, Some(2.2));
    let (status, _) = text(
        save(loadcell::CalibrationUpdate::based_on(
            &before_reference,
            "ch1",
            edit(&before_reference, 950.0),
        ))
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Even naming the new revision, a fit made at 2.4 V is refused, not
    // stamped with the current 2.2 V setting.
    let mut old_fit =
        loadcell::CalibrationUpdate::based_on(&converted, "ch1", edit(&before_reference, 950.0));
    old_fit.fitted_mcp_vref_v = Some(2.4);
    let (status, body) = text(save(old_fit).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("2.4 V") && body.contains("2.2 V"), "{body}");
    assert_eq!(current().revision, converted.revision);
    let (status, body) = text(
        save(loadcell::CalibrationUpdate::based_on(
            &converted,
            "ch1",
            edit(&converted, 950.0),
        ))
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let saved = current();
    assert_eq!(saved.revision, converted.revision + 1);
    assert_eq!(saved.extra_channels["ch1"].linear.m, Some(950.0));
    assert_eq!(saved.extra_channels["ch1"].fitted_mcp_vref_v, Some(2.2));

    // API captures follow the same rules and are writes.
    let zero = |revision: Option<u64>, vref: Option<f32>, started: Option<i64>| {
        capture_loadcell_zero(
            State(state.clone()),
            headers.clone(),
            Json(CaptureLoadcellPointReq {
                sensor_id: "ch1".into(),
                raw: 0.2,
                capture_started_ms: started,
                revision,
                mcp_vref_v: vref,
            }),
        )
    };
    let base = current();
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    assert_eq!(
        zero(None, Some(2.2), Some(now))
            .await
            .into_response()
            .status(),
        StatusCode::PRECONDITION_REQUIRED
    );
    assert_eq!(
        zero(Some(base.revision - 1), Some(2.2), Some(now))
            .await
            .into_response()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        zero(Some(base.revision), Some(2.4), Some(now))
            .await
            .into_response()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        zero(Some(base.revision), None, Some(now))
            .await
            .into_response()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Samples from before the reference changed (the default look-back
    // window covers the change made above) are in the old reference.
    let (status, body) = text(
        zero(Some(base.revision), Some(2.2), None)
            .await
            .into_response(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body.contains("changed to 2.2 V while these samples were taken"),
        "{body}"
    );
    let started = i64::try_from(base.mcp_vref_changed_ms).unwrap();
    assert_eq!(
        zero(Some(base.revision), Some(2.2), Some(started - 1))
            .await
            .into_response()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        current().revision,
        base.revision,
        "no refused capture is a write"
    );
    let (status, body) = text(
        zero(Some(base.revision), Some(2.2), Some(now.max(started)))
            .await
            .into_response(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let zeroed = current();
    assert_eq!(zeroed.revision, base.revision + 1);
    assert_eq!(zeroed.extra_channels["ch1"].zero_raw, Some(0.2));
    assert_eq!(zeroed.extra_channels["ch1"].fitted_mcp_vref_v, Some(2.2));
    let response = capture_loadcell_span(
        State(state.clone()),
        headers.clone(),
        Json(CaptureLoadcellSpanReq {
            sensor_id: "ch1".into(),
            raw: 0.4,
            known_kg: 10.0,
            capture_started_ms: Some(now.max(started)),
            revision: Some(zeroed.revision),
            mcp_vref_v: Some(2.2),
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(current().revision, zeroed.revision + 1);

    // Refit writes nothing.
    let before_refit = current().revision;
    let response = refit_loadcell_channel(
        State(state.clone()),
        headers.clone(),
        Json(RefitLoadcellReq {}),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(current().revision, before_refit);

    // Station settings saved in the same file are writes too.
    let response = set_kg50_input(
        State(state.clone()),
        headers.clone(),
        Json(Kg50InputRequest {
            input: loadcell::Kg50Input::P6Differential,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(current().revision, before_refit + 1);
    let response = set_kg50_input(
        State(state.clone()),
        headers.clone(),
        Json(Kg50InputRequest {
            input: loadcell::Kg50Input::P6Differential,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        current().revision,
        before_refit + 1,
        "re-selecting the same input writes nothing"
    );
    let response = set_chamber_pt(
        State(state.clone()),
        headers.clone(),
        Json(ChamberPtRequest { installed: false }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(current().revision, before_refit + 2);
    assert_eq!(loadcell::load_or_default().revision, before_refit + 2);
}
#[tokio::test]
async fn chamber_pt_setting_persists_and_defaults_to_installed() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "chamber_pt_setting_persists_and_defaults_to_installed",
    ) {
        return;
    }
    let (_root, state, headers, _router, _) = fixture().await;
    assert!(
        state
            .loadcell_calibration
            .lock()
            .unwrap()
            .chamber_pt_installed
    );
    let older: loadcell::LoadcellCalibrationFile =
        serde_json::from_str(r#"{"version":2}"#).unwrap();
    assert!(
        older.chamber_pt_installed,
        "a file without the field means installed"
    );
    let response = set_chamber_pt(
        State(state.clone()),
        headers.clone(),
        Json(ChamberPtRequest { installed: false }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !state
            .loadcell_calibration
            .lock()
            .unwrap()
            .chamber_pt_installed
    );
    assert!(
        !loadcell::load_or_default().chamber_pt_installed,
        "a restarted station reads the same setting"
    );
    let body = axum::body::to_bytes(
        get_chamber_pt(State(state.clone()))
            .await
            .into_response()
            .into_body(),
        1024,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({"installed": false})
    );
    let response = set_chamber_pt(
        State(state.clone()),
        headers,
        Json(ChamberPtRequest { installed: true }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(loadcell::load_or_default().chamber_pt_installed);
}
#[tokio::test]
async fn closed_admission_refuses_calibration_with_its_reason_and_next_step() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "closed_admission_refuses_calibration_with_its_reason_and_next_step",
    ) {
        return;
    }
    // Kind 1 (the 50 kg input) is a station input setting that closed admission
    // does not refuse (input_setting_admission_tests); a calibration save is refused.
    for kind in [0] {
        let (_root, state, headers, _router, _) = fixture().await;
        state
            .operator_admission_barrier
            .store(77, Ordering::Release);
        let response = calibration_request(state.clone(), headers.clone(), kind).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("unfinished board recovery") && text.contains("Reset all boards"),
            "kind {kind}: {text}"
        );
        state.operator_admission_barrier.store(0, Ordering::Release);
        // A request that crossed a reset says to retry, naming the action.
        let generation = crate::gse::automatic_generation(&state);
        state
            .automatic_generation
            .store(generation + 1, Ordering::Release);
        let stale = admission_refused(&state, "Saving the calibration");
        let body = axum::body::to_bytes(stale.into_body(), 1 << 16)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("Retry Saving the calibration"));
    }
}
#[tokio::test]
async fn real_calibration_ingress_keeps_preauth_origin_before_file_ram_and_sdk_effects() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_calibration_ingress_keeps_preauth_origin_before_file_ram_and_sdk_effects",
    ) {
        return;
    }
    let mut observations = Vec::new();
    // Kind 1 (the 50 kg input) needs no operator admission, so a reset does not
    // fence it (input_setting_admission_tests).
    for kind in [0, 2, 3, 4, 5] {
        let (_root, state, headers, router, _) = fixture().await;
        if kind >= 4 {
            let mut cfg = state.loadcell_calibration.lock().unwrap();
            cfg.ch1.m = Some(1.0);
            cfg.ch1.b = Some(0.0);
        }
        if kind == 4 {
            let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
            let start = (now / 10000 - 12) * 10000;
            for at in (start..=now).step_by(1000) {
                for (data_type, value) in [("DAQ_ADC_TEMPERATURE", 20.0), ("KG1000", 0.123)] {
                    state.cache_recent_telemetry(TelemetryRow {
                        timestamp_ms: at,
                        data_type: data_type.into(),
                        sender_id: "DAQ".into(),
                        values: vec![Some(value)],
                        over_range: 0,
                        over_range_low: 0,
                    });
                }
            }
            assert!(
                crate::thermal_settling::from_rows(
                    &state.recent_telemetry_snapshot(),
                    &state.loadcell_calibration.lock().unwrap(),
                    "KG1000",
                    now
                )
                .ready
            );
        }
        if kind == 5 {
            let cfg = state.loadcell_calibration.lock().unwrap().clone();
            let capture = state
                .loadcell_processing
                .start_calibrated("KG1000", 60, true, cfg)
                .unwrap();
            for i in 0..1200 {
                state.loadcell_processing.observe(
                    "DAQ",
                    "KG1000",
                    1000 + i * 100,
                    0.123,
                    Some(20.0),
                );
            }
            tokio::time::timeout(std::time::Duration::from_secs(4), async {
                while state.loadcell_processing.status().report.samples < 1200 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            state.loadcell_processing.stop(&capture.session_id).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while state.loadcell_processing.status().running {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            assert!(state.loadcell_processing.status().report.noise_ready);
        }
        let cfg_before =
            serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap();
        let path = loadcell::calibration_file_for_test();
        let file_before = std::fs::read(&path).ok();
        let held = state.auth_db.acquire().await.unwrap();
        assert_eq!((state.auth_db.size(), state.auth_db.num_idle()), (1, 0));
        let request = calibration_request(state.clone(), headers.clone(), kind);
        tokio::pin!(request);
        assert!(
            request.as_mut().now_or_never().is_none(),
            "actual first auth query must wait on held SQLite connection"
        );
        cross_epoch(&state);
        drop(held);
        let stale = request.await.status();
        let cfg_after_stale =
            serde_json::to_value(&*state.loadcell_calibration.lock().unwrap()).unwrap();
        let file_after_stale = std::fs::read(&path).ok();
        let cache_after_stale = router
            .get_cached_network_variable(crate::telemetry_schema::data_type(
                "DAQ_LOADCELL_CALIBRATION",
            ))
            .unwrap()
            .is_some();
        let fresh = calibration_request(state.clone(), headers.clone(), kind)
            .await
            .status();
        let cache_after_fresh = router
            .get_cached_network_variable(crate::telemetry_schema::data_type(
                "DAQ_LOADCELL_CALIBRATION",
            ))
            .unwrap()
            .is_some();
        if let Some(bytes) = &file_before {
            std::fs::write(&path, bytes).unwrap();
        } else {
            let _ = std::fs::remove_file(&path);
        }
        observations.push((
            kind,
            fresh,
            stale,
            cache_after_stale,
            cfg_after_stale == cfg_before,
            file_after_stale == file_before,
            cache_after_fresh,
        ));
    }
    eprintln!("actual calibration HTTP observations: {observations:?}");
    for (kind, fresh, stale, old_cache, same_ram, same_file, fresh_cache) in observations {
        assert_eq!(
            fresh,
            StatusCode::OK,
            "current authorized calibration kind={kind}"
        );
        assert!(
            !old_cache,
            "old auth-delayed calibration must not reach actual SDK kind={kind}"
        );
        assert!(
            same_ram && same_file,
            "stale request must not change disk/RAM kind={kind}"
        );
        assert_eq!(stale, StatusCode::CONFLICT);
        assert!(fresh_cache);
    }
}
#[tokio::test]
async fn real_flight_setup_preserves_existing_schema_refusal_and_origin_fence() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_flight_setup_preserves_existing_schema_refusal_and_origin_fence",
    ) {
        return;
    }
    let (_root, state, headers, router, observed) = fixture().await;
    let mut warnings = state.warnings_tx.subscribe();
    let held = state.auth_db.acquire().await.unwrap();
    let request = apply_flight_setup(State(state.clone()), headers.clone());
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    cross_epoch(&state);
    drop(held);
    let stale = request.await.into_response().status();
    router.process_all_queues().unwrap();
    let after_stale = observed.lock().unwrap().len();
    let fresh = apply_flight_setup(State(state.clone()), headers)
        .await
        .into_response()
        .status();
    router.process_all_queues().unwrap();
    let mut diagnostics = Vec::new();
    while let Ok(message) = warnings.try_recv() {
        diagnostics.push(message.message);
    }
    eprintln!("actual flight-setup SDK refusal: {diagnostics:?}");
    assert_eq!(
        fresh,
        StatusCode::BAD_GATEWAY,
        "existing static one-byte schema refusal must remain honest"
    );
    assert_eq!(
        after_stale, 0,
        "old handler actually reached the flight SDK owner"
    );
    assert_eq!(stale, StatusCode::CONFLICT);
    assert!(observed.lock().unwrap().is_empty());
}
#[tokio::test]
async fn real_sd_retry_ingress_cannot_consume_admission_before_fresh_request() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_sd_retry_ingress_cannot_consume_admission_before_fresh_request",
    ) {
        return;
    }
    let (_root, state, headers, router, _) = fixture().await;
    let now = crate::telemetry_task::get_current_timestamp_ms();
    state.network_health.lock().unwrap().observe_sd_status(
        "DAQ",
        &[1, u32::MAX, u32::MAX, 1, 0, 0, 0, 0],
        std::time::Instant::now(),
        now,
    );
    let held = state.auth_db.acquire().await.unwrap();
    let request = crate::daq_sd::retry(State(state.clone()), headers.clone());
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    cross_epoch(&state);
    drop(held);
    let stale = request.await.status();
    let queued_after_stale = router.export_runtime_stats().queues.tx_len;
    let fresh = crate::daq_sd::retry(State(state.clone()), headers)
        .await
        .status();
    assert_eq!(
        queued_after_stale, 0,
        "old auth-delayed retry actually enqueued SDK work"
    );
    assert_eq!(
        fresh,
        StatusCode::ACCEPTED,
        "fresh request must succeed without clearing the existing retry gate"
    );
    assert_eq!(stale, StatusCode::CONFLICT);
}
#[tokio::test]
async fn direct_ingress_keeps_current_auth_permissions_ahead_of_closed_admission() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "direct_ingress_keeps_current_auth_permissions_ahead_of_closed_admission",
    ) {
        return;
    }
    let (root, state, headers, router, _) = fixture().await;
    state
        .operator_admission_barrier
        .store(77, Ordering::Release);
    let unauth = apply_flight_setup(State(state.clone()), HeaderMap::new())
        .await
        .into_response()
        .status();
    assert!(matches!(
        unauth,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    let path = root.0.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    auth["users"][0]["permissions"]["send_commands"] = serde_json::json!(false);
    auth["users"][0]["calibration_access"]["edit"] = serde_json::json!(false);
    std::fs::write(path, auth.to_string()).unwrap();
    assert_eq!(
        apply_flight_setup(State(state.clone()), headers.clone())
            .await
            .into_response()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        crate::daq_sd::retry(State(state.clone()), headers.clone())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        calibration_request(state.clone(), headers, 0)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(router.export_runtime_stats().queues.tx_len, 0);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
}
