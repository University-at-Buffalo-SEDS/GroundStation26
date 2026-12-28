//! Voice moderation beyond the call (`moderation`, docs/backend/crew-voice.md
//! "Moderation"): mute and disable keep an account off programme commentary,
//! deafen keeps crew audio out of the stream it hears, administrators are
//! exempt, and both fail closed.
use super::tests::{Ws, send_json, talk};
use super::*;
use futures::StreamExt;
use tokio_tungstenite::tungstenite::Message as WsMessage;

struct Scope {
    _root: crate::recording_export::tests::TestDirectory,
    app: Arc<AppState>,
    address: std::net::SocketAddr,
    state: Arc<VoiceState>,
}

/// `boss` administers; `caster` manages the stream (commentary); `listener`
/// is a voice participant who watches the stream.
async fn scope() -> Scope {
    scope_with(true).await
}

/// As `scope`; `load`: the stored moderation loaded before the test (a test
/// that breaks it first leaves it to load, and fail, on first use).
async fn scope_with(load: bool) -> Scope {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let app = export_state(&root.0, true).await;
    let user = |name: &str, roles: Vec<&str>| serde_json::json!({"username":name,"roles":roles,"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"voice_transmit":true}});
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"anonymous":{"view_data":true},"users":[user("boss",vec!["admin"]),user("caster",vec!["stream_master"]),user("listener",vec![])]}).to_string(),
    )
    .unwrap();
    for name in ["boss", "caster", "listener"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&format!("{name}-token"))).bind(name).execute(&app.auth_db).await.unwrap();
    }
    let hub = Arc::new(VoiceHub::default());
    hub.set_mix(true, true).await;
    let state = Arc::new(VoiceState::new(app.clone(), hub, floor::Limits::default()));
    state.moderation.lock().unwrap().clock = moderation::Clock::Host;
    let router = router(state.clone()).with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    if load {
        state.hub.load_for_test().await;
    }
    Scope {
        _root: root,
        app,
        address,
        state,
    }
}

impl Scope {
    async fn moderate(&self, body: serde_json::Value) -> reqwest::StatusCode {
        reqwest::Client::new()
            .post(format!("http://{}/api/voice/moderation", self.address))
            .bearer_auth("boss-token")
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
    }
    /// Opens commentary as `name`; returns the first `joined`, `waiting` or
    /// `error` reply.
    async fn commentary(&self, name: &str) -> (Ws, serde_json::Value) {
        let mut ws = tokio_tungstenite::connect_async(format!(
            "ws://{}/api/program/commentary/ws",
            self.address
        ))
        .await
        .unwrap()
        .0;
        send_json(
            &mut ws,
            serde_json::json!({"type":"auth","token":format!("{name}-token")}),
        )
        .await;
        let reply = first_of(&mut ws, &["joined", "waiting", "error"]).await;
        (ws, reply)
    }
    async fn principal(&self, name: &str) -> crate::auth::AuthPrincipal {
        self.app
            .auth
            .authorize_token(
                &self.app.auth_db,
                Some(&format!("{name}-token")),
                Permission::ViewData,
            )
            .await
            .unwrap()
    }
    /// Commentary frames in the mix.
    async fn commentary_frames(&self) -> usize {
        self.state
            .hub
            .history
            .lock()
            .await
            .frames
            .iter()
            .filter(|f| f.commentary)
            .count()
    }
    /// Sends one frame and reports whether the mix took it.
    async fn heard(&self, ws: &mut Ws) -> bool {
        let before = self.commentary_frames().await;
        ws.send(WsMessage::Binary(vec![3; FRAME_BYTES].into()))
            .await
            .unwrap();
        for _ in 0..40 {
            if self.commentary_frames().await > before {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }
}

use futures::SinkExt;

async fn first_of(ws: &mut Ws, kinds: &[&str]) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(raw))) => {
                    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    if kinds.iter().any(|k| value["type"] == *k) {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended waiting for {kinds:?}: {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kinds:?}"))
}

#[tokio::test]
async fn a_muted_account_is_not_heard_on_commentary_until_unmuted() {
    let s = scope().await;
    let (mut caster, joined) = s.commentary("caster").await;
    assert_eq!(joined["type"], "joined");
    talk(&mut caster, true).await;
    assert!(s.heard(&mut caster).await, "heard before the mute");
    assert_eq!(
        s.moderate(serde_json::json!({"action":"mute","user":"caster"}))
            .await,
        reqwest::StatusCode::OK
    );
    // Dropped from the next frame on, and told as in the call.
    assert!(!s.heard(&mut caster).await, "a muted account is not heard");
    let notice = first_of(&mut caster, &["moderation"]).await;
    assert_eq!(notice["muted"], true);
    // A new connection is still muted, and told so when it joins.
    drop(caster);
    let (mut again, joined) = s.commentary("caster").await;
    assert_eq!(joined["type"], "joined");
    assert_eq!(first_of(&mut again, &["moderation"]).await["muted"], true);
    talk(&mut again, true).await;
    assert!(!s.heard(&mut again).await, "still muted after a rejoin");
    assert_eq!(
        s.moderate(serde_json::json!({"action":"unmute","user":"caster"}))
            .await,
        reqwest::StatusCode::OK
    );
    assert!(s.heard(&mut again).await, "heard once unmuted");
    assert_eq!(first_of(&mut again, &["moderation"]).await["muted"], false);
}

#[tokio::test]
async fn a_disabled_account_waits_off_commentary_until_the_disable_is_lifted() {
    let s = scope().await;
    let (mut caster, _) = s.commentary("caster").await;
    talk(&mut caster, true).await;
    assert!(s.heard(&mut caster).await);
    assert_eq!(
        s.moderate(serde_json::json!({"action":"disable","user":"caster","minutes":10}))
            .await,
        reqwest::StatusCode::OK
    );
    assert!(
        !s.heard(&mut caster).await,
        "a disabled account is not heard"
    );
    let waiting = first_of(&mut caster, &["waiting"]).await;
    assert_eq!(waiting["reason"], "disabled");
    assert_eq!(waiting["message"], "Voice disabled for 10 min by an admin");
    // A new connection waits too, without a commentary place.
    let (mut second, reply) = s.commentary("caster").await;
    assert_eq!(reply["type"], "waiting");
    assert_eq!(s.state.program_slots.available_permits(), 4);
    assert_eq!(
        s.moderate(serde_json::json!({"action":"enable","user":"caster"}))
            .await,
        reqwest::StatusCode::OK
    );
    assert_eq!(first_of(&mut caster, &["joined"]).await["type"], "joined");
    assert_eq!(first_of(&mut second, &["joined"]).await["type"], "joined");
    talk(&mut caster, true).await;
    assert!(
        s.heard(&mut caster).await,
        "heard once the disable is lifted"
    );
}

#[tokio::test]
async fn a_commentary_disable_expires_on_its_own() {
    let s = scope().await;
    s.state.moderation.lock().unwrap().disable(
        "caster",
        std::time::Instant::now() + Duration::from_millis(1200),
        "boss",
    );
    let (mut caster, reply) = s.commentary("caster").await;
    assert_eq!(reply["type"], "waiting");
    assert_eq!(reply["reason"], "disabled");
    let started = std::time::Instant::now();
    assert_eq!(first_of(&mut caster, &["joined"]).await["type"], "joined");
    assert!(started.elapsed() < Duration::from_secs(4));
    talk(&mut caster, true).await;
    assert!(s.heard(&mut caster).await, "heard after the disable ended");
}

#[tokio::test]
async fn administrators_are_heard_on_commentary_whatever_their_account_carries() {
    let s = scope().await;
    // State left on an account before it became an administrator.
    {
        let mut moderation = s.state.moderation.lock().unwrap();
        moderation.set_muted("boss", true);
        moderation.disable(
            "boss",
            std::time::Instant::now() + Duration::from_secs(600),
            "x",
        );
    }
    let (mut boss, joined) = s.commentary("boss").await;
    assert_eq!(joined["type"], "joined");
    talk(&mut boss, true).await;
    assert!(
        s.heard(&mut boss).await,
        "an administrator is never moderated"
    );
}

#[tokio::test]
async fn commentary_fails_closed_while_the_stored_moderation_cannot_be_read() {
    let s = scope_with(false).await;
    sqlx::query("CREATE VIEW voice_moderation AS SELECT 1 AS x")
        .execute(&s.app.auth_db)
        .await
        .unwrap();
    let (_caster, refused) = s.commentary("caster").await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "moderation_unavailable");
    // An administrator is not moderated, so is still admitted.
    let (_boss, joined) = s.commentary("boss").await;
    assert_eq!(joined["type"], "joined");
}

/// A frame old enough for the stream's three-second delay.
const RELEASED: Duration = Duration::from_millis(5_600);

#[tokio::test]
async fn a_deafened_account_hears_only_commentary_in_the_stream() {
    let s = scope().await;
    let hub = &s.state.hub;
    hub.push_aged_frame(7, false, RELEASED).await;
    hub.push_aged_frame(RADIO_SPEAKER, false, RELEASED).await;
    hub.push_aged_frame(9, true, RELEASED).await;
    let listener = s.principal("listener").await;
    assert!(hub.crew_audible(&listener).await);
    assert_eq!(
        s.moderate(serde_json::json!({"action":"deafen","user":"listener"}))
            .await,
        reqwest::StatusCode::OK
    );
    assert!(
        !hub.crew_audible(&listener).await,
        "deafened: no crew audio"
    );
    let batch = hub.audience_batch(0, 3, false, Default::default()).await;
    let ids: Vec<_> = batch["frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_u64().unwrap())
        .collect();
    assert_eq!(ids, vec![9], "crew and radio withheld, commentary kept");
    assert_eq!(batch["cursor"], 3, "the cursor passes withheld frames");
    assert_eq!(batch["moderation"]["deafened"], true);
    assert_eq!(
        batch["moderation"]["message"],
        moderation::STREAM_DEAFENED_TEXT
    );
    let full = hub.audience_batch(0, 3, true, Default::default()).await;
    assert_eq!(full["frames"].as_array().unwrap().len(), 3);
    assert!(full.get("moderation").is_none());
    assert_eq!(
        s.moderate(serde_json::json!({"action":"undeafen","user":"listener"}))
            .await,
        reqwest::StatusCode::OK
    );
    assert!(
        hub.crew_audible(&listener).await,
        "hears crew once undeafened"
    );
}

#[tokio::test]
async fn administrators_and_anonymous_viewers_are_not_deafened_in_the_stream() {
    let s = scope().await;
    s.state
        .moderation
        .lock()
        .unwrap()
        .set_deafened("boss", true);
    assert!(s.state.hub.crew_audible(&s.principal("boss").await).await);
    let anonymous = s
        .app
        .auth
        .authorize_token(&s.app.auth_db, None, Permission::ViewData)
        .await
        .unwrap();
    assert!(anonymous.anonymous);
    assert!(s.state.hub.crew_audible(&anonymous).await);
}

#[tokio::test]
async fn the_stream_withholds_crew_audio_when_moderation_cannot_be_read() {
    let s = scope_with(false).await;
    let listener = s.principal("listener").await;
    let boss = s.principal("boss").await;
    // Without the voice relay (its moderation unknown).
    let orphan = VoiceHub::default();
    assert!(!orphan.crew_audible(&listener).await);
    assert!(orphan.crew_audible(&boss).await);
    // The stored moderation cannot be read.
    sqlx::query("CREATE VIEW voice_moderation AS SELECT 1 AS x")
        .execute(&s.app.auth_db)
        .await
        .unwrap();
    assert!(!s.state.hub.crew_audible(&listener).await);
    assert!(s.state.hub.crew_audible(&boss).await);
}

async fn bundle(s: &Scope, voice: &Arc<VoiceHub>, name: &str) -> (axum::http::StatusCode, String) {
    let routes = crate::recording_bundle::routes(voice.clone()).with_state(s.app.clone());
    let request = axum::http::Request::builder()
        .uri("/api/recordings/missing/bundle?voice=1")
        .header("Authorization", format!("Bearer {name}-token"))
        .body(axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(routes, request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn a_deafened_account_gets_no_recorded_voice_chat_in_a_bundle() {
    let s = scope().await;
    let hub = s.state.hub.clone();
    let refused = |reply: &(axum::http::StatusCode, String)| {
        reply.0 == axum::http::StatusCode::FORBIDDEN && reply.1 == STREAM_DEAFENED_BUNDLE_TEXT
    };
    assert!(!refused(&bundle(&s, &hub, "listener").await));
    assert_eq!(
        s.moderate(serde_json::json!({"action":"deafen","user":"listener"}))
            .await,
        reqwest::StatusCode::OK
    );
    assert!(refused(&bundle(&s, &hub, "listener").await));
    s.state
        .moderation
        .lock()
        .unwrap()
        .set_deafened("boss", true);
    assert!(
        !refused(&bundle(&s, &hub, "boss").await),
        "administrators exempt"
    );
    // Fails closed without the voice relay.
    let orphan = Arc::new(VoiceHub::default());
    assert!(refused(&bundle(&s, &orphan, "caster").await));
}
