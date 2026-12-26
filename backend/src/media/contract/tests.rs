#[test]
fn legacy_vehicle_phase_maps_upgrade_once_without_changing_chute_identity() {
    let mut vehicle: super::Vehicle = serde_json::from_value(serde_json::json!({
        "phase_animations": {"ParachuteDeploy":"drogue", "Descent":"main"},
        "motions": [{"node":"drogue", "transform":"visible", "axis":[0,1,0],
            "from":0, "to":1, "phase_values":{"ParachuteDeploy":1}},
            {"node":"main", "transform":"visible", "axis":[0,1,0],
            "from":0, "to":1, "phase_values":{"Descent":1}}]
    }))
    .unwrap();
    vehicle.normalize_flight_phases().unwrap();
    assert_eq!(vehicle.phase_animations["Descent"], "drogue");
    assert_eq!(vehicle.phase_animations["Reefing"], "main");
    assert_eq!(vehicle.motions[0].phase_values["Descent"], 1.0);
    assert_eq!(vehicle.motions[1].phase_values["Reefing"], 1.0);
    let once = serde_json::to_value(&vehicle).unwrap();
    vehicle.normalize_flight_phases().unwrap();
    assert_eq!(serde_json::to_value(vehicle).unwrap(), once);
}
use super::*;
#[test]
fn saved_tiles_reject_duplicate_ids_and_out_of_canvas_geometry() {
    let tile = CameraTile {
        stream_id: "front".into(),
        x: 0.0,
        y: 0.0,
        width: 65.0,
        height: 100.0,
    };
    assert!(valid_tiles(std::slice::from_ref(&tile)));
    assert!(!valid_tiles(&[tile.clone(), tile.clone()]));
    for bad in [
        CameraTile {
            x: 60.0,
            ..tile.clone()
        },
        CameraTile {
            width: 0.0,
            ..tile.clone()
        },
        CameraTile {
            y: f64::NAN,
            ..tile.clone()
        },
        CameraTile {
            stream_id: "../front".into(),
            ..tile.clone()
        },
    ] {
        assert!(!valid_tiles(&[bad]));
    }
}

#[tokio::test]
async fn selected_frontend_replay_asset_is_served_or_explicitly_absent() {
    for (file, name) in [
        ("replay-scene.js", "REPLAY_SCENE_JS"),
        ("tclock.js", "TCLOCK_JS"),
    ] {
        let result = three_asset(Path(file.into())).await;
        match gs_browser_assets::asset_bytes(name) {
            Some(expected) => {
                let response = result.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()[header::CONTENT_TYPE], "text/javascript");
                let body = axum::body::to_bytes(response.into_body(), expected.len() + 1)
                    .await
                    .unwrap();
                assert_eq!(body.as_ref(), expected);
            }
            None => assert_eq!(result.err().unwrap().status(), StatusCode::NOT_FOUND),
        }
    }
}
#[tokio::test]
async fn selected_frontend_terrain_and_map_assets_are_served_or_explicitly_absent() {
    for (file, name) in [
        ("terrain.js", "TERRAIN_JS"),
        ("map-3d.js", "MAP_3D_JS"),
        ("buildings.js", "BUILDINGS_JS"),
        ("trajectory-view.js", "TRAJECTORY_VIEW_JS"),
        ("trajectory-path.js", "TRAJECTORY_PATH_JS"),
    ] {
        let result = three_asset(Path(file.into())).await;
        match gs_browser_assets::asset_bytes(name) {
            Some(expected) => {
                let response = result.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), expected.len() + 1)
                    .await
                    .unwrap();
                assert_eq!(body.as_ref(), expected);
            }
            None => assert_eq!(result.err().unwrap().status(), StatusCode::NOT_FOUND),
        }
    }
}
#[tokio::test]
async fn unknown_renderer_asset_remains_not_found() {
    assert_eq!(
        three_asset(Path("unlisted.js".into()))
            .await
            .err()
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[test]
fn vehicle_defaults_preserve_frontend_contract() {
    let config: Vehicle = serde_json::from_str(r#"{"stages":[{"id":"booster","label":"Stage 1","components":[{"id":"motor","label":"Motor","binding":{"data_type":"THRUST"}}]}]}"#).unwrap();
    assert_eq!(
        config.stages[0].components[0]
            .binding
            .as_ref()
            .unwrap()
            .scale,
        1.0
    );
    let wire = serde_json::to_value(config).unwrap();
    for key in [
        "model_url",
        "ground_model_url",
        "renderer_url",
        "phase_animations",
        "attitude",
        "stages",
        "ground_systems",
    ] {
        assert!(wire.get(key).is_some());
    }
}
#[test]
fn dashboard_defaults_have_real_telemetry_channels() {
    let stats = default_stats();
    assert_eq!(stats.len(), 6);
    assert_eq!(stats[0].binding.data_type, "GPS_NAV");
    assert_eq!(stats[0].binding.sender_id.as_deref(), Some("RF"));
    assert_eq!(stats[0].binding.index, 2);
    assert_eq!(
        stats[3].binding.data_type,
        crate::loadcell::DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE
    );
    assert_eq!(
        stats[4].binding.data_type,
        crate::loadcell::DERIVED_WEIGHT_DATA_TYPE
    );
    assert_eq!(
        stats[5].binding.data_type,
        crate::loadcell::DERIVED_FILL_PERCENT_DATA_TYPE
    );
}

/// Media ticket ids are bearer credentials: both lookups (session media
/// tickets and OBS children) compare them in time independent of where a
/// presented id differs (row 782), and only a whole match counts.
#[test]
fn media_ticket_ids_match_only_whole_and_in_constant_time() {
    let id = "obsc1.AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEf";
    assert!(ticket_id_matches(id, id));
    assert!(ticket_id_matches("", ""));
    let mut last = id.to_string();
    last.pop();
    last.push('g');
    for presented in [
        last.as_str(),
        &id[..id.len() - 1],
        &format!("{id}x"),
        "",
        "xbsc1.AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_AbCdEf",
    ] {
        assert!(!ticket_id_matches(id, presented), "{presented}");
    }
    let audience = include_str!("../audience_access.rs");
    let contract = include_str!("../contract.rs");
    assert!(audience.contains("ticket_id_matches(&ticket.id, token)"));
    assert!(!audience.contains("ticket.id == token"));
    assert!(contract.contains("ticket_id_matches(&t.id, id)"));
    assert!(!contract.contains(concat!("&t.id ", "== id")));
}
