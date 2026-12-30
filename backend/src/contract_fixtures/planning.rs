//! Recovery search, bundle manifest, flight plan, terrain/phase, studio and camera fixtures.

use super::*;

/// Recovery search: start with a target area, a searcher's opt-in and track
/// upload, the status with its `search_coverage` overlay, the refusals a
/// client must handle, the merged searched-area layer of two users, a
/// user clearing their own area and an administrator clearing all of it. Clock readings and the
/// random session / opt-in ids are pinned.
pub(super) async fn recovery_search(app: &axum::Router, out: &mut Fixtures) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let frame = crate::recovery_search::coverage::Frame::new(31.758, -102.046);
    let geo = |x: f64, y: f64| {
        let (lat, lon) = frame.to_geo(x, y);
        [(lat * 1e7).round() / 1e7, (lon * 1e7).round() / 1e7]
    };
    let target = json!({"polygon": [geo(0.0, 0.0), geo(200.0, 0.0), geo(200.0, 100.0), geo(0.0, 100.0)], "source": "los_prediction", "label": "95% landing area"});
    let (status, refused) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/start",
        Some("viewer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut fixtures: Vec<(&str, Value)> = vec![("recovery-search/refused-start-viewer", refused)];
    let (status, started) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/start",
        Some("operator"),
        Some(json!({"swath_width_m": 30, "target": target})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    fixtures.push(("recovery-search/started", started));
    let opt = json!({"device_id": "fixture-phone", "device_name": "viewer's iPhone", "platform": "ios", "sharing": true});
    let (status, opted) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/opt_in",
        Some("viewer"),
        Some(opt),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opted}");
    let opt_in_id = opted["opt_in_id"].as_str().unwrap().to_owned();
    fixtures.push(("recovery-search/opt-in", opted));
    let points: Vec<Value> = (0..=24)
        .map(|i| {
            let p = geo(100.0, -10.0 + 5.0 * i as f64);
            json!({"seq": i + 1, "t_ms": now + i * 1000, "lat": p[0], "lon": p[1], "acc_m": 4.0})
        })
        .collect();
    let batch = json!({"v": 1, "session_id": session_id, "opt_in_id": opt_in_id, "device_id": "fixture-phone", "points": points});
    let (status, accepted) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/track",
        Some("viewer"),
        Some(batch.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    fixtures.push(("recovery-search/track-accepted", accepted));
    let (_, duplicate) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/track",
        Some("viewer"),
        Some(batch.clone()),
    )
    .await;
    fixtures.push(("recovery-search/track-duplicate", duplicate));
    let mut stranger = batch.clone();
    stranger["device_id"] = "fixture-other".into();
    let (status, not_opted) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/track",
        Some("viewer"),
        Some(stranger),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    fixtures.push(("recovery-search/refused-not-opted-in", not_opted));
    // A second user (the operator who leads the search) shares with their
    // own 20 m sweep width: the searched area merges both, a colour each.
    let (status, lead_opted) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/opt_in",
        Some("operator"),
        Some(json!({"device_id": "fixture-tablet", "device_name": "operator's iPad", "platform": "ios", "sharing": true, "swath_width_m": 20})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lead_opted}");
    let lead_opt_in = lead_opted["opt_in_id"].as_str().unwrap().to_owned();
    let lead_points: Vec<Value> = (0..=24)
        .map(|i| {
            let p = geo(160.0, -10.0 + 5.0 * i as f64);
            json!({"seq": i + 1, "t_ms": now + i * 1000, "lat": p[0], "lon": p[1], "acc_m": 4.0})
        })
        .collect();
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/track",
        Some("operator"),
        Some(json!({"v": 1, "session_id": session_id, "opt_in_id": lead_opt_in, "device_id": "fixture-tablet", "points": lead_points})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    fixtures.push((
        "recovery-search/searched-area",
        get_ok(app, "/api/recovery_search/searched_area", Some("viewer")).await,
    ));
    fixtures.push((
        "recovery-search/status",
        get_ok(
            app,
            "/api/recovery_search?device_id=fixture-phone",
            Some("viewer"),
        )
        .await,
    ));
    let (status, stopped) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/stop",
        Some("operator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    fixtures.push(("recovery-search/stopped", stopped));
    let area = &fixtures
        .iter()
        .find(|(name, _)| *name == "recovery-search/searched-area")
        .unwrap()
        .1;
    let id_of = |name: &str| {
        area["users"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["username"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (viewer_id, operator_id) = (id_of("viewer"), id_of("operator"));
    // Clearing all of it, or another user's area: an administrator only.
    let (status, refused) = call(
        app.clone(),
        "DELETE",
        "/api/recovery_search/tracks",
        Some("viewer"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    fixtures.push(("recovery-search/refused-clear-viewer", refused));
    let (status, refused) = call(
        app.clone(),
        "DELETE",
        &format!("/api/recovery_search/tracks?user={operator_id}"),
        Some("viewer"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    fixtures.push(("recovery-search/refused-clear-other-user", refused));
    // The operator who started the search is no exception.
    let (status, _) = call(
        app.clone(),
        "DELETE",
        "/api/recovery_search/tracks",
        Some("operator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Everyone may clear their own (all their devices).
    let (status, cleared_own) = call(
        app.clone(),
        "DELETE",
        &format!("/api/recovery_search/tracks?user={viewer_id}"),
        Some("viewer"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared_own}");
    fixtures.push(("recovery-search/cleared-own", cleared_own));
    let (status, cleared) = call(
        app.clone(),
        "DELETE",
        "/api/recovery_search/tracks",
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    fixtures.push(("recovery-search/cleared", cleared));
    // The clear forgot the stopped session's devices: a late batch is refused.
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/recovery_search/track",
        Some("viewer"),
        Some(batch),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let pins = [
        (session_id.clone(), "rs-fixture-session"),
        (opt_in_id.clone(), "fixture-opt-in"),
        (lead_opt_in.clone(), "fixture-lead-opt-in"),
    ];
    for (name, mut value) in fixtures {
        replace_text(&mut value, &pins);
        pin_fields(
            &mut value,
            &[
                "started_ms",
                "stopped_ms",
                "set_ms",
                "opted_in_ms",
                "opted_out_ms",
                "first_ms",
                "last_ms",
                "cleared_ms",
                "late_upload_until_ms",
            ],
        );
        out.add(name, value);
    }
}
/// `manifest.json`, the first (deflated or stored) entry of a bundle.
pub(super) fn bundle_manifest(bundle: &[u8]) -> Value {
    let u16_at = |i: usize| u16::from_le_bytes([bundle[i], bundle[i + 1]]) as usize;
    let u32_at = |i: usize| {
        u32::from_le_bytes([bundle[i], bundle[i + 1], bundle[i + 2], bundle[i + 3]]) as usize
    };
    assert_eq!(u32_at(0), 0x0403_4b50);
    let (method, size, name_len, extra) = (u16_at(8), u32_at(18), u16_at(26), u16_at(28));
    assert_eq!(&bundle[30..30 + name_len], b"manifest.json");
    let body = &bundle[30 + name_len + extra..30 + name_len + extra + size];
    let text = if method == 8 {
        let mut out = String::new();
        std::io::Read::read_to_string(&mut flate2::read::DeflateDecoder::new(body), &mut out)
            .unwrap();
        out
    } else {
        String::from_utf8(body.to_vec()).unwrap()
    };
    serde_json::from_str(&text).unwrap()
}
/// A non-JSON fixture: written under `GS_UPDATE_CONTRACT_FIXTURES=1`, compared byte for byte otherwise.
pub(super) fn binary_fixture(name: &str, bytes: &[u8]) {
    let path = fixture_dir().join(name);
    if std::env::var(UPDATE_ENV).as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
    } else {
        assert!(
            std::fs::read(&path).ok().as_deref() == Some(bytes),
            "{name} differs from the backend's current output; regenerate with {UPDATE_ENV}=1"
        );
    }
}
pub(super) async fn replay_export(app: &axum::Router, out: &mut Fixtures) {
    let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE telemetry(id INTEGER PRIMARY KEY,timestamp_ms INTEGER,source_timestamp_ms INTEGER,sender_id TEXT,data_type TEXT,values_json TEXT,payload_json TEXT)").execute(&db).await.unwrap();
    insert_rows(&db, nominal_10k_rows()).await;
    let mut file = crate::recording_replay::test_export_from(&db)
        .await
        .unwrap();
    file["recording"] = "nominal_10k.db".into();
    file["mode"] = "flight".into();
    file["layout"] = get_ok(app, "/api/layout", Some("viewer")).await;
    file["boards"] = get_ok(app, "/api/boards", Some("viewer")).await["boards"].clone();
    file["view_config"] = get_ok(app, "/api/vehicle_visualization", Some("viewer")).await;
    file["vehicle_geometry"] = get_ok(app, crate::vehicle_geometry::PATH, Some("viewer")).await;
    file["valve_mappings"] = json!([
        {"label": "Pilot valve", "data_type": "VALVE_STATE", "index": 0, "true_label": "Open", "false_label": "Closed"},
        {"label": "Normally-open valve", "data_type": "VALVE_STATE", "index": 1, "true_label": "Open", "false_label": "Closed"},
        {"label": "Dump valve", "data_type": "VALVE_STATE", "index": 2, "true_label": "Open", "false_label": "Closed"}
    ]);
    file["configuration_provenance"] =
        "Station configuration at export; not a claim of historical capture-time configuration."
            .into();
    out.add("replay-export/flight", file);
}
/// Flight plans: a computed plan as the station stores and serves it, the list
/// (with the request defaults), the plan bundle's manifest; and the
/// loss-of-signal prediction for a simulated cut and the idle live view.
pub(super) async fn flight_plans(state: &Arc<AppState>, app: &axum::Router, out: &mut Fixtures) {
    use crate::flight_plan::{DispersionRequest, Request, WeatherRequest};
    let request = Request {
        kind: Some("flight".into()),
        label: Some("8.5 kg nominal".into()),
        fill_kg: Some(8.5),
        supercharge_psi: Some(750.0),
        tank_temp_c: Some(15.0),
        motor_model: Some("scaling".into()),
        weather: Some(WeatherRequest {
            source: Some("manual".into()),
            manual: Some(crate::apogee_planner::weather::ManualWeather {
                surface_temp_c: 20.0,
                wind_mps: 4.0,
                wind_from_deg: 300.0,
                gust_mps: 1.0,
                ..Default::default()
            }),
        }),
        site: Some(crate::apogee_planner::weather::Site {
            lat_deg: 31.758,
            lon_deg: -102.046,
            alt_msl_m: 890.0,
        }),
        dispersion: Some(DispersionRequest {
            samples: Some(20),
            seed: Some(1),
        }),
        ..Default::default()
    };
    let mut plan =
        crate::flight_plan::compute(state, &request, Some("operator".into()), T0).unwrap();
    // Timings are wall-clock readings.
    plan["compute_ms"] = json!(0.0);
    plan["dispersion"]["compute_ms"] = json!(0.0);
    crate::flight_plan::save(&crate::flight_plan::directory(state), &plan).unwrap();
    let id = plan["id"].as_str().unwrap().to_string();
    out.add(
        "flight-plans/list",
        get_ok(app, "/api/flight_plans", Some("viewer")).await,
    );
    out.add(
        "flight-plans/plan",
        get_ok(app, &format!("/api/flight_plans/{id}"), Some("viewer")).await,
    );
    let (status, refused) = call(
        app.clone(),
        "POST",
        "/api/flight_plans/run",
        Some("viewer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    out.add("flight-plans/run-forbidden", refused);
    let headers = {
        let mut h = axum::http::HeaderMap::new();
        h.insert("Authorization", "Bearer viewer-token".parse().unwrap());
        h
    };
    let bundle = crate::recording_bundle::build_plan(state.clone(), &headers, &plan, T0)
        .await
        .unwrap();
    out.add("flight-plans/bundle-manifest", bundle_manifest(&bundle));
    let body = json!({
        "last_fix": {"t_ms": T0, "lat_deg": 31.7595, "lon_deg": -102.041, "alt_msl_m": 2500.0, "ve_mps": 3.5, "vn_mps": -1.0, "vu_mps": -25.0},
        "phase": "drogue", "elapsed_s": 12.0, "site": {"lat_deg": 31.758, "lon_deg": -102.046, "alt_msl_m": 890.0}, "samples": 16,
    });
    let (status, mut simulated) = call(
        app.clone(),
        "POST",
        "/api/los_prediction/simulate",
        Some("viewer"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{simulated}");
    // The station position is the station GPS when one is known (process-wide): pin it to the launch site.
    simulated["station"] = json!({"lat_deg": 31.758, "lon_deg": -102.046});
    simulated["from_station"] = Value::Null;
    out.add("los-prediction/simulate", simulated);
    // The live view reads process-wide state other tests drive: record its idle shape.
    let mut live = get_ok(app, "/api/los_prediction", Some("viewer")).await;
    for (k, v) in [
        ("state", json!("idle")),
        ("comparison", Value::Null),
        ("history", json!([])),
        ("settings", json!({"enabled": true, "timeout_s": 5.0})),
        ("flight_state", json!("Idle")),
    ] {
        live[k] = v;
    }
    for k in [
        "last_fix",
        "signal_lost_ms",
        "since_fix_s",
        "phase",
        "predicted_now",
        "landing",
        "station",
        "from_station",
        "wind_source",
        "overlay",
    ] {
        live[k] = Value::Null;
    }
    out.add("los-prediction/idle", live);
    // The live predictor's status (every stage, from fixed inputs) and one stored run.
    // Its motor block shows the physics motor: `motor_fixtures` checks it.
    let motor = tracked(LIVE_PREDICTION)["motor_prediction"].clone();
    let (mut status, record) = crate::live_prediction::contract_examples(T0, motor);
    status["flightforge_live"] = crate::flightforge_worker::live::contract_example(T0);
    status["recovery"] = crate::live_prediction::recovery::contract_example(&status, T0);
    out.add(LIVE_PREDICTION, status);
    out.add("live-prediction/record", record);
    // The simulator's weather settings: a viewer's view, then an operator's
    // manual entry and source change (times pinned).
    out.add(
        "simulator/settings-viewer",
        get_ok(app, crate::sim_weather::PATH, Some("viewer")).await,
    );
    let manual = json!({"expected_revision": 0, "manual": {
        "surface": {"wind_mps": 6.0, "wind_from_deg": 220.0, "gust_mps": 2.0, "temp_c": 12.0, "pressure_hpa": 1002.0, "relative_humidity_pct": 55.0},
        "levels": [{"h_agl_m": 500.0, "speed_mps": 9.0, "from_deg": 230.0}, {"h_agl_m": 1500.0, "speed_mps": 14.0, "from_deg": 250.0, "temp_c": 2.0}]}});
    let (status, _) = call(
        app.clone(),
        "PUT",
        crate::sim_weather::MANUAL_PATH,
        Some("operator"),
        Some(manual),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, mut edited) = call(
        app.clone(),
        "PUT",
        crate::sim_weather::PATH,
        Some("operator"),
        Some(json!({"expected_revision": 1, "values": {"source_system": true, "provider_surface_refresh_min": 10}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    pin_fields(&mut edited, &["entered_ms", "updated_at_ms"]);
    out.add("simulator/settings-operator", edited);
}
/// Terrain (no DEM cached on the test station, plus a synthetic DEM grid
/// through the real serializer) and the live flight phases of the nominal
/// 10k flight (`GET /api/flight_phases`, assembled from fixed inputs).
pub(super) async fn terrain_and_phases(app: &axum::Router, out: &mut Fixtures) {
    out.add(
        "terrain/heightmap-unavailable",
        get_ok(
            app,
            "/api/terrain/heightmap?lat=31.758&lon=-102.046&extent_m=6000&size=65",
            Some("viewer"),
        )
        .await,
    );
    out.add(
        "terrain/status-empty",
        get_ok(
            app,
            "/api/terrain/status?lat=31.758&lon=-102.046&radius_m=1000",
            Some("viewer"),
        )
        .await,
    );
    let (fx, fy) = crate::terrain::tile_xy(31.758, -102.046, 10);
    let png =
        crate::terrain::encode_terrarium(256, 256, |x, y| 850.0 + x as f32 * 0.5 + y as f32 * 0.25);
    let temp =
        crate::terrain::tests::temp_store("fixture", &[((10, fx as u32, fy as u32), png)]).await;
    let map = crate::terrain::build_heightmap(&temp.store, 31.758, -102.046, 2_000.0, 17)
        .await
        .unwrap();
    out.add("terrain/heightmap", serde_json::to_value(map).unwrap());
    out.add(
        "buildings/area-unavailable",
        get_ok(
            app,
            "/api/buildings?lat=42.7004&lon=-77.1941&radius_m=3000",
            Some("viewer"),
        )
        .await,
    );
    let (bx, by) = crate::buildings::tests::site_tile(42.7004, -77.1941);
    let bundle =
        crate::buildings::tests::temp_bundle("fixture", &[((bx, by), 2), ((bx + 1, by), 1)]).await;
    out.add(
        "buildings/area",
        crate::buildings::area(&bundle.store, 42.7004, -77.1941, 1_500.0, 1_000, false).await,
    );
    // A newer bundle's tiles with their appearance, as a v2 client asks.
    let looks = crate::buildings::tests::temp_bundle_with(
        "fixture-v2",
        &[((bx, by), 2), ((bx + 1, by), 1)],
        true,
    )
    .await;
    out.add(
        "buildings/area-v2",
        crate::buildings::area(&looks.store, 42.7004, -77.1941, 1_500.0, 1_000, true).await,
    );
    out.add("credits/station", get_ok(app, "/api/credits", None).await);
    let rows = nominal_10k_rows();
    let reports: Vec<(i64, u8)> = rows
        .iter()
        .filter(|r| r.2 == "FLIGHT_STATE")
        .map(|r| (T0 + r.0, r.3[0].as_u64().unwrap() as u8))
        .collect();
    let fc: Vec<(i64, f64, f64, f64)> = rows
        .iter()
        .filter(|r| r.2 == "GPS_DATA" && r.0 % 10_000 == 0)
        .map(|r| {
            (
                T0 + r.0,
                r.3[0].as_f64().unwrap(),
                r.3[1].as_f64().unwrap(),
                r.3[2].as_f64().unwrap(),
            )
        })
        .collect();
    let live = crate::flight_phases::assemble(Some(T0), &reports, Vec::new(), fc.clone());
    out.add("flight-phases/live", serde_json::to_value(live).unwrap());
    // The labelled events (docs/frontend/api.md): an igniter attempt that saw
    // no current, a second one that fired, the thrust-stream fallback and
    // an abort, on the same flight's first seconds.
    use crate::igniter_fire_confirm as ig;
    let pad: Vec<(i64, u8)> = reports
        .iter()
        .copied()
        .filter(|r| r.0 <= T0 + 30_000)
        .collect();
    let messages = vec![
        (
            T0 + 1_000,
            ig::attempt_message(ig::Evidence::Launch, ig::Attempt { baseline: true }),
        ),
        (
            T0 + 17_000,
            ig::missed_message(ig::Missed {
                baseline: true,
                samples: 80,
                largest_a: 0.3,
            }),
        ),
        (
            T0 + 18_000,
            ig::attempt_message(ig::Evidence::IgniterCommand, ig::Attempt { baseline: true }),
        ),
        (T0 + 18_400, ig::message(2.6)),
        (
            T0 + 24_000,
            format!(
                "{}: the FC is flying the predicted thrust curve for the rest of the flight (ten live batches in a row missed)",
                crate::igt::thrust_stream::FALLBACK_MESSAGE
            ),
        ),
    ];
    let mut aborted = pad;
    aborted.push((T0 + 30_000, 15));
    let events =
        crate::flight_phases::assemble_with_messages(Some(T0), &aborted, Vec::new(), fc, &messages);
    out.add(
        "flight-phases/live-events",
        serde_json::to_value(events).unwrap(),
    );
}
/// The visual stream manager: `GET /api/studio` (the default layouts, scenes
/// and the source catalogue on a station without cameras), a take, and the
/// programme page's resolved scene. The station's diagrams are pinned to one
/// placeholder source, since the diagram files change on their own.
pub(super) async fn studio(root: &Path, state: &Arc<AppState>, out: &mut Fixtures) {
    let dir = root.join("studio-fixture");
    std::fs::create_dir_all(&dir).unwrap();
    let app = crate::media::studio_fixture_router(state.clone(), &dir);
    let pin = |mut value: Value| {
        let mut diagram_seen = false;
        if let Some(sources) = value["sources"].as_array_mut() {
            sources.retain_mut(|source| {
                if source["view"] != "diagram" {
                    return true;
                }
                source["id"] = json!("diagram:fixture");
                source["label"] = json!("Live diagram");
                !std::mem::replace(&mut diagram_seen, true)
            });
        }
        if value["program_url"].is_string() {
            value["program_url"] = json!("/api/media-assets/program?ticket=TICKET");
        }
        value
    };
    out.add(
        "studio/view",
        pin(get_ok(&app, "/api/studio", Some("administrator")).await),
    );
    let take =
        json!({"scene_id": "pad-camera", "transition": {"kind": "fade", "duration_ms": 800}});
    let (status, taken) = call(
        app.clone(),
        "POST",
        "/api/studio/take",
        Some("administrator"),
        Some(take.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    out.add("studio/take.request", take);
    out.add("studio/take", pin(taken.clone()));
    let ticket = taken["program_url"]
        .as_str()
        .unwrap()
        .split("ticket=")
        .nth(1)
        .unwrap()
        .to_owned();
    let mut program = get_ok(
        &app,
        &format!("/api/media-assets/program/state?ticket={ticket}"),
        Some("administrator"),
    )
    .await;
    let scene = program["studio"].take();
    assert!(scene.is_object(), "{program}");
    out.add("studio/program-scene", scene);
    // Mission Live's trajectory (the programme state's `trajectory`), from a
    // scripted flight with fixed times on fresh stations.
    let one = crate::state::tests::test_app_state().await;
    out.add(
        "program/trajectory",
        crate::media::program_trajectory_fixture(&one, false),
    );
    let two = crate::state::tests::test_app_state().await;
    out.add(
        "program/trajectory-two-stage",
        crate::media::program_trajectory_fixture(&two, true),
    );
}
/// Opt-in cameras: the listing with a started camera that is sending, a
/// started one still connecting and a stopped one that asked the relay; the
/// same in `/api/live_streams`; and start/stop.
pub(super) async fn cameras(root: &Path, state: &Arc<AppState>, out: &mut Fixtures) {
    let dir = root.join("camera-fixture");
    std::fs::create_dir_all(&dir).unwrap();
    let relay = axum::Router::new().route(
        "/v3/paths/list",
        axum::routing::get(|| async {
            axum::Json(json!({"items": [{"name": "pad-wide", "ready": true}]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });
    let app = crate::media::camera_fixture_router(state.clone(), &dir, format!("http://{address}"));
    let start = call(
        app.clone(),
        "POST",
        "/api/video/streams/pad-wide/start",
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(start.0, StatusCode::OK, "{}", start.1);
    out.add("cameras/start", start.1);
    assert_eq!(
        call(
            app.clone(),
            "POST",
            "/api/video/streams/tower/start",
            Some("administrator"),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    // The relay asks on a sender's behalf: refused, and listed as off.
    let refused = app
        .clone()
        .oneshot(
            Request::post("/api/video/relay-auth")
                .header("Content-Type", "application/json")
                .body(Body::from(json!({"user": "camera", "password": "fixture-only", "action": "read", "path": "infield", "protocol": "rtsp"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    out.add(
        "cameras/streams",
        get_ok(&app, "/api/video/streams", Some("administrator")).await,
    );
    let mut live = get_ok(&app, "/api/live_streams", Some("administrator")).await;
    for feed in live["streams"].as_array_mut().unwrap() {
        let id = feed["id"].as_str().unwrap().to_owned();
        feed["url"] = json!(format!("/api/media-assets/streams/{id}?ticket=TICKET"));
    }
    out.add("cameras/live-streams", json!({"default_stream_id": live["default_stream_id"], "streams": live["streams"], "can_manage_stream": live["can_manage_stream"]}));
    let stop = call(
        app.clone(),
        "POST",
        "/api/video/streams/tower/stop",
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(stop.0, StatusCode::OK, "{}", stop.1);
    out.add("cameras/stop", stop.1);
    relay.abort();
}
/// `fire-archive/list`: the seeded archive with its derived data (burn
/// phases, tank maximum, chamber peak, the served environment), as a viewer
/// reads it.
async fn fire_archive(state: &Arc<AppState>, app: &axum::Router, out: &mut Fixtures) {
    let data = crate::fire_archive::data_dir(state);
    crate::fire_archive::ensure_seeded(&data).unwrap();
    crate::fire_archive::refresh_derived(&data).unwrap();
    out.add(
        "fire-archive/list",
        get_ok(app, "/api/fire_archive", Some("viewer")).await,
    );
}

/// The Simulator's runs (docs/simulator-runs.md): the catalog on this
/// hardware station (Run refused with the reason) and on a simulated one, a
/// finished flight run with a radio cut, a ground test at 50 % loss and the
/// list of both.
pub(super) async fn sim_runs(app: &axum::Router, state: &Arc<AppState>, out: &mut Fixtures) {
    use crate::sim_runs::{SimRequest, Wind};
    // The FirmwareSimulator entry's reason names whether this machine has a
    // firmware-sim build; the fixtures state a station that has one, as the
    // station-mode fixtures do (`firmware_unavailable: None`), so they are the
    // same with or without a build in the cache.
    let _build = crate::firmware_sim_mode::test_support::thread_build_present(true);
    let mut refused = get_ok(app, "/api/sim/catalog", Some("viewer")).await;
    refused["running"] = Value::Null;
    out.add("sim/catalog-refused", refused);
    let _mode = thread_mode(Mode::Testing);
    let _sim = crate::flight_sim::test_support::thread_sim(true);
    // `running` is the process's run slot (other tests use it): none here.
    let mut catalog = get_ok(app, "/api/sim/catalog", Some("viewer")).await;
    catalog["running"] = Value::Null;
    out.add("sim/catalog", catalog);
    let flight = SimRequest {
        name: Some("Nominal, radio cut in the descent".into()),
        fill_kg: Some(8.2),
        supercharge_psi: Some(750.0),
        tank_temp_c: Some(15.0),
        motor_model: Some("scaling".into()),
        target_apogee_m: Some(3048.0),
        wind: Some(Wind {
            speed_mps: 4.0,
            from_deg: 300.0,
            gust_mps: Some(1.0),
        }),
        radio_loss_pct: Some(10.0),
        radio_cut_s: Some(60.0),
        dispersion_samples: Some(20),
        seed: Some(1),
        ..Default::default()
    };
    let mut run = crate::sim_runs::fixture_run(state, "sim-1767225600000-0a1b2c3d", T0, &flight);
    // The received fix times are one per 0.2 s: kept to the first second.
    if let Some(r) = run["result"]["link"]["received_t_s"].as_array_mut() {
        r.truncate(5);
    }
    out.add("sim/run-flight", run.clone());
    let gt = tracked(GROUND_TEST_RUN);
    out.add(GROUND_TEST_RUN, gt.clone());
    let row = |d: &Value| {
        let mut row = d.clone();
        for k in ["result", "plan"] {
            row.as_object_mut().unwrap().remove(k);
        }
        row
    };
    let mut pinned = row(&run);
    pinned["pinned"] = json!(true);
    pinned["note"] = json!("Reference run for the 2026-12 launch.");
    out.add(
        "sim/runs",
        json!({"label": crate::sim_runs::LABEL, "runs": [row(&gt), pinned],
               "storage": {"runs": 2, "pinned": 1, "bytes": 412_345},
               "settings": {"keep_days": 30, "max_runs": 100, "landing_radius_m": 2000.0}, "running": null}),
    );
    out.add("sim/progress", sim_progress_example());
}

/// `GET /api/sim/progress` (and its pushed resource) mid-run: a flight run in
/// its landing dispersion and a refine that failed. The registry is the
/// process's, so the example is built from its own types.
fn sim_progress_example() -> Value {
    use crate::sim_progress::*;
    let running = Task {
        id: "run:sim-1767225600000-0a1b2c3d".into(),
        source: Source::SimRun,
        kind: "flight".into(),
        label: "Flight 8.20 kg".into(),
        state: TaskState::Running,
        stage: "Landing dispersion".into(),
        done: Some(23),
        total: Some(50),
        unit: Some("flights".into()),
        fraction: Some(0.33),
        started_ms: T0,
        updated_ms: T0 + 4_100,
        ended_ms: None,
        eta_s: eta(Some(0.33), 4_100),
        cancellable: true,
        error: None,
        result: None,
        by: Some("operator".into()),
    };
    let failed = Task {
        id: "ff:t-gs-1767225500000-r".into(),
        source: Source::Flightforge,
        kind: "refine".into(),
        label: "Refine to the 2026-12 flight".into(),
        state: TaskState::Failed,
        stage: "Failed".into(),
        done: Some(4),
        total: Some(30),
        unit: Some("steps".into()),
        fraction: Some(0.13),
        started_ms: T0 - 100_000,
        updated_ms: T0 - 90_000,
        ended_ms: Some(T0 - 90_000),
        eta_s: None,
        cancellable: false,
        error: Some("The recording has no barometer altitude to fit.".into()),
        result: None,
        by: Some("operator".into()),
    };
    serde_json::to_value(Snapshot {
        format: FORMAT,
        seq: 42,
        tasks: vec![failed, running],
        revisions: Revisions {
            runs: 7,
            recordings: 3,
            refined: 1,
            targets: 0,
            flight_setup: 0,
        },
    })
    .unwrap()
}

/// The Simulator's ground test on the physics motor.
fn ground_test_run(state: &AppState) -> Value {
    let request = crate::sim_runs::SimRequest {
        name: Some("Ground test, 50 % loss".into()),
        kind: Some("ground_test".into()),
        fill_kg: Some(8.0),
        motor_model: Some("physics".into()),
        radio_loss_pct: Some(50.0),
        seed: Some(2),
        ..Default::default()
    };
    crate::sim_runs::fixture_run(state, "sim-1767225660000-4e5f6a7b", T0 + 60_000, &request)
}

/// A test fire's bundle from a station with the data files and a computed
/// plan: none of the files, and none of the calibration's values.
async fn a_bundle_leaves_the_motor_data_out(
    root: &Path,
    state: &Arc<AppState>,
    model: &crate::apogee_planner::hybrid::Loaded,
) {
    let plan = crate::apogee_planner::compute(state, None).unwrap();
    assert!(plan.physics_fit.is_some());
    let capture = "2027-01-15_09-00-00_fire";
    crate::burn_report::tests::capture_folder(root, capture, "test_fire", true).await;
    let id = crate::recording_store::RecordingId::event_id(
        crate::recording_store::EventKind::Launch,
        capture,
    );
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("Authorization", "Bearer viewer-token".parse().unwrap());
    let options = crate::recording_bundle::Options {
        records: Some(false),
        ..Default::default()
    };
    let bundle = crate::recording_bundle::build(state.clone(), &headers, &id, &options, T0)
        .await
        .unwrap();
    let mut entries = crate::flight_review::zip::read(&bundle);
    let nested: Vec<_> = entries
        .iter()
        .filter(|e| e.0.ends_with(".zip"))
        .flat_map(|e| crate::flight_review::zip::read(&e.1))
        .collect();
    entries.extend(nested);
    let planner = entries
        .iter()
        .find(|e| e.0 == "derived/apogee_planner.json")
        .unwrap();
    let planner: Value = serde_json::from_slice(&planner.1).unwrap();
    assert_eq!(planner["last_plan"]["physics_fit"]["values"], json!([]));
    // Every number of the calibration (its values and whatever record it keeps), as it would be printed.
    fn numbers(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Number(_) => out.push(v.to_string()),
            Value::Array(a) => a.iter().for_each(|x| numbers(x, out)),
            Value::Object(o) => o.values().for_each(|x| numbers(x, out)),
            _ => {}
        }
    }
    let mut calibrated = Vec::new();
    numbers(&model.spec["calibrated"], &mut calibrated);
    calibrated.retain(|v| v.len() >= 7);
    assert!(!calibrated.is_empty());
    for (name, bytes) in &entries {
        assert!(!name.contains("hybrid_motor") && !name.contains("sweet_v6"));
        let text = String::from_utf8_lossy(bytes);
        assert!(!calibrated.iter().any(|v| text.contains(v)), "{name}");
    }
}

/// The examples of the physics motor, checked or rewritten with the made-up
/// motor (docs/motor-data.md): the same on every machine, and no real motor's
/// value or result in them.
async fn motor_fixtures(model: &crate::apogee_planner::hybrid::Loaded) {
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    // The motor is fitted to the seeded fires.
    crate::fire_archive::ensure_seeded(&crate::fire_archive::data_dir(&state)).unwrap();
    {
        let _mode = thread_mode(Mode::Normal);
        a_bundle_leaves_the_motor_data_out(&root.0, &state, model).await;
    }
    // Testing mode before the example: its motor setup's purpose follows the
    // station mode (static fire in test fire and the ground test).
    let _mode = thread_mode(Mode::Testing);
    let _sim = crate::flight_sim::test_support::thread_sim(true);
    let mut status = tracked(LIVE_PREDICTION);
    status["motor_prediction"] = crate::motor_prediction::contract_example(T0);
    for (name, value) in [
        (LIVE_PREDICTION, status),
        (GROUND_TEST_RUN, ground_test_run(&state)),
    ] {
        let text = format!("{}\n", serde_json::to_string_pretty(&value).unwrap());
        let path = fixture_dir().join(format!("{name}.json"));
        let same = std::fs::read_to_string(&path).unwrap() == text;
        if !same && std::env::var(UPDATE_ENV).as_deref() == Ok("1") {
            std::fs::write(&path, text).unwrap();
        } else {
            assert!(same, "{name} is stale; regenerate with {UPDATE_ENV}=1");
        }
    }
}

#[tokio::test]
async fn contract_fixtures_match_the_backend() {
    use crate::apogee_planner::hybrid;
    // The physics motor's examples first: the examples below read the ground test run.
    if crate::motor_data_tests::with_synthetic_data() {
        motor_fixtures(hybrid::loaded().unwrap()).await;
        return;
    }
    // With the private files, a bundle leaves their calibration out too.
    if std::env::var(hybrid::DATA_DIR_ENV).as_deref() != Ok(crate::motor_data_tests::NO_DATA)
        && let Some(model) = hybrid::loaded_or_skip()
    {
        let root = TestDirectory::new();
        let state = station(&root.0).await;
        crate::fire_archive::ensure_seeded(&crate::fire_archive::data_dir(&state)).unwrap();
        let _mode = thread_mode(Mode::Normal);
        a_bundle_leaves_the_motor_data_out(&root.0, &state, model).await;
    }
    if !crate::motor_data_tests::without_data() {
        return;
    }
    let _mode = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state.clone(), String::new());
    let mut out = Fixtures::default();
    station_modes(&root.0, &state, &mut out).await;
    // The switch above went to HITL; read the rest in Normal mode.
    drop(_mode);
    let _mode = thread_mode(Mode::Normal);
    operating_mode(&app, &mut out).await;
    pushed_resources(&state, &mut out).await;
    board_recovery(&app, &mut out).await;
    flight_state(&app, &state, &mut out).await;
    launch_clock(&app, &state, &mut out).await;
    action_policy(&app, &state, &mut out).await;
    alerts(&app, &state, &mut out).await;
    alert_condition_limits(&mut out);
    radio_tx_budget(&mut out);
    link_health(&mut out);
    replay_view_profiles(&mut out);
    radio_modem(&app, &mut out).await;
    radio_link_stats(&app, &mut out).await;
    rrls_status(&app, &mut out).await;
    auth(&app, &mut out).await;
    fc_estimator(&app, &mut out).await;
    igniter_fired_notification(&state, &app, &mut out).await;
    vehicle_geometry(&app, &mut out).await;
    definitions_version(&app, &mut out).await;
    live_summary(&app, &mut out).await;
    replay_export(&app, &mut out).await;
    replay_bundle(&root.0, &state, &app, &mut out).await;
    flight_plans(&state, &app, &mut out).await;
    launch_weather(&state, &app, &mut out).await;
    fire_archive(&state, &app, &mut out).await;
    recovery_search(&app, &mut out).await;
    terrain_and_phases(&app, &mut out).await;
    sim_runs(&app, &state, &mut out).await;
    flightforge(&state, &mut out);
    studio(&root.0, &state, &mut out).await;
    cameras(&root.0, &state, &mut out).await;
    proximity(&app, &mut out).await;
    station_parameters(&app, &mut out).await;
    station_site(&mut out);
    settings_access(&app, &mut out).await;
    station_pairing(&root.0, &mut out);
    board_sd_uploads(&state, &app, &mut out).await;
    device_pairing(&app, &mut out).await;
    htfp_live(&mut out).await;
    drop(_mode);
    watch_action_labels(&mut out);
    board_abort_hitl(&mut out).await;
    self_test_confirmation(&mut out).await;
    out.finish();
}
