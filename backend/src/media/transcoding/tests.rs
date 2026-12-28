use super::*;
#[test]
fn qualification_requires_compute_and_both_network_directions() {
    assert_eq!(qualification(1000, 30_000_000, 30_000_000), 2);
    assert_eq!(qualification(3000, 100_000_000, 100_000_000), 0);
    assert_eq!(qualification(1000, 1_000_000, 30_000_000), 0);
    assert_eq!(qualification(1000, 30_000_000, 1_000_000), 0);
    assert_eq!(qualification(0, 30_000_000, 30_000_000), 0);
}
#[tokio::test]
async fn worker_selection_requires_actual_network_test_offer_and_live_lease() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let dir = TestDirectory::new();
    let app = export_state(&dir.0, true).await;
    std::fs::write(dir.0.join("auth.json"),serde_json::json!({"users":[{"username":"manager","roles":["stream_master"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},{"username":"publisher","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"camera_publish":true}}]}).to_string()).unwrap();
    for name in ["manager", "publisher"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)").bind(crate::auth::session_row_key(&format!("worker-{name}"))).bind(name).execute(&app.auth_db).await.unwrap();
    }
    let state = Arc::new(MediaState {
        app,
        client: reqwest::Client::new(),
        api_url: String::new(),
        webrtc_url: String::new(),
        hls_url: String::new(),
        relay_password: "fixture-only".into(),
        model_write: Mutex::new(()),
        models: dir.0.clone(),
        recordings: dir.0.clone(),
        voice: Arc::new(crate::voice::VoiceHub::default()),
        presentation_write: Mutex::new(()),
        replays: Mutex::default(),
        preview_sessions: Mutex::new(Vec::new()),
        recorded_vehicle_cache: Mutex::default(),
        tickets: Mutex::new(Vec::new()),
        hls_segments: Mutex::new(std::collections::HashMap::new()),
        program_history: Mutex::new(std::collections::VecDeque::new()),
        program_trajectory: Default::default(),
        publishers: Mutex::new(Vec::new()),
        cameras: Default::default(),
        publish_offer: Mutex::new(()),
        transcoding: Mutex::default(),
    });
    let headers = |name: &str| {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer worker-{name}").parse().unwrap(),
        );
        h
    };
    assert_eq!(
        begin(
            State(state.clone()),
            headers("publisher"),
            Json(Name {
                name: "Forbidden".into()
            })
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::FORBIDDEN
    );
    let response = begin(
        State(state.clone()),
        headers("manager"),
        Json(Name {
            name: "Worker".into(),
        }),
    )
    .await
    .unwrap();
    let id = response.0["id"].as_str().unwrap().to_owned();
    let report = complete(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Report {
            encoding_ms: 1000,
            download_bps: 30_000_000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        report.0["passed"], false,
        "claimed rates cannot replace the actual network test"
    );
    assert_eq!(
        select(
            State(state.clone()),
            headers("manager"),
            Json(Selection {
                host_id: Some(id.clone())
            })
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::CONFLICT
    );
    download(State(state.clone()), Path(id.clone()), headers("manager"))
        .await
        .unwrap();
    let request = Request::new(axum::body::Body::from(vec![0u8; TEST_BYTES]));
    upload(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        request,
    )
    .await
    .unwrap();
    let weak = complete(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Report {
            encoding_ms: 1000,
            download_bps: 1_000_000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(weak.0["passed"], false);
    let good = complete(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Report {
            encoding_ms: 1000,
            download_bps: 30_000_000,
        }),
    )
    .await
    .unwrap();
    assert_eq!(good.0["passed"], true);
    assert!(
        select(
            State(state.clone()),
            headers("manager"),
            Json(Selection {
                host_id: Some(id.clone())
            })
        )
        .await
        .is_err(),
        "qualification does not automatically offer the host"
    );
    let _ = heartbeat(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Offer {
            offered: true,
            generation: None,
        }),
    )
    .await
    .unwrap();
    let _ = select(
        State(state.clone()),
        headers("manager"),
        Json(Selection {
            host_id: Some(id.clone()),
        }),
    )
    .await
    .unwrap();
    // This portable fixture has no MediaMTX API service. Keep host
    // generation controls unselected through the real manager route;
    // selected/live generation uploads are tested by the actual HTTP harness.
    let _ = select(
        State(state.clone()),
        headers("manager"),
        Json(Selection { host_id: None }),
    )
    .await
    .unwrap();
    // Actual authenticated route admission: close a fenced generation,
    // reject a late upload before spawning, then explicitly reoffer.
    let generation = state.transcoding.lock().await.hosts[0].generation.clone();
    let _ = heartbeat(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Offer {
            offered: true,
            generation: Some(generation.clone()),
        }),
    )
    .await
    .unwrap();
    let stopped = heartbeat(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Offer {
            offered: false,
            generation: Some(generation.clone()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(stopped.0["cleanup_complete"], true);
    assert_eq!(stopped.0["stopped_generation"], generation);
    let next = stopped.0["generation"].as_str().unwrap().to_owned();
    assert_ne!(next, generation);
    let mut stale_headers = headers("manager");
    stale_headers.insert(
        "X-Station-Transcode-Generation",
        generation.parse().unwrap(),
    );
    assert_eq!(
        output(
            State(state.clone()),
            Path((id.clone(), "front".into())),
            stale_headers,
            Request::new(axum::body::Body::empty())
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::CONFLICT
    );
    assert!(
        state.transcoding.lock().await.uploads.is_empty(),
        "late upload was rejected before reservation/spawn"
    );
    let _ = heartbeat(
        State(state.clone()),
        Path(id.clone()),
        headers("manager"),
        Json(Offer {
            offered: true,
            generation: Some(next.clone()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        heartbeat(
            State(state.clone()),
            Path(id.clone()),
            headers("manager"),
            Json(Offer {
                offered: false,
                generation: Some(generation)
            })
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::CONFLICT,
        "old close cannot stop the new offered generation"
    );
    // Retain an actual completion observer whose owner vanished without a
    // reap acknowledgement. Unknown must never be transformed into clean.
    let (cancelled, _revoked) = watch::channel(false);
    let (finished, completion) = watch::channel(UploadCompletion::Pending);
    let unknown = CompletionGuard(finished);
    state.transcoding.lock().await.uploads.insert(
        "unknown-owner".into(),
        ActiveUpload {
            host: id.clone(),
            generation: next.clone(),
            camera: "front".into(),
            cancelled,
            completion,
        },
    );
    drop(unknown);
    assert_eq!(
        heartbeat(
            State(state.clone()),
            Path(id.clone()),
            headers("manager"),
            Json(Offer {
                offered: false,
                generation: Some(next.clone())
            })
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        heartbeat(
            State(state.clone()),
            Path(id.clone()),
            headers("manager"),
            Json(Offer {
                offered: true,
                generation: Some(next)
            })
        )
        .await
        .unwrap_err()
        .status(),
        StatusCode::CONFLICT
    );
    state.transcoding.lock().await.hosts[0].last_seen =
        Instant::now() - LEASE - Duration::from_secs(1);
    let chosen = choose(
        &state,
        vec![
            StreamInfo {
                id: "front".into(),
                name: "Pad".into(),
                live: true,
                running: true,
            },
            StreamInfo {
                id: "transcoded-front".into(),
                name: "Pad".into(),
                live: true,
                running: true,
            },
        ],
    )
    .await;
    assert_eq!(chosen.len(), 1);
    assert_eq!(
        chosen[0].id, "front",
        "expired workers fall back to the original source"
    );
}
#[test]
#[cfg(any(unix, windows))]
fn natural_completion_requires_successful_process_exit() {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    let successful = std::process::ExitStatus::from_raw(0);
    #[cfg(unix)]
    let failed = std::process::ExitStatus::from_raw(256);
    #[cfg(windows)]
    let failed = std::process::ExitStatus::from_raw(1);
    assert_eq!(
        natural_remux_completion(successful),
        Ok(StatusCode::NO_CONTENT)
    );
    assert_eq!(natural_remux_completion(failed), Err("video_remux_failed"));
    #[cfg(unix)]
    assert_eq!(
        natural_remux_completion(std::process::ExitStatus::from_raw(9)),
        Err("video_remux_failed")
    );
}
