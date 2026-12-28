//! "Deafen the stream" (`stream_cut`, docs/backend/crew-voice.md): an
//! administrator cuts crew and radio audio out of the programme for every
//! listener and out of replay bundles; it is audited, survives a restart and
//! fails closed.
use super::*;

struct Station {
    _root: crate::recording_export::tests::TestDirectory,
    app: Arc<AppState>,
    queue: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<crate::telemetry_db::DbQueueItem>>,
    address: std::net::SocketAddr,
    state: Arc<VoiceState>,
}

/// `boss` administers; `caster` manages the stream; `crew` talks.
async fn station() -> Station {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let mut app = export_state(&root.0, true).await;
    let (queue_tx, queue) = tokio::sync::mpsc::channel(16);
    Arc::get_mut(&mut app).unwrap().db_queue_tx = queue_tx;
    let user = |name: &str, roles: Vec<&str>| serde_json::json!({"username":name,"roles":roles,"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"voice_transmit":true}});
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"anonymous":{"view_data":true},"users":[user("boss",vec!["admin"]),user("caster",vec!["stream_master"]),user("crew",vec![])]}).to_string(),
    )
    .unwrap();
    for name in ["boss", "caster", "crew"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(format!("{name}-token")).bind(name).execute(&app.auth_db).await.unwrap();
    }
    let (address, state) = serve(&app).await;
    Station {
        _root: root,
        app,
        queue: tokio::sync::Mutex::new(queue),
        address,
        state,
    }
}

async fn serve(app: &Arc<AppState>) -> (std::net::SocketAddr, Arc<VoiceState>) {
    let hub = Arc::new(VoiceHub::default());
    hub.set_mix(true, true).await;
    let state = Arc::new(VoiceState::new(app.clone(), hub, floor::Limits::default()));
    state.moderation.lock().unwrap().clock = moderation::Clock::Host;
    let router = router(state.clone()).with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, state)
}

impl Station {
    async fn deafen(&self, as_user: Option<&str>, deafened: bool) -> (u16, serde_json::Value) {
        let mut request = reqwest::Client::new()
            .post(format!("http://{}/api/voice/stream-deafen", self.address))
            .json(&serde_json::json!({ "deafened": deafened }));
        if let Some(user) = as_user {
            request = request.bearer_auth(format!("{user}-token"));
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or_default())
    }
    async fn status(&self, user: &str) -> serde_json::Value {
        reqwest::Client::new()
            .get(format!("http://{}/api/voice/stream-deafen", self.address))
            .bearer_auth(format!("{user}-token"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    /// The next audit row within two seconds.
    async fn audit_row(&self) -> Option<String> {
        let mut queue = self.queue.lock().await;
        loop {
            match tokio::time::timeout(Duration::from_secs(2), queue.recv()).await {
                Ok(Some(crate::telemetry_db::DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::Message { message, .. },
                ))) => return Some(message),
                Ok(Some(_)) => {}
                _ => return None,
            }
        }
    }
    /// Speaker ids in a released batch.
    async fn released(&self) -> (Vec<u64>, serde_json::Value) {
        let batch = self
            .state
            .hub
            .audience_batch(0, 3, true, Default::default())
            .await;
        let ids = batch["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_u64().unwrap())
            .collect();
        (ids, batch)
    }
}

/// Old enough for the three-second delay.
const RELEASED: Duration = Duration::from_millis(5_600);

#[tokio::test]
async fn a_deafened_stream_carries_commentary_only_for_every_listener() {
    let s = station().await;
    let hub = &s.state.hub;
    hub.push_aged_frame(7, false, RELEASED).await;
    hub.push_aged_frame(9, true, RELEASED).await;
    assert_eq!(s.released().await.0, vec![7, 9]);
    assert_eq!(s.deafen(Some("boss"), true).await.0, 200);
    // What was said just before is gone from the delay buffer, new crew and
    // radio audio does not enter it, and no listener gets crew audio.
    hub.push_aged_frame(8, false, RELEASED).await;
    hub.push_aged_frame(RADIO_SPEAKER, false, RELEASED).await;
    hub.push_aged_frame(10, true, RELEASED).await;
    let (ids, batch) = s.released().await;
    assert_eq!(ids, vec![9, 10], "commentary only");
    assert_eq!(batch["stream_deafened"]["message"], stream_cut::CUT_TEXT);
    assert!(
        hub.history.lock().await.frames.iter().all(|f| f.commentary),
        "no crew audio is kept while deafened"
    );
    // A crew frame that reached the buffer anyway (a capture racing the
    // cut) is still not released.
    {
        let mut history = hub.history.lock().await;
        history.next += 1;
        let sequence = history.next;
        history.frames.push_back(AudioFrame {
            sequence,
            speaker: 12,
            created: std::time::Instant::now() - RELEASED,
            pcm: vec![1; FRAME_BYTES],
            commentary: false,
        });
    }
    assert_eq!(s.released().await.0, vec![9, 10], "withheld at release too");
    hub.history.lock().await.frames.retain(|f| f.speaker != 12);
    assert_eq!(s.deafen(Some("boss"), false).await.0, 200);
    hub.push_aged_frame(11, false, RELEASED).await;
    let (ids, batch) = s.released().await;
    assert_eq!(ids, vec![9, 10, 11], "crew audio is back");
    assert!(batch.get("stream_deafened").is_none());
}

#[tokio::test]
async fn only_an_administrator_deafens_the_stream_and_each_toggle_is_audited() {
    let s = station().await;
    assert_eq!(s.deafen(None, true).await.0, 401);
    assert_eq!(s.deafen(Some("caster"), true).await.0, 403);
    let refusal = s.audit_row().await.unwrap();
    assert!(
        refusal.contains("caster is not an administrator"),
        "{refusal}"
    );
    assert!(!s.state.hub.crew_cut().await);
    let (status, body) = s.deafen(Some("boss"), true).await;
    assert_eq!(status, 200);
    assert_eq!(body["saved"], true);
    assert_eq!(
        s.audit_row().await.unwrap(),
        "Voice moderation: boss deafened the stream (crew and radio audio off in the programme)"
    );
    // Repeated: confirmed, not audited twice.
    let (status, body) = s.deafen(Some("boss"), true).await;
    assert_eq!((status, &body["changed"]), (200, &serde_json::json!(false)));
    // Stream managers see it (no control); the voice status says so too.
    let seen = s.status("caster").await;
    assert_eq!(seen["deafened"], true);
    assert_eq!(seen["by"], "boss");
    assert_eq!(seen["can_change"], false);
    assert_eq!(s.status("boss").await["can_change"], true);
    let voice: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{}/api/voice/status", s.address))
        .bearer_auth("caster-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(voice["stream_deafened"], true);
    assert_eq!(voice["can_deafen_stream"], false);
    assert_eq!(s.deafen(Some("boss"), false).await.0, 200);
    assert_eq!(
        s.audit_row().await.unwrap(),
        "Voice moderation: boss restored crew audio to the stream"
    );
    assert!(!s.state.hub.crew_cut().await);
}

#[tokio::test]
async fn a_deafened_stream_stays_deafened_after_a_station_restart() {
    let s = station().await;
    assert_eq!(s.deafen(Some("boss"), true).await.0, 200);
    let (_, restarted) = serve(&s.app).await;
    assert!(restarted.hub.crew_cut().await, "kept across a restart");
    restarted.hub.push_aged_frame(7, false, RELEASED).await;
    assert!(restarted.hub.history.lock().await.frames.is_empty());
}

#[tokio::test]
async fn crew_audio_is_cut_while_the_state_cannot_be_read() {
    let s = station().await;
    // A hub with no voice relay carries no crew audio of its own.
    assert!(!VoiceHub::default().crew_cut().await);
    sqlx::query("CREATE VIEW voice_stream_cut AS SELECT 1 AS x")
        .execute(&s.app.auth_db)
        .await
        .unwrap();
    assert!(s.state.hub.crew_cut().await, "fails closed");
    let seen = s.status("caster").await;
    assert_eq!(seen["deafened"], true);
    assert_eq!(seen["readable"], false);
    assert_eq!(s.deafen(Some("boss"), false).await.0, 503);
    // The relay gone: closed too.
    let hub = Arc::new(VoiceHub::default());
    {
        let state = Arc::new(VoiceState::new(
            s.app.clone(),
            hub.clone(),
            floor::Limits::default(),
        ));
        let _router = router(state);
    }
    assert!(hub.crew_cut().await);
}

#[tokio::test]
async fn a_deafened_stream_refuses_recorded_voice_chat_in_bundles_to_everyone() {
    let s = station().await;
    let bundle = |user: &'static str| {
        let routes = crate::recording_bundle::routes(s.state.hub.clone()).with_state(s.app.clone());
        async move {
            let request = axum::http::Request::builder()
                .uri("/api/recordings/missing/bundle?voice=1")
                .header("Authorization", format!("Bearer {user}-token"))
                .body(axum::body::Body::empty())
                .unwrap();
            let response = tower::ServiceExt::oneshot(routes, request).await.unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            status == axum::http::StatusCode::FORBIDDEN
                && body.as_ref() == STREAM_CUT_BUNDLE_TEXT.as_bytes()
        }
    };
    assert!(!bundle("boss").await);
    assert_eq!(s.deafen(Some("boss"), true).await.0, 200);
    assert!(bundle("boss").await, "administrators too");
    assert!(bundle("crew").await);
    assert_eq!(s.deafen(Some("boss"), false).await.0, 200);
    assert!(!bundle("crew").await);
}
