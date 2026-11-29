use super::*;
#[test]
fn stop_ack_requires_original_generation_and_never_clears_local_uncertainty() {
    let original = "11111111111111111111111111111111";
    let mut reply = Heartbeat {
        selected: false,
        jobs: Vec::new(),
        generation: Some("22222222222222222222222222222222".into()),
        stopped_generation: Some(original.into()),
        cleanup_complete: true,
    };
    assert!(stop_acknowledges(original, &reply));
    assert!(!stop_acknowledges(
        "33333333333333333333333333333333",
        &reply
    ));
    reply.cleanup_complete = false;
    assert!(!stop_acknowledges(original, &reply));
    reply.cleanup_complete = true;
    reply.generation = Some(original.into());
    assert!(!stop_acknowledges(original, &reply));
    let combined = with_proxy_completion(
        JobOutcome::CleanupUncertain(CleanupUncertain::RemoteCompletion),
        Err(CleanupUncertain::ProxyTimeout),
    );
    assert!(matches!(
        combined,
        JobOutcome::CleanupUncertain(CleanupUncertain::ProxyTimeout)
    ));
    let preserved = with_proxy_completion(
        JobOutcome::CleanupUncertain(CleanupUncertain::EncoderTimeout),
        Err(CleanupUncertain::ProxyTimeout),
    );
    assert!(matches!(
        preserved,
        JobOutcome::CleanupUncertain(CleanupUncertain::EncoderTimeout)
    ));
    let mut report = StopReport::default();
    report.add_uncertainty(CleanupUncertain::ProxyTimeout);
    report.add_uncertainty(CleanupUncertain::RemoteCompletion);
    assert!(matches!(
        report.uncertain,
        Some(CleanupUncertain::ProxyTimeout)
    ));
    let mut report = StopReport::default();
    report.add_uncertainty(CleanupUncertain::RemoteCompletion);
    report.add_uncertainty(CleanupUncertain::EncoderTimeout);
    assert!(matches!(
        report.uncertain,
        Some(CleanupUncertain::EncoderTimeout)
    ));
}
#[tokio::test]
#[ignore = "manual synthetic MediaMTX/backend roundtrip; loopback fixture only"]
async fn native_worker_roundtrip() {
    let origin = std::env::var("GS_MEDIA_TEST_ORIGIN")
        .unwrap_or_else(|_| "http://127.0.0.1:19090".into());
    let url = Url::parse(&origin).unwrap();
    assert!(
        url.host_str()
            .is_some_and(|h| h == "127.0.0.1" || h == "localhost")
    );
    let mut session = connect(
        origin,
        "producer".into(),
        "fixture-only-password".into(),
        false,
    )
    .await
    .unwrap();
    let report = test(&mut session, "Synthetic encoding worker".into())
        .await
        .unwrap();
    assert_eq!(
        report["passed"], true,
        "Compute/network qualification failed: {report}"
    );
    let _ = heartbeat(&session, true).await.unwrap();
    let response = session
        .client
        .post(endpoint(&session.base, "/api/video/transcode/hosts").unwrap())
        .bearer_auth(&session.token)
        .json(&serde_json::json!({"host_id":session.host}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    // Exercise the old helper's video-only MPEG-TS upload against the same
    // station route before starting current Matroska jobs.
    let mut legacy_job = heartbeat(&session, true)
        .await
        .unwrap()
        .jobs
        .into_iter()
        .find(|j| j.id == "front")
        .unwrap();
    // Isolate this qualification stream so retained HLS segments cannot
    // mix its synthetic resolution with current camera outputs.
    legacy_job.output = format!(
        "{}/compatibility",
        legacy_job.output.rsplit_once('/').unwrap().0
    );
    let receiver =
        Url::parse(&std::env::var("GS_VIDEO_API_URL").expect("loopback fixture receiver URL"))
            .unwrap();
    assert_eq!(receiver.host_str(), Some("127.0.0.1"));
    let mut legacy = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=30",
            "-t",
            "6",
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let legacy_output = legacy.stdout.take().unwrap();
    let legacy_session = session.clone();
    let upload = tokio::spawn(async move {
        legacy_session
            .upload_client
            .post(endpoint(&legacy_session.base, &legacy_job.output).unwrap())
            .bearer_auth(&legacy_session.token)
            .header("Content-Type", "video/mp2t")
            // Legacy container compatibility still carries the genuine
            // original assigned generation; it is not an unfenced helper.
            .header(
                "X-Station-Transcode-Generation",
                legacy_job
                    .generation
                    .as_deref()
                    .expect("original assigned job generation"),
            )
            .body(reqwest::Body::wrap_stream(
                tokio_util::io::ReaderStream::new(legacy_output),
            ))
            .send()
            .await
            .unwrap()
    });
    let legacy_start = Instant::now();
    let mut legacy_ready = None;
    while !upload.is_finished() {
        let _ = heartbeat(&session, true).await.unwrap();
        let response = session
            .client
            .get(
                receiver
                    .join("/v3/paths/get/transcoded-compatibility")
                    .unwrap(),
            )
            .basic_auth(
                "groundstation",
                Some(std::env::var("GS_VIDEO_PASSWORD").unwrap()),
            )
            .send()
            .await
            .unwrap();
        if legacy_ready.is_none()
            && response.status().is_success()
            && json::<serde_json::Value>(response).await.unwrap()["ready"] == true
        {
            legacy_ready = Some(legacy_start.elapsed().as_millis());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(upload.await.unwrap().status().is_success());
    assert!(legacy.wait().await.unwrap().success());
    assert!(
        legacy_ready.is_some(),
        "Legacy MPEG-TS never reached the station receiver"
    );
    println!("LEGACY_VIDEO_TS_AVAILABLE_MS={}", legacy_ready.unwrap());
    let mut jobs = Vec::new();
    let start = Instant::now();
    let mut last_heartbeat = Instant::now() - Duration::from_secs(5);
    let mut encoded = false;
    while start.elapsed() < Duration::from_secs(45) {
        if let Some(index) = jobs
            .iter()
            .position(|job: &JoinHandle<Result<()>>| job.is_finished())
        {
            let result = jobs.swap_remove(index).await;
            panic!("Native encoding job stopped: {result:?}");
        }
        if last_heartbeat.elapsed() > Duration::from_secs(3) {
            let reply = heartbeat(&session, true).await.unwrap();
            if jobs.is_empty() {
                for job in reply.jobs {
                    jobs.push(tokio::spawn(transcode(session.clone(), job)));
                }
            }
            last_heartbeat = Instant::now();
        }
        let state: serde_json::Value = json(
            session
                .client
                .get(endpoint(&session.base, "/api/live_streams").unwrap())
                .bearer_auth(&session.token)
                .send()
                .await
                .unwrap(),
        )
        .await
        .unwrap();
        if state["streams"].as_array().is_some_and(|s| {
            s.iter()
                .any(|v| v["url"].as_str().is_some_and(|u| u.contains("transcoded-")))
        }) {
            encoded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(encoded, "Encoded feed never became available");
    println!(
        "MATROSKA_AUDIO_VIDEO_AVAILABLE_MS={}",
        start.elapsed().as_millis()
    );
    // Keep the worker alive so a concurrent browser regression can use its feed.
    let hold = std::env::var("GS_TRANSCODE_TEST_HOLD_SECONDS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    for _ in 0..hold {
        if let Some(index) = jobs.iter().position(|job| job.is_finished()) {
            panic!(
                "Native encoding job stopped during playback: {:?}",
                jobs.swap_remove(index).await
            );
        }
        let _ = heartbeat(&session, true).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let _ = heartbeat(&session, false).await.unwrap();
    for job in jobs {
        job.abort();
        let _ = job.await;
    }
    session.local.settle().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let state: serde_json::Value = json(
        session
            .client
            .get(endpoint(&session.base, "/api/live_streams").unwrap())
            .bearer_auth(&session.token)
            .send()
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        state["streams"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| !v["url"].as_str().unwrap().contains("transcoded-")),
        "Disconnect did not restore original feeds"
    );
    println!(
        "PASS native login, compute/network qualification, remote H264/AAC encode, copy remux and disconnect fallback: {report}"
    );
}
#[test]
fn input_urls_cannot_export_station_authorization() {
    let base = Url::parse("https://station.local/api/video/input/front/index.m3u8").unwrap();
    assert!(endpoint(&base, "segment.mp4?session=sample").is_ok());
    assert!(endpoint(&base, "https://elsewhere.invalid/segment.mp4").is_err());
    assert!(endpoint(&base, "//elsewhere.invalid/segment.mp4").is_err());
}
fn fixture_proxy() -> HlsProxy {
    HlsProxy {
        session: NetworkSession {
            client: reqwest::Client::new(),
            base: Url::parse("http://127.0.0.1:19090").unwrap(),
            token: "secret-token".into(),
        },
        prefix: "/api/video/transcode/input/front/".into(),
        origin: "http://127.0.0.1:12345".into(),
        capability: "private-capability".into(),
        cancelled: CancellationToken::new(),
        requests: Arc::new(tokio::sync::Semaphore::new(8)),
    }
}
#[test]
fn hls_proxy_preserves_alternate_audio_and_initialization() {
    let proxy = fixture_proxy();
    let base = proxy
        .session
        .base
        .join("/api/video/transcode/input/front/index.m3u8")
        .unwrap();
    let master = proxy.rewrite(&base, "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",URI=\"audio/index.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"audio\"\nvideo.m3u8\n").unwrap();
    assert!(master.contains(
        "TYPE=AUDIO,GROUP-ID=\"audio\",URI=\"http://127.0.0.1:12345/private-capability/"
    ));
    assert!(master.contains("/index.m3u8\""));
    assert!(master.contains("/video.m3u8\n"));
    assert!(!master.contains("secret-token"));
    let media = proxy
        .rewrite(
            &base,
            "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?ticket=sample\"\n#EXTINF:1,\na.m4s\n",
        )
        .unwrap();
    assert!(media.contains("/init.mp4\""));
    assert!(media.contains("/a.m4s\n"));
}
#[test]
fn hls_proxy_rejects_off_station_and_other_camera_addresses() {
    let proxy = fixture_proxy();
    let base = proxy
        .session
        .base
        .join("/api/video/transcode/input/front/index.m3u8")
        .unwrap();
    for path in [
        "https://elsewhere.invalid/a.m3u8",
        "//elsewhere.invalid/a.m3u8",
        "../side/a.m3u8",
        "/api/video/password",
        "file:///etc/passwd",
    ] {
        assert!(
            proxy.rewrite(&base, &format!("#EXTM3U\n{path}\n")).is_err(),
            "{path}"
        );
        assert!(
            proxy
                .rewrite(
                    &base,
                    &format!("#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"{path}\"\n")
                )
                .is_err()
        );
    }
    assert!(
        proxy
            .rewrite(&base, "#EXTM3U\n#EXT-X-MAP:URI=init.mp4\n")
            .is_err()
    );
}
#[tokio::test]
async fn hls_proxy_authenticates_upstream_and_closes_with_job() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let app = axum::Router::new().fallback(axum::routing::get(
        move |headers: axum::http::HeaderMap| {
            let calls = observed.clone();
            async move {
                assert_eq!(headers.get("authorization").unwrap(), "Bearer secret-token");
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio.m3u8\"\nvideo.m3u8\n"
            }
        },
    ));
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let network = fixture_proxy().session;
    let session = Session {
        upload_client: network.client.clone(),
        client: network.client,
        base: Url::parse(&format!("http://{address}")).unwrap(),
        token: network.token,
        host: None,
        generation: None,
        local: Arc::new(LocalScope::default()),
        shutdown: CancellationToken::new(),
    };
    let (guard, input) = proxy(session, "/api/video/transcode/input/front/index.m3u8")
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let response = client.get(&input).send().await.unwrap();
    assert!(response.status().is_success());
    let body = response.text().await.unwrap();
    assert!(body.contains("/audio.m3u8\""));
    assert!(body.contains("/video.m3u8\n"));
    assert!(!body.contains("secret-token"));
    let mut invalid = Url::parse(&input).unwrap();
    invalid.set_path("/wrong-capability/target/index.m3u8");
    assert_eq!(
        client.get(invalid).send().await.unwrap().status(),
        reqwest::StatusCode::BAD_GATEWAY
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    guard.close().await.unwrap();
    tokio::task::yield_now().await;
    assert!(
        client
            .get(input)
            .send()
            .await
            .map_or(true, |r| !r.status().is_success())
    );
    upstream.abort();
}
#[test]
fn certificate_override_is_local_only() {
    assert!(local_host(&Url::parse("https://192.168.1.2").unwrap()));
    assert!(local_host(&Url::parse("https://station.local").unwrap()));
    assert!(!local_host(&Url::parse("https://example.com").unwrap()));
}
