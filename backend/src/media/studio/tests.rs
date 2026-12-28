use super::*;

#[test]
fn defaults_are_valid_and_cover_every_preset() {
    let studio = Studio::default();
    validate_layouts(&studio.layouts).unwrap();
    validate_scenes(&studio.scenes, &studio.layouts).unwrap();
    for id in ["full", "pip", "side_by_side", "grid_2x2", "lower_third"] {
        assert!(
            studio
                .layouts
                .iter()
                .any(|l| l.id == id && Some(&l.slots) == preset(id).as_ref()),
            "{id}"
        );
    }
    assert!(studio.scenes.len() <= 9, "every default scene has a hotkey");
    assert!(
        studio.wants_diagram(),
        "the station-mode diagram is a default scene"
    );
}

#[test]
fn studio_round_trips_and_old_presentations_get_the_defaults() {
    let studio = Studio::default();
    let wire = serde_json::to_value(&studio).unwrap();
    assert_eq!(
        serde_json::from_value::<Studio>(wire.clone()).unwrap(),
        studio
    );
    assert_eq!(
        wire["transition"],
        serde_json::json!({"kind": "fade", "duration_ms": 600})
    );
    let old: contract::Presentation =
        serde_json::from_value(serde_json::json!({"broadcast": {"layout": "grid"}})).unwrap();
    assert_eq!(old.broadcast.studio, studio);
}

#[test]
fn source_ids_are_generic_and_checked() {
    assert_eq!(
        parse_source("camera:pad-wide"),
        Some(SourceRef::Camera("pad-wide".into()))
    );
    assert_eq!(
        parse_source("camera-auto:2"),
        Some(SourceRef::AutoCamera(2))
    );
    assert_eq!(
        parse_source("diagram:flight"),
        Some(SourceRef::Diagram("flight".into()))
    );
    assert_eq!(
        parse_source("overlay:lower-third"),
        Some(SourceRef::BuiltIn("overlay:lower-third"))
    );
    for bad in [
        "camera:../x",
        "camera-auto:0",
        "camera-auto:9",
        "diagram:",
        "telemetry:nope",
        "nope",
        "",
    ] {
        assert_eq!(parse_source(bad), None, "{bad}");
    }
}

#[test]
fn layouts_reject_out_of_canvas_tiny_or_repeated_slots() {
    let ok = Layout {
        id: "l".into(),
        name: "L".into(),
        slots: preset("pip").unwrap(),
    };
    validate_layouts(std::slice::from_ref(&ok)).unwrap();
    let bad = |f: &dyn Fn(&mut Layout)| {
        let mut l = ok.clone();
        f(&mut l);
        validate_layouts(&[l]).is_err()
    };
    assert!(bad(&|l| l.slots[1].x = 80.0));
    assert!(bad(&|l| l.slots[1].width = 4.0));
    assert!(bad(&|l| l.slots[1].y = f64::NAN));
    assert!(bad(&|l| l.slots[1].id = "main".into()));
    assert!(bad(&|l| l.slots[1].z = 10));
    assert!(bad(&|l| l.slots.clear()));
    assert!(bad(&|l| l.name = " padded".into()));
    assert!(
        validate_layouts(&[ok.clone(), ok]).is_err(),
        "repeated layout ID"
    );
}

#[test]
fn scenes_need_their_layout_slots_and_one_diagram() {
    let studio = Studio::default();
    let mut scene = studio.scene("camera-diagram").unwrap().clone();
    scene
        .sources
        .insert("right".into(), "diagram:flight".into());
    validate_scenes(std::slice::from_ref(&scene), &studio.layouts).unwrap();
    let mut two = scene.clone();
    two.layout_id = "grid_2x2".into();
    two.sources = BTreeMap::from([
        ("a".into(), "diagram:flight".into()),
        ("b".into(), "diagram:network".into()),
    ]);
    assert!(
        validate_scenes(&[two], &studio.layouts)
            .unwrap_err()
            .contains("one live diagram")
    );
    let mut missing = scene.clone();
    missing.sources.insert("pip".into(), "camera:x".into());
    assert!(validate_scenes(&[missing], &studio.layouts).is_err());
    let mut repeated = scene.clone();
    repeated
        .sources
        .insert("left".into(), "diagram:flight".into());
    assert!(validate_scenes(&[repeated], &studio.layouts).is_err());
    let mut no_layout = scene;
    no_layout.layout_id = "gone".into();
    assert!(validate_scenes(&[no_layout], &studio.layouts).is_err());
}

#[test]
fn resolution_follows_live_visible_cameras_and_stacking() {
    let studio = Studio::default();
    let mut presentation = contract::Presentation::default();
    presentation.broadcast.hidden_stream_ids = vec!["hidden".into()];
    presentation
        .stream_labels
        .insert("pad".into(), "Pad wide".into());
    let streams = vec![
        StreamInfo {
            id: "hidden".into(),
            name: "hidden".into(),
            live: true,
            running: true,
        },
        StreamInfo {
            id: "off".into(),
            name: "off".into(),
            live: false,
            running: false,
        },
        StreamInfo {
            id: "transcoded-pad".into(),
            name: "pad".into(),
            live: true,
            running: true,
        },
    ];
    let scene = studio.scene("interview").unwrap();
    let layout = studio
        .layouts
        .iter()
        .find(|l| l.id == scene.layout_id)
        .unwrap();
    let resolved = resolve(scene, layout, &streams, &presentation);
    assert_eq!(resolved.cameras, ["pad"]);
    let slots = resolved.value["slots"].as_array().unwrap();
    assert_eq!(slots[0]["id"], "main");
    assert_eq!(slots[0]["source"]["stream_id"], "pad");
    assert_eq!(slots[0]["source"]["label"], "Pad wide");
    assert_eq!(
        slots[1]["source"]["stream_id"],
        serde_json::Value::Null,
        "no second live visible camera"
    );
    let (single, layout) = single_source("overlay:lower-third").unwrap();
    let resolved = resolve(&single, &layout, &streams, &presentation);
    assert_eq!(resolved.value["slots"][0]["source"]["transparent"], true);
    assert_eq!(resolved.value["program_bar"], false);
    assert!(single_source("nope").is_none());
    // A stopped camera on air is shown off; it is not started or listed as live.
    let (single, layout) = single_source("camera:off").unwrap();
    let resolved = resolve(&single, &layout, &streams, &presentation);
    assert_eq!(resolved.value["slots"][0]["source"]["off"], true);
    assert_eq!(
        resolved.value["slots"][0]["source"]["stream_id"],
        serde_json::Value::Null
    );
    assert!(resolved.cameras.is_empty());
    let (single, layout) = single_source("camera:pad").unwrap();
    assert!(
        resolve(&single, &layout, &streams, &presentation).value["slots"][0]["source"]
            .get("off")
            .is_none()
    );
}

#[test]
fn only_diagram_scenes_capture_diagram_inputs() {
    let mut studio = Studio::default();
    for scene in &mut studio.scenes {
        scene.sources.retain(|_, id| !id.starts_with("diagram:"));
    }
    assert!(!studio.wants_diagram());
    studio.scenes[0]
        .sources
        .insert("main".into(), "diagram:flight".into());
    assert!(studio.wants_diagram());
}

/// The routes end to end: manager-only, revision-checked edits that keep
/// scenes whole, a take that always applies and puts the studio on air,
/// the programme page's resolved scene (Program, Preview, one source) and
/// a broadcast form that cannot edit the studio.
#[tokio::test]
async fn studio_routes_edit_take_and_feed_the_programme() {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;
    let root = crate::recording_export::tests::TestDirectory::new();
    let app = crate::recording_export::tests::export_state(&root.0, true).await;
    std::fs::write(root.0.join("auth.json"), serde_json::json!({"anonymous":{"view_data":true},"users":[
        {"username":"producer","roles":["stream_master"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
        {"username":"watcher","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}]}).to_string()).unwrap();
    for (token, user) in [
        ("studio-producer", "producer"),
        ("studio-watcher", "watcher"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(user).execute(&app.auth_db).await.unwrap();
    }
    let state = test_state(app, &root.0);
    let router = contract::routes().merge(routes()).with_state(state.clone());
    let call = |method: &str, path: &str, token: &str, body: serde_json::Value| {
        let router = router.clone();
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        async move {
            let response = router.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 4_000_000).await.unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into()),
            )
        }
    };
    let null = serde_json::Value::Null;
    // Stream-manager access only.
    assert_eq!(
        call("GET", "/api/studio", "studio-watcher", null.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            "POST",
            "/api/studio/take",
            "studio-watcher",
            serde_json::json!({"scene_id":"slate","transition":{"kind":"cut","duration_ms":0}})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, view) = call("GET", "/api/studio", "studio-producer", null.clone()).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["on_air"], false);
    assert_eq!(view["revision"], 0);
    assert_eq!(
        view["scenes"].as_array().unwrap().len(),
        Studio::default().scenes.len()
    );
    let ids: Vec<&str> = view["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    for id in [
        "camera-auto:1",
        "telemetry:stats",
        "telemetry:tclock",
        "overlay:lower-third",
        "graphic:slate",
    ] {
        assert!(ids.contains(&id), "{id}");
    }
    assert!(
        ids.iter().any(|id| id.starts_with("diagram:")),
        "the station's diagrams are sources"
    );
    for id in [
        "diagram:mode",
        "diagram:flight",
        "diagram:test_fire",
        "diagram:ground_test",
    ] {
        assert!(ids.contains(&id), "the per-mode view {id} is a source");
    }
    assert_eq!(
        view["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "camera-auto:1")
            .unwrap()["state"],
        "no_signal"
    );
    assert_eq!(
        view["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "graphic:slate")
            .unwrap()["state"],
        "ready"
    );
    let diagram = ids
        .iter()
        .find(|id| id.starts_with("diagram:"))
        .unwrap()
        .to_string();

    // Layouts: a new one saves; removing a slot a scene fills is refused.
    let mut layouts = view["layouts"].clone();
    layouts.as_array_mut().unwrap().push(serde_json::json!({"id":"corner","name":"Corner","slots":[{"id":"main","x":0,"y":0,"width":100,"height":100},{"id":"bug","x":75,"y":5,"width":20,"height":15,"z":3}]}));
    let (status, saved) = call(
        "POST",
        "/api/studio/layouts",
        "studio-producer",
        serde_json::json!({"revision":0,"layouts":layouts}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 1);
    let (status, _) = call(
        "POST",
        "/api/studio/layouts",
        "studio-producer",
        serde_json::json!({"revision":0,"layouts":layouts}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale editor reloads first");
    let mut shrunk = saved["layouts"].clone();
    shrunk
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|l| l["id"] == "pip")
        .unwrap()["slots"]
        .as_array_mut()
        .unwrap()
        .pop();
    let (status, message) = call(
        "POST",
        "/api/studio/layouts",
        "studio-producer",
        serde_json::json!({"revision":1,"layouts":shrunk}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        message.as_str().unwrap().contains("scene still uses"),
        "{message}"
    );

    // Scenes: a diagram with a T-clock bug on the new layout.
    let mut scenes = saved["scenes"].clone();
    scenes.as_array_mut().unwrap().push(serde_json::json!({"id":"corner-diagram","name":"Corner diagram","layout_id":"corner","sources":{"main":diagram,"bug":"overlay:tclock-bug"},"program_bar":false}));
    let (status, saved) = call(
        "POST",
        "/api/studio/scenes",
        "studio-producer",
        serde_json::json!({"revision":1,"scenes":scenes}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let mut bad = saved["scenes"].clone();
    bad[0]["sources"]["main"] = "telemetry:nope".into();
    assert_eq!(
        call(
            "POST",
            "/api/studio/scenes",
            "studio-producer",
            serde_json::json!({"revision":2,"scenes":bad})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Take: no revision, always applies, puts the studio on air.
    let (status, taken) = call("POST", "/api/studio/take", "studio-producer", serde_json::json!({"scene_id":"corner-diagram","transition":{"kind":"fade","duration_ms":900}})).await;
    assert_eq!(status, StatusCode::OK, "{taken}");
    assert_eq!(
        (
            taken["on_air"].clone(),
            taken["program_scene_id"].clone(),
            taken["take_seq"].clone()
        ),
        (true.into(), "corner-diagram".into(), 1.into())
    );
    assert_eq!(
        taken["transition"],
        serde_json::json!({"kind":"fade","duration_ms":900})
    );
    assert_eq!(
        call(
            "POST",
            "/api/studio/take",
            "studio-producer",
            serde_json::json!({"scene_id":"gone","transition":{"kind":"cut","duration_ms":0}})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call(
            "POST",
            "/api/studio/take",
            "studio-producer",
            serde_json::json!({"scene_id":"slate","transition":{"kind":"fade","duration_ms":60000}})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // The scene on Program stays.
    let without: Vec<_> = taken["scenes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["id"] != "corner-diagram")
        .cloned()
        .collect();
    let (status, message) = call(
        "POST",
        "/api/studio/scenes",
        "studio-producer",
        serde_json::json!({"revision":taken["revision"],"scenes":without}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.as_str().unwrap().contains("on Program"));

    // The programme page: Program, the Preview monitor and one source.
    let ticket = taken["program_url"]
        .as_str()
        .unwrap()
        .split("ticket=")
        .nth(1)
        .unwrap()
        .to_owned();
    let (status, program) = call(
        "GET",
        &format!("/api/media-assets/program/state?ticket={ticket}"),
        "studio-producer",
        null.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{program}");
    assert_eq!(program["studio"]["scene_id"], "corner-diagram");
    assert_eq!(program["studio"]["mode"], "program");
    assert_eq!(program["studio"]["take_seq"], 1);
    assert_eq!(program["studio"]["program_bar"], false);
    assert_eq!(
        program["studio"]["slots"][1]["source"]["view"],
        "tclock_bug"
    );
    assert_eq!(program["studio"]["slots"][1]["source"]["transparent"], true);
    assert!(
        program["diagram_topology"]["id"].is_string(),
        "the scene's diagram topology rides along"
    );
    let (_, preview) = call(
        "GET",
        &format!("/api/media-assets/program/state?ticket={ticket}&scene=slate"),
        "studio-producer",
        null.clone(),
    )
    .await;
    assert_eq!(
        (
            preview["studio"]["scene_id"].clone(),
            preview["studio"]["mode"].clone()
        ),
        ("slate".into(), "preview".into())
    );
    assert_eq!(preview["diagram_topology"], serde_json::Value::Null);
    let (_, single) = call(
        "GET",
        &format!("/api/media-assets/program/state?ticket={ticket}&source=overlay:lower-third"),
        "studio-producer",
        null.clone(),
    )
    .await;
    assert_eq!(single["studio"]["mode"], "source");
    assert_eq!(
        single["studio"]["slots"][0]["source"]["view"],
        "lower_third"
    );
    assert_eq!(
        call(
            "GET",
            &format!("/api/media-assets/program/state?ticket={ticket}&scene=gone"),
            "studio-producer",
            null.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            "GET",
            &format!("/api/media-assets/program/state?ticket={ticket}&source=nope"),
            "studio-producer",
            null.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    // A viewer's ticket shows Program but not an unaired scene.
    let (_, live) = call("GET", "/api/live_streams", "studio-watcher", null.clone()).await;
    let viewer = live["program_url"]
        .as_str()
        .unwrap()
        .split("ticket=")
        .nth(1)
        .unwrap()
        .to_owned();
    assert_eq!(
        call(
            "GET",
            &format!("/api/media-assets/program/state?ticket={viewer}"),
            "studio-watcher",
            null.clone()
        )
        .await
        .1["studio"]["scene_id"],
        "corner-diagram"
    );
    assert_eq!(
        call(
            "GET",
            &format!("/api/media-assets/program/state?ticket={viewer}&scene=slate"),
            "studio-watcher",
            null.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // A broadcast form keeps the studio and cannot invent an on-air scene.
    let (_, live) = call("GET", "/api/live_streams", "studio-producer", null.clone()).await;
    let mut form = live["broadcast"].clone();
    form["label"] = "Launch day".into();
    form["studio"] = serde_json::to_value(Studio::default()).unwrap();
    let (status, saved) = call("POST", "/api/live_streams/control", "studio-producer", form).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["studio"]["program_scene_id"], "corner-diagram");
    assert!(
        saved["studio"]["scenes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "corner-diagram")
    );
    assert_eq!(saved["layout"], "studio");
    let saved_presentation = contract::read_presentation(&state).await.unwrap();
    assert!(
        saved_presentation.broadcast.studio.wants_diagram(),
        "the snapshot carries diagram inputs"
    );
}

/// The station-side cost of telemetry sources: the programme snapshot
/// (4 Hz) with and without diagram inputs. Run with `--ignored --nocapture`.
#[tokio::test]
#[ignore = "measurement"]
async fn measure_programme_snapshot_cost() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let app = crate::recording_export::tests::export_state(&root.0, true).await;
    {
        let mut rows = app.recent_telemetry_cache.lock().unwrap();
        for i in 0..2000i64 {
            rows.push_back(crate::types::TelemetryRow::marked(
                i,
                if i % 2 == 0 {
                    "PRESSURE_TRANSDUCER_CALIBRATED".into()
                } else {
                    "VALVE_STATE".into()
                },
                "VB".into(),
                vec![Some(1.0); 7],
            ));
        }
    }
    let mut with = contract::Presentation::default();
    let mut without = contract::Presentation::default();
    for scene in &mut without.broadcast.studio.scenes {
        scene.sources.retain(|_, id| !id.starts_with("diagram:"));
    }
    with.broadcast.studio.scenes[0]
        .sources
        .insert("main".into(), "diagram:mode".into());
    for (name, p) in [("without diagram", &without), ("with diagram", &with)] {
        let start = std::time::Instant::now();
        for _ in 0..400 {
            std::hint::black_box(contract::program::telemetry_snapshot(&app, p, 2000));
        }
        let per = start.elapsed() / 400;
        println!(
            "programme snapshot {name}: {per:?} per snapshot, {:.3} % of one core at 4 Hz",
            per.as_secs_f64() * 4.0 * 100.0
        );
    }
}
