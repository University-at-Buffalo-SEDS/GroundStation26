use super::*;
#[tokio::test]
async fn live_program_uses_phase_without_projecting_3d_attitude_or_motion() {
    let app = crate::state::tests::test_app_state().await;
    *app.state.lock().unwrap() = crate::types::FlightState::Ascent;
    let presentation = Presentation::default();
    let snapshot = telemetry_snapshot(&app, &presentation, 100_000);
    assert_eq!(snapshot["phase"], "Ascent");
    assert!(snapshot.get("model_state").is_none());
    assert!(snapshot.get("attitude").is_none());
}
#[tokio::test]
async fn dashboard_resolves_channels_and_marks_stale_samples_unknown() {
    let app = crate::state::tests::test_app_state().await;
    let mut profile = Presentation::default();
    // Exercise generic configured bindings independently of stock phase profiles.
    for page in profile.broadcast.rundown.profiles.values_mut() {
        page.stats = default_stats().into_iter().map(Into::into).collect();
    }
    app.recent_telemetry_cache
        .lock()
        .unwrap()
        .push_back(crate::types::TelemetryRow {
            timestamp_ms: 100_000,
            data_type: "GPS_NAV".into(),
            sender_id: "RF".into(),
            values: vec![Some(42.0), Some(-78.0), Some(125.0)],
            over_range: 0,
            over_range_low: 0,
        });
    let fresh = telemetry_snapshot(&app, &profile, 100_500);
    assert_eq!(fresh["stats"][0]["binding"]["data_type"], "GPS_NAV");
    assert_eq!(fresh["stats"][0]["binding"]["index"], 2);
    assert_eq!(fresh["stats"][0]["value"], 125.0);
    assert_eq!(fresh["stats"][1]["value"], 42.0);
    assert!(fresh["stats"][3]["value"].is_null());
    let stale = telemetry_snapshot(&app, &profile, 106_000);
    assert!(stale["stats"][0]["value"].is_null());
    for sample in 1..=5 {
        let now = 106_000 + sample * 200;
        app.recent_telemetry_cache
            .lock()
            .unwrap()
            .push_back(crate::types::TelemetryRow {
                timestamp_ms: now as i64,
                data_type: "GPS_NAV".into(),
                sender_id: "RF".into(),
                values: vec![Some(42.0), Some(-78.0), Some(sample as f32)],
                over_range: 0,
                over_range_low: 0,
            });
        assert_eq!(
            telemetry_snapshot(&app, &profile, now)["stats"][0]["value"].as_f64(),
            Some(sample as f64)
        );
    }
}
#[tokio::test]
async fn programme_row_timestamp_boundaries_preserve_unknown_instead_of_future_age_zero() {
    let app = crate::state::tests::test_app_state().await;
    let mut presentation = Presentation::default();
    for page in presentation.broadcast.rundown.profiles.values_mut() {
        page.stats = default_stats().into_iter().map(Into::into).collect();
    }
    for (at, now, expected) in [
        (10_000, 10_000, Some(125.0)),
        (5_001, 10_000, Some(125.0)),
        (5_000, 10_000, None),
        (10_001, 10_000, None),
        (-1, 0, None),
        (i64::MAX, i64::MAX as u64, Some(125.0)),
        (i64::MAX, u64::MAX, None),
    ] {
        let mut rows = app.recent_telemetry_cache.lock().unwrap();
        rows.clear();
        rows.push_back(crate::types::TelemetryRow {
            timestamp_ms: at,
            data_type: "GPS_NAV".into(),
            sender_id: "RF".into(),
            values: vec![Some(42.0), Some(-78.0), Some(125.0)],
            over_range: 0,
            over_range_low: 0,
        });
        drop(rows);
        assert_eq!(
            telemetry_snapshot(&app, &presentation, now)["stats"][0]["value"].as_f64(),
            expected,
            "row={at}, now={now}"
        );
    }
    // A newer invalid matching row stays unknown; do not silently revive
    // an older matching row behind it or mint a replacement timestamp.
    let mut rows = app.recent_telemetry_cache.lock().unwrap();
    rows.clear();
    for at in [9_999, 10_001] {
        rows.push_back(crate::types::TelemetryRow {
            timestamp_ms: at,
            data_type: "GPS_NAV".into(),
            sender_id: "RF".into(),
            values: vec![Some(42.0), Some(-78.0), Some(125.0)],
            over_range: 0,
            over_range_low: 0,
        });
    }
    drop(rows);
    assert!(telemetry_snapshot(&app, &presentation, 10_000)["stats"][0]["value"].is_null());
}

#[test]
fn delayed_clock_is_available_to_the_first_viewer_without_live_time_fallback() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let clock = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(100_000),
        duration_ms: Some(20_000),
    };
    let mut history = std::collections::VecDeque::new();
    // The service sampler runs before any viewer joins, without a camera/API request.
    for now in (100_000..=115_000).step_by(PROGRAM_SAMPLE_MS as usize) {
        retain_program_snapshot(
            &mut history,
            now,
            serde_json::json!({"t_clock":program_t_clock(&clock, now as i64)}),
        );
    }
    let delayed = delayed_program_snapshot(&history, 102_500).unwrap();
    assert_eq!(delayed["t_clock"], "T- 00:17.50");
    assert_ne!(
        delayed["t_clock"],
        program_t_clock(&clock, 115_000).unwrap()
    );
    assert!(delayed_program_snapshot(&history, 99_999).is_none());
    assert!(delayed_program_snapshot(&history, 118_000).is_none());
}

#[test]
fn program_history_is_bounded_and_rebuffers_after_a_backward_utc_step() {
    let mut history = std::collections::VecDeque::new();
    for now in 0..200_000 {
        retain_program_snapshot(&mut history, now, serde_json::json!({"captured":now}));
    }
    assert!(history.len() <= MAX_PROGRAM_SNAPSHOTS);
    assert!(history.back().unwrap().0 - history.front().unwrap().0 <= PROGRAM_HISTORY_MS);
    retain_program_snapshot(&mut history, 100, serde_json::json!({"captured":100}));
    assert_eq!(history.len(), 1);
    assert!(delayed_program_snapshot(&history, 99).is_none());
    assert_eq!(
        delayed_program_snapshot(&history, 100).unwrap()["captured"],
        100
    );
}

#[test]
fn model_program_t_clock_follows_virtual_samples_and_holds_on_pause() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let epoch = 1_767_225_600_000;
    let minus = crate::state::launch_countdown_clock(epoch + 100_000);
    assert_eq!(
        program_t_clock(&minus, epoch + 100_833).as_deref(),
        Some("T- 00:09.17")
    );
    assert_eq!(
        program_t_clock(&minus, epoch + 100_833).as_deref(),
        Some("T- 00:09.17")
    );
    let plus = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(epoch + 110_000),
        duration_ms: None,
    };
    assert_eq!(
        program_t_clock(&plus, epoch + 110_000).as_deref(),
        Some("T+ 00:00.00")
    );
    assert_eq!(
        program_t_clock(&plus, epoch + 112_500).as_deref(),
        Some("T+ 00:02.50")
    );
}

#[test]
fn program_clock_uses_snapshot_time_and_backend_countdown_semantics() {
    use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
    let mut clock = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(100_000),
        duration_ms: Some(10_000),
    };
    assert_eq!(
        program_t_clock(&clock, 104_250).as_deref(),
        Some("T- 00:05.75")
    );
    assert_eq!(
        program_t_clock(&clock, 115_000).as_deref(),
        Some("T- 00:00.00")
    );
    clock.kind = LaunchClockKind::TPlus;
    clock.anchor_timestamp_ms = Some(110_000);
    assert_eq!(
        program_t_clock(&clock, 115_250).as_deref(),
        Some("T+ 00:05.25")
    );
    // A delayed snapshot must not use the current/live clock time.
    assert_eq!(
        program_t_clock(&clock, 125_250).as_deref(),
        Some("T+ 00:15.25")
    );
    clock.anchor_timestamp_ms = None;
    assert_eq!(program_t_clock(&clock, 125_250), None);
    clock.kind = LaunchClockKind::TMinus;
    assert_eq!(
        program_t_clock(&clock, 125_250).as_deref(),
        Some("T- 00:10.00")
    );
    assert_eq!(
        program_t_clock(&LaunchClockMsg::idle(), 125_250).as_deref(),
        Some("T- 00:10.00")
    );
    // Hours and days extend the lead field instead of wrapping minutes.
    clock.kind = LaunchClockKind::TPlus;
    clock.anchor_timestamp_ms = Some(0);
    assert_eq!(
        program_t_clock(&clock, 3_723_456).as_deref(),
        Some("T+ 1:02:03.46")
    );
    assert_eq!(
        program_t_clock(&clock, 93_784_000).as_deref(),
        Some("T+ 1:02:03:04.00")
    );
    assert_eq!(
        program_t_clock(&clock, i64::MAX).as_deref(),
        Some("T+ 106751991167:07:12:55.81")
    );
    clock.anchor_timestamp_ms = Some(i64::MAX);
    assert_eq!(
        program_t_clock(&clock, i64::MIN).as_deref(),
        Some("T+ 00:00.00")
    );
}
#[test]
fn playlist_uris_are_scoped() {
    let p = rewrite_playlist("#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\nseg1.mp4\n", "abc").unwrap();
    assert!(p.contains("init.mp4?ticket=abc\""));
    assert!(p.contains("seg1.mp4?ticket=abc"));
}
#[test]
fn playlist_cannot_escape_proxy() {
    for p in [
        "../secret",
        "https://evil/x.mp4",
        "#EXT-X-MAP:URI=\"/secret.mp4\"",
    ] {
        assert!(rewrite_playlist(p, "abc").is_err());
    }
}
#[test]
fn relay_sessions_are_preserved_without_arbitrary_query_forwarding() {
    assert!(
        rewrite_playlist("video1_stream.m3u8?session=abc-123", "cap")
            .unwrap()
            .contains("?session=abc-123&ticket=cap")
    );
    assert!(rewrite_playlist("x.mp4?session=abc&redirect=evil", "cap").is_err());
}
#[test]
fn future_segments_are_withheld() {
    let src = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\n#EXTINF:1,\nold.mp4\n#EXTINF:1,\nfuture.mp4\n";
    let cutoff = 1767225601000;
    let (p, entries) = delayed_playlist(src, cutoff).unwrap();
    assert!(p.contains("old.mp4"));
    assert!(!p.contains("future.mp4"));
    assert_eq!(entries[1].1, cutoff + 1000);
}
#[test]
fn missing_clock_fails_closed() {
    assert!(delayed_playlist("#EXTM3U\n#EXTINF:1,\nseg.mp4\n", u64::MAX).is_err());
}
#[test]
fn trailing_date_anchor_is_back_propagated() {
    let src = "#EXTM3U\n#EXTINF:1,\na.mp4?cookieCheck=1&session=abc\n#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:01Z\n#EXTINF:1,\nb.mp4?session=abc\n";
    let (p, _) = delayed_playlist(src, 1767225601000).unwrap();
    assert!(p.contains("2026-01-01T00:00:00Z"));
    assert!(p.contains("a.mp4"));
    assert!(!p.contains("b.mp4"));
}

/// The stream's audio follows the listener's voice moderation: a deafened
/// account gets commentary but no crew audio (`voice`, "Moderation").
#[tokio::test]
async fn program_audio_withholds_crew_audio_from_a_deafened_account() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let app = crate::contract_fixtures::station(&root.0).await;
    let hub = Arc::new(crate::voice::VoiceHub::default());
    // The voice relay the stream follows (kept for the whole test).
    let voice = crate::voice::routes(app.clone(), hub.clone()).with_state(app.clone());
    hub.load_for_test().await;
    let mut state = media_state(app, String::new(), hub.clone());
    state.models = root.0.join("models");
    std::fs::create_dir_all(&state.models).unwrap();
    let mut presentation = serde_json::to_value(Presentation::default()).unwrap();
    presentation["broadcast"]["comms_audio_enabled"] = true.into();
    presentation["broadcast"]["commentary_audio_enabled"] = true.into();
    std::fs::write(
        state.models.join("_presentation.json"),
        serde_json::to_vec(&presentation).unwrap(),
    )
    .unwrap();
    hub.set_mix(true, true).await;
    let delay = presentation["broadcast"]["delay_seconds"].as_u64().unwrap();
    let age = Duration::from_millis(delay * 1000 + 2600);
    hub.push_aged_frame(7, false, age).await;
    hub.push_aged_frame(9, true, age).await;
    let routes = routes().with_state(Arc::new(state));
    let ids = |user: &'static str| {
        let routes = routes.clone();
        async move {
            let (status, body) = crate::contract_fixtures::call(
                routes,
                "GET",
                "/api/media-assets/program/audio?after=0",
                Some(user),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let ids: Vec<u64> = body["frames"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["id"].as_u64().unwrap())
                .collect();
            ids
        }
    };
    assert_eq!(ids("viewer").await, vec![7, 9]);
    let (status, _) = crate::contract_fixtures::call(
        voice.clone(),
        "POST",
        "/api/voice/moderation",
        Some("administrator"),
        Some(serde_json::json!({"action":"deafen","user":"viewer"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids("viewer").await, vec![9], "deafened: commentary only");
    assert_eq!(ids("administrator").await, vec![7, 9]);
    drop(voice);
}

/// A station with stream audio on and a voice relay, plus a stream master
/// (`producer`) and audit rows captured.
async fn audio_station(
    root: &std::path::Path,
) -> (
    Arc<MediaState>,
    Arc<crate::voice::VoiceHub>,
    axum::Router,
    tokio::sync::mpsc::Receiver<crate::telemetry_db::DbQueueItem>,
) {
    let mut app = crate::contract_fixtures::station(root).await;
    let (queue_tx, queue) = tokio::sync::mpsc::channel(16);
    Arc::get_mut(&mut app).unwrap().db_queue_tx = queue_tx;
    let mut users: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("auth.json")).unwrap()).unwrap();
    users["users"].as_array_mut().unwrap().push(serde_json::json!({"username":"producer","roles":["stream_master"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}));
    std::fs::write(root.join("auth.json"), users.to_string()).unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'producer','session',1,0,0,9999999999999)").bind(crate::auth::session_row_key("producer-token")).execute(&app.auth_db).await.unwrap();
    let hub = Arc::new(crate::voice::VoiceHub::default());
    let voice = crate::voice::routes(app.clone(), hub.clone()).with_state(app.clone());
    hub.load_for_test().await;
    let mut state = media_state(app, String::new(), hub.clone());
    state.models = root.join("models");
    std::fs::create_dir_all(&state.models).unwrap();
    let mut presentation = serde_json::to_value(Presentation::default()).unwrap();
    presentation["broadcast"]["comms_audio_enabled"] = true.into();
    presentation["broadcast"]["commentary_audio_enabled"] = true.into();
    std::fs::write(
        state.models.join("_presentation.json"),
        serde_json::to_vec(&presentation).unwrap(),
    )
    .unwrap();
    hub.set_mix(true, true).await;
    (Arc::new(state), hub, voice, queue)
}

async fn released(routes: &axum::Router, user: &str) -> serde_json::Value {
    let (status, body) = crate::contract_fixtures::call(
        routes.clone(),
        "GET",
        "/api/media-assets/program/audio?after=0",
        Some(user),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn first_sample(frame: &serde_json::Value) -> i16 {
    use base64::Engine;
    let pcm = base64::engine::general_purpose::STANDARD
        .decode(frame["pcm"].as_str().unwrap())
        .unwrap();
    i16::from_le_bytes([pcm[0], pcm[1]])
}

/// The stream manager sets each voice mix's level in the programme: saved,
/// audited, bounded, applied to the released audio (never clipped).
#[tokio::test]
async fn a_stream_manager_sets_the_voice_levels_in_the_stream_mix() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let (state, hub, _voice, mut queue) = audio_station(&root.0).await;
    let routes = routes().with_state(state.clone());
    let current = super::super::read_presentation(&state)
        .await
        .unwrap()
        .broadcast;
    let mut request = serde_json::to_value(&current).unwrap();
    let headers = |user: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {user}-token").parse().unwrap(),
        );
        headers
    };
    // Out of range: refused, nothing saved.
    request["comms_audio_gain_db"] = 13.0.into();
    let refused = super::super::control_broadcast(
        axum::extract::State(state.clone()),
        headers("producer"),
        axum::Json(serde_json::from_value(request.clone()).unwrap()),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    request["comms_audio_gain_db"] = (-6.0206).into();
    request["commentary_audio_gain_db"] = 6.0206.into();
    let _saved = super::super::control_broadcast(
        axum::extract::State(state.clone()),
        headers("producer"),
        axum::Json(serde_json::from_value(request).unwrap()),
    )
    .await
    .unwrap();
    let saved = serde_json::to_value(
        super::super::read_presentation(&state)
            .await
            .unwrap()
            .broadcast,
    )
    .unwrap();
    assert!((saved["comms_audio_gain_db"].as_f64().unwrap() + 6.0206).abs() < 1e-4);
    let mut rows = Vec::new();
    while let Ok(Some(item)) = tokio::time::timeout(Duration::from_millis(500), queue.recv()).await
    {
        if let crate::telemetry_db::DbQueueItem::Write(crate::telemetry_db::DbWrite::Message {
            message,
            ..
        }) = item
        {
            rows.push(message);
        }
    }
    assert!(
        rows.iter().any(|r| r.starts_with(
            "Stream audio: producer set the voice chat level in the stream to -6.0206 dB"
        )),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.contains("commentary level")),
        "{rows:?}"
    );
    // Applied as the audio is released: each sample of these frames is 257.
    // Per-speaker levelling (voice::normalize) runs before this stage, as a
    // frame enters the buffer; it is off here so the mix gain is measured
    // alone.
    crate::station_parameters::set_for_test(crate::station_parameters::STREAM_VOICE_LEVELLING, 0.0);
    let age = Duration::from_millis(saved["delay_seconds"].as_u64().unwrap() * 1000 + 2600);
    hub.push_aged_frame(7, false, age).await;
    hub.push_aged_frame(9, true, age).await;
    let batch = released(&routes, "viewer").await;
    let frames = batch["frames"].as_array().unwrap();
    assert_eq!(first_sample(&frames[0]), 129, "voice chat at -6 dB");
    assert_eq!(first_sample(&frames[1]), 514, "commentary at +6 dB");
    crate::station_parameters::reset_for_test();
}

/// "Deafen the stream" reaches the programme audio endpoint for every
/// listener, administrators included.
#[tokio::test]
async fn a_deafened_stream_carries_no_crew_audio_even_for_an_administrator() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let (state, hub, voice, _queue) = audio_station(&root.0).await;
    let routes = routes().with_state(state.clone());
    let age = Duration::from_millis(10 * 1000 + 2600);
    hub.push_aged_frame(7, false, age).await;
    hub.push_aged_frame(9, true, age).await;
    let (status, _) = crate::contract_fixtures::call(
        voice.clone(),
        "POST",
        "/api/voice/stream-deafen",
        Some("administrator"),
        Some(serde_json::json!({"deafened":true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    hub.push_aged_frame(8, false, age).await;
    for user in ["administrator", "viewer"] {
        let batch = released(&routes, user).await;
        let ids: Vec<u64> = batch["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![9], "{user}: commentary only");
        assert!(batch["stream_deafened"]["message"].is_string());
    }
    drop(voice);
}
