use super::*;
#[tokio::test]
async fn audience_audio_is_delayed_and_disable_discards_private_history() {
    let hub = VoiceHub::default();
    hub.capture(1, &[0; FRAME_BYTES]).await;
    assert!(hub.history.lock().await.frames.is_empty());
    hub.set_mix(true, false).await;
    hub.capture(1, &[0; FRAME_BYTES]).await;
    assert_eq!(
        hub.audience_batch(0, 3, true, Default::default()).await["frames"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    hub.history.lock().await.frames[0].created =
        std::time::Instant::now() - Duration::from_millis(5510);
    let batch = hub.audience_batch(0, 3, true, Default::default()).await;
    assert_eq!(batch["frames"].as_array().unwrap().len(), 1);
    assert_eq!(
        hub.audience_batch(
            batch["cursor"].as_u64().unwrap(),
            3,
            true,
            Default::default()
        )
        .await["frames"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    hub.set_mix(false, false).await;
    assert!(hub.history.lock().await.frames.is_empty());
    hub.capture(1, &[0; FRAME_BYTES]).await;
    hub.set_mix(true, false).await;
    assert_eq!(
        hub.audience_batch(0, 3, true, Default::default()).await["frames"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn voice_status_uses_current_admin_role_without_explicit_voice_grant() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let app = export_state(&root.0, true).await;
    let save = |role: &str, disabled: bool| {
        std::fs::write(root.0.join("auth.json"), serde_json::json!({
            "anonymous":{"view_data":true},
            "users":[{"username":"administrator","roles":[role],"password":{"salt_b64":"","hash_b64":""},
                "permissions":{"view_data":false,"send_commands":false,"voice_transmit":false},"disabled":disabled}]
        }).to_string()).unwrap();
    };
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'administrator','session',0,0,0,9999999999999)").bind(crate::auth::session_row_key("voice-admin-test"))
        .execute(&app.auth_db).await.unwrap();
    let state = Arc::new(VoiceState::new(
        app,
        Arc::new(VoiceHub::default()),
        floor::Limits::default(),
    ));
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer voice-admin-test".parse().unwrap(),
    );
    save("admin", false);
    let response = capabilities(State(state.clone()), headers.clone()).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(
        response.headers()[axum::http::header::CACHE_CONTROL],
        "no-store"
    );
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["can_transmit"], true);
    // Revocation is effective without replacing or reissuing the session.
    save("stream_admin", false);
    assert_eq!(
        capabilities(State(state.clone()), headers.clone())
            .await
            .status(),
        axum::http::StatusCode::FORBIDDEN
    );
    save("admin", true);
    assert_eq!(
        capabilities(State(state), headers).await.status(),
        axum::http::StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn voice_requires_explicit_current_permission_even_for_operators_and_stream_admins() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    let save = |allowed: bool, disabled: bool, view: bool| {
        std::fs::write(root.0.join("auth.json"), serde_json::json!({
            "anonymous":{"view_data":true,"voice_transmit":true},
            "users":[{"username":"speaker","roles":["stream_admin"],"password":{"salt_b64":"","hash_b64":""},
                "permissions":{"view_data":view,"send_commands":false,"voice_transmit":allowed},"disabled":disabled}]
        }).to_string()).unwrap();
    };
    save(false, false, true);
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'speaker','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("voice-test"))
        .execute(&state.auth_db).await.unwrap();
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("voice-test"),
                Permission::VoiceTransmit
            )
            .await
            .is_err()
    );
    save(true, false, true);
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("voice-test"),
                Permission::VoiceTransmit
            )
            .await
            .is_ok()
    );
    assert!(
        state
            .auth
            .authorize_token(&state.auth_db, None, Permission::VoiceTransmit)
            .await
            .is_err()
    );
    for settings in [
        (false, false, true),
        (true, true, true),
        (true, false, false),
    ] {
        save(settings.0, settings.1, settings.2);
        assert!(
            state
                .auth
                .authorize_token(
                    &state.auth_db,
                    Some("voice-test"),
                    Permission::VoiceTransmit
                )
                .await
                .is_err()
        );
    }
}
#[test]
fn audio_and_control_are_bounded() {
    let mut limiter = RateLimit::new();
    for _ in 0..100 {
        assert!(limiter.accept());
    }
    assert!(!limiter.accept());
    assert!(
        serde_json::from_str::<Control>(r#"{"type":"transmitting","enabled":true,"id":3}"#)
            .is_err()
    );
}
// --- Watch voice: Opus bridge, pairing, scope (fake watch client) ---

use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;
pub(super) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) fn sine_frame(index: usize, hz: f32) -> Vec<i16> {
    (0..FRAME_SAMPLES)
        .map(|i| {
            let t = (index * FRAME_SAMPLES + i) as f32 / 16_000.0;
            ((t * hz * std::f32::consts::TAU).sin() * 9_000.0) as i16
        })
        .collect()
}
pub(super) fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}
fn rms(pcm: &[u8]) -> f64 {
    let samples: Vec<f64> = pcm
        .chunks_exact(2)
        .map(|b| f64::from(i16::from_le_bytes([b[0], b[1]])))
        .collect();
    (samples.iter().map(|s| s * s).sum::<f64>() / samples.len() as f64).sqrt()
}

pub(super) struct Station {
    _root: crate::recording_export::tests::TestDirectory,
    app: Arc<AppState>,
    pub(super) hub: Arc<VoiceHub>,
    address: std::net::SocketAddr,
}

pub(super) async fn station() -> Station {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let app = export_state(&root.0, true).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[
            {"username":"ada","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"voice_transmit":true}},
            {"username":"bob","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"voice_transmit":true}},
            {"username":"carl","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true,"send_commands":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name) in [
        ("ada-phone", "ada"),
        ("bob-laptop", "bob"),
        ("carl-phone", "carl"),
    ] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).execute(&app.auth_db).await.unwrap();
    }
    let hub = Arc::new(VoiceHub::default());
    let router = routes(app.clone(), hub.clone())
        .merge(crate::watch::routes())
        .layer(axum::middleware::from_fn(crate::watch::scope_watch_tokens))
        .with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Station {
        _root: root,
        app,
        hub,
        address,
    }
}

async fn watch_token(
    station: &Station,
    parent: &str,
    device: &str,
    voice: bool,
) -> crate::auth::WatchTokenGrant {
    let principal = station
        .app
        .auth
        .authorize_token(&station.app.auth_db, Some(parent), Permission::ViewData)
        .await
        .unwrap();
    station
        .app
        .auth
        .issue_watch_token(
            &station.app.auth_db,
            parent,
            &principal,
            device,
            &[],
            voice,
            |_| false,
        )
        .await
        .unwrap()
}

pub(super) async fn connect(station: &Station, path: &str) -> Ws {
    tokio_tungstenite::connect_async(format!("ws://{}{path}", station.address))
        .await
        .unwrap()
        .0
}

pub(super) async fn send_json(ws: &mut Ws, value: serde_json::Value) {
    ws.send(WsMessage::Text(value.to_string().into()))
        .await
        .unwrap();
}

/// Next text message of `kind`, skipping everything else.
pub(super) async fn next_text(ws: &mut Ws, kind: &str) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(raw))) => {
                    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    if value["type"] == kind {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended waiting for {kind}: {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} message"))
}

/// Binary frames received within `window`, as (speaker, payload).
pub(super) async fn frames_within(ws: &mut Ws, window: Duration) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    while let Ok(Some(Ok(message))) = tokio::time::timeout_at(deadline, ws.next()).await {
        if let WsMessage::Binary(bytes) = message {
            out.push((
                u32::from_le_bytes(bytes[..4].try_into().unwrap()),
                bytes[4..].to_vec(),
            ));
        }
    }
    out
}

pub(super) async fn join(station: &Station, token: &str, codec: &str) -> (Ws, u32) {
    let mut ws = connect(station, "/api/voice/ws").await;
    send_json(
        &mut ws,
        serde_json::json!({"type":"auth","token":token,"codec":codec}),
    )
    .await;
    let joined = next_text(&mut ws, "joined").await;
    assert_eq!(joined["codec"], codec);
    (ws, joined["id"].as_u64().unwrap() as u32)
}

async fn rejection(station: &Station, path: &str, token: &str) -> String {
    let mut ws = connect(station, path).await;
    send_json(&mut ws, serde_json::json!({"type":"auth","token":token})).await;
    next_text(&mut ws, "error").await["message"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn watch_opus_and_browser_pcm_share_one_channel_and_reach_the_program_pipeline() {
    let station = station().await;
    station.hub.set_mix(true, false).await;
    let watch = watch_token(&station, "ada-phone", "ada-watch", true).await;
    assert!(watch.voice);
    let (mut bob, bob_id) = join(&station, "bob-laptop", "pcm16").await;
    let (mut wrist, wrist_id) = join(&station, &watch.token, "opus").await;
    loop {
        let roster = next_text(&mut bob, "roster").await;
        let peers = roster["peers"].as_array().unwrap();
        if let Some(p) = peers.iter().find(|p| p["id"] == wrist_id) {
            assert_eq!(p["device"], "watch");
            assert!(
                peers
                    .iter()
                    .any(|p| p["id"] == bob_id && p["device"] == "web")
            );
            break;
        }
    }

    // Fake watch: Opus 16 kHz mono, one packet per 20 ms frame.
    let mut encoder =
        opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
    send_json(
        &mut wrist,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    next_text(&mut bob, "roster").await;
    for i in 0..20 {
        let mut packet = [0u8; MAX_OPUS_BYTES];
        let n = encoder.encode(&sine_frame(i, 440.0), &mut packet).unwrap();
        wrist
            .send(WsMessage::Binary(packet[..n].to_vec().into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The browser gets the decoded audio as PCM16 under the watch's id.
    let heard = frames_within(&mut bob, Duration::from_millis(600)).await;
    assert!(heard.len() >= 10, "{} frames", heard.len());
    assert!(
        heard
            .iter()
            .all(|(id, pcm)| *id == wrist_id && pcm.len() == FRAME_BYTES)
    );
    assert!(
        rms(&heard.last().unwrap().1) > 1_000.0,
        "decoded speech is not silence"
    );
    // Watch audio enters the same capture pipeline as browser audio.
    assert!(
        station
            .hub
            .history
            .lock()
            .await
            .frames
            .iter()
            .any(|f| f.speaker == wrist_id)
    );

    // The browser talks; the watch receives Opus it can decode.
    send_json(
        &mut bob,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    for i in 0..20 {
        bob.send(WsMessage::Binary(pcm_bytes(&sine_frame(i, 300.0)).into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let heard = frames_within(&mut wrist, Duration::from_millis(600)).await;
    assert!(heard.len() >= 10, "{} frames", heard.len());
    let mut decoder = opus::Decoder::new(16_000, opus::Channels::Mono).unwrap();
    let mut last = Vec::new();
    for (id, packet) in &heard {
        assert_eq!(*id, bob_id);
        assert!(packet.len() < 200, "Opus, not PCM ({} B)", packet.len());
        let mut out = [0i16; FRAME_SAMPLES];
        assert_eq!(
            decoder.decode(packet, &mut out, false).unwrap(),
            FRAME_SAMPLES
        );
        last = pcm_bytes(&out);
    }
    assert!(rms(&last) > 1_000.0);
}

#[tokio::test]
async fn a_phone_and_its_watch_never_hear_each_other_and_the_phone_pauses_while_the_watch_has_voice()
 {
    let station = station().await;
    let watch = watch_token(&station, "ada-phone", "ada-watch", true).await;
    let (mut phone, phone_id) = join(&station, "ada-phone", "pcm16").await;
    let (mut bob, bob_id) = join(&station, "bob-laptop", "pcm16").await;
    let (mut wrist, wrist_id) = join(&station, &watch.token, "opus").await;
    // The watch joining holds the phone.
    let handoff = next_text(&mut phone, "handoff").await;
    assert_eq!(handoff["held"], true);
    assert_eq!(handoff["by"], "watch");

    // Bob talks: the watch hears him, the held phone plays nothing.
    send_json(
        &mut bob,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    for i in 0..8 {
        bob.send(WsMessage::Binary(pcm_bytes(&sine_frame(i, 300.0)).into()))
            .await
            .unwrap();
    }
    assert!(
        frames_within(&mut wrist, Duration::from_millis(400))
            .await
            .iter()
            .any(|(id, _)| *id == bob_id)
    );
    assert!(
        frames_within(&mut phone, Duration::from_millis(200))
            .await
            .is_empty()
    );
    send_json(
        &mut bob,
        serde_json::json!({"type":"transmitting","enabled":false}),
    )
    .await;

    // The held phone cannot transmit; it is reminded why.
    send_json(
        &mut phone,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    assert_eq!(next_text(&mut phone, "handoff").await["held"], true);
    for i in 0..8 {
        phone
            .send(WsMessage::Binary(pcm_bytes(&sine_frame(i, 500.0)).into()))
            .await
            .unwrap();
    }
    assert!(
        !frames_within(&mut bob, Duration::from_millis(300))
            .await
            .iter()
            .any(|(id, _)| *id == phone_id)
    );

    // The watch yields: the phone resumes listening, but the pair still
    // never hear each other.
    send_json(
        &mut wrist,
        serde_json::json!({"type":"active","enabled":false}),
    )
    .await;
    assert_eq!(next_text(&mut phone, "handoff").await["held"], false);
    let mut encoder =
        opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
    send_json(
        &mut wrist,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    for i in 0..8 {
        let mut packet = [0u8; MAX_OPUS_BYTES];
        let n = encoder.encode(&sine_frame(i, 440.0), &mut packet).unwrap();
        wrist
            .send(WsMessage::Binary(packet[..n].to_vec().into()))
            .await
            .unwrap();
    }
    assert!(
        frames_within(&mut bob, Duration::from_millis(400))
            .await
            .iter()
            .any(|(id, _)| *id == wrist_id)
    );
    assert!(
        !frames_within(&mut phone, Duration::from_millis(200))
            .await
            .iter()
            .any(|(id, _)| *id == wrist_id)
    );

    // Claiming again holds the phone again; leaving releases it.
    send_json(
        &mut wrist,
        serde_json::json!({"type":"active","enabled":true}),
    )
    .await;
    assert_eq!(next_text(&mut phone, "handoff").await["held"], true);
    wrist.close(None).await.unwrap();
    assert_eq!(next_text(&mut phone, "handoff").await["held"], false);
}

#[tokio::test]
async fn watch_voice_needs_the_grant_and_the_account_permission() {
    let station = station().await;
    // A watch token issued without voice cannot join.
    let quiet = watch_token(&station, "ada-phone", "ada-watch", false).await;
    assert!(!quiet.voice);
    assert!(
        rejection(&station, "/api/voice/ws", &quiet.token)
            .await
            .contains("voice_transmit")
    );
    // An account without voice permission never gets the grant.
    let carl = watch_token(&station, "carl-phone", "carl-watch", true).await;
    assert!(!carl.voice);
    assert!(
        rejection(&station, "/api/voice/ws", &carl.token)
            .await
            .contains("voice_transmit")
    );
    // A voice watch token never reaches the audience commentary socket.
    let voice = watch_token(&station, "ada-phone", "ada-watch-2", true).await;
    assert!(
        rejection(&station, "/api/program/commentary/ws", &voice.token)
            .await
            .contains("Sign in")
    );
    // Malformed Opus disconnects the sender.
    let (mut wrist, _) = join(&station, &voice.token, "opus").await;
    send_json(
        &mut wrist,
        serde_json::json!({"type":"transmitting","enabled":true}),
    )
    .await;
    wrist
        .send(WsMessage::Binary(vec![0u8; MAX_OPUS_BYTES + 1].into()))
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match wrist.next().await {
                None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => return true,
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(closed, Ok(true));
    // Revoking the account's voice permission ends the watch's voice.
    let (mut wrist, _) = join(&station, &voice.token, "opus").await;
    std::fs::write(
        station._root.0.join("auth.json"),
        serde_json::json!({"users":[{"username":"ada","roles":[],"password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"voice_transmit":false}}]})
        .to_string(),
    )
    .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match wrist.next().await {
                None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => return true,
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(ended, Ok(true));
    assert!(
        station
            .app
            .auth
            .authorize_token(
                &station.app.auth_db,
                Some(&voice.token),
                Permission::VoiceTransmit
            )
            .await
            .is_err()
    );
}

#[test]
fn opus_framing_round_trips_and_refuses_bad_packets() {
    let mut encoder = None;
    let pcm = pcm_bytes(&sine_frame(0, 440.0));
    let packet = opus_encode(&mut encoder, &pcm).unwrap();
    assert!(!packet.is_empty() && packet.len() <= MAX_OPUS_BYTES);
    let mut decoder = opus::Decoder::new(16_000, opus::Channels::Mono).unwrap();
    assert_eq!(
        opus_decode(&mut decoder, &packet).unwrap().len(),
        FRAME_BYTES
    );
    assert!(opus_decode(&mut decoder, &[]).is_none());
    assert!(opus_decode(&mut decoder, &[0u8; MAX_OPUS_BYTES + 1]).is_none());
    // A 40 ms packet is not one 20 ms frame.
    let mut long =
        opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
    let samples: Vec<i16> = [sine_frame(0, 440.0), sine_frame(1, 440.0)].concat();
    let mut out = [0u8; MAX_OPUS_BYTES];
    let n = long.encode(&samples, &mut out).unwrap();
    assert!(opus_decode(&mut decoder, &out[..n]).is_none());
    // Server frames: four-byte little-endian sender id, then the payload.
    let Message::Binary(bytes) = framed(0x0102_0304, &[9, 8]) else {
        panic!()
    };
    assert_eq!(&bytes[..], &[4, 3, 2, 1, 9, 8]);
    // `codec` is optional in `auth`; browsers keep sending PCM16.
    assert!(matches!(
        serde_json::from_str::<Control>(r#"{"type":"auth","token":"t"}"#),
        Ok(Control::Auth {
            codec: Codec::Pcm16,
            ..
        })
    ));
    assert!(matches!(
        serde_json::from_str::<Control>(r#"{"type":"auth","token":"t","codec":"opus"}"#),
        Ok(Control::Auth {
            codec: Codec::Opus,
            ..
        })
    ));
    assert!(
        serde_json::from_str::<Control>(r#"{"type":"auth","token":"t","codec":"mp3"}"#).is_err()
    );
    assert!(matches!(
        serde_json::from_str::<Control>(r#"{"type":"active","enabled":false}"#),
        Ok(Control::Active { enabled: false })
    ));
}

#[test]
fn slow_listener_queue_is_bounded() {
    let (tx, _rx) = mpsc::channel(16);
    for _ in 0..16 {
        assert!(
            tx.try_send(Message::Binary(vec![0; FRAME_BYTES].into()))
                .is_ok()
        );
    }
    assert!(
        tx.try_send(Message::Binary(vec![0; FRAME_BYTES].into()))
            .is_err()
    );
}

// --- Channel cap, talk floor and load (bots over real sockets) ---

pub(super) struct Crowd {
    pub(super) _root: crate::recording_export::tests::TestDirectory,
    pub(super) address: std::net::SocketAddr,
}

/// A station with accounts `bot0..bot{bots}` (token `bot{i}-token`), all
/// with voice; `admin` is an application administrator. A `dedicated`
/// station runs on its own four-thread runtime (a Raspberry Pi 5 has four
/// cores) whose threads are named `gs-voice-srv`, so its CPU time can be
/// measured apart from the bots.
pub(super) async fn crowd(
    bots: usize,
    admin: Option<usize>,
    limits: floor::Limits,
    dedicated: bool,
) -> Crowd {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let app = export_state(&root.0, true).await;
    let users: Vec<_> = (0..bots)
        .map(|i| {
            serde_json::json!({"username":format!("bot{i}"),
                "roles": if Some(i) == admin { vec!["admin"] } else { vec![] },
                "password":{"salt_b64":"","hash_b64":""},
                "permissions":{"view_data":true,"voice_transmit":true}})
        })
        .collect();
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({ "users": users }).to_string(),
    )
    .unwrap();
    for i in 0..bots {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&format!("bot{i}-token"))).bind(format!("bot{i}")).execute(&app.auth_db).await.unwrap();
    }
    let router =
        routes_with_limits(app.clone(), Arc::new(VoiceHub::default()), limits).with_state(app);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let serve = async move {
        // TCP_NODELAY like the station's servers (`web_server::serve`).
        use axum::serve::ListenerExt;
        let listener = tokio::net::TcpListener::from_std(listener)
            .unwrap()
            .tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
        axum::serve(listener, router).await.unwrap();
    };
    if dedicated {
        // Never joined: the test process ends it.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_name("gs-voice-srv")
                .enable_all()
                .build()
                .unwrap()
                .block_on(serve);
        });
    } else {
        tokio::spawn(serve);
    }
    Crowd {
        _root: root,
        address,
    }
}

pub(super) async fn join_at(
    address: std::net::SocketAddr,
    token: &str,
    codec: &str,
) -> Result<(Ws, u32, serde_json::Value), String> {
    // Browsers disable Nagle on WebSockets; so do the bots.
    let mut ws = tokio_tungstenite::connect_async_with_config(
        format!("ws://{address}/api/voice/ws"),
        None,
        true,
    )
    .await
    .unwrap()
    .0;
    send_json(
        &mut ws,
        serde_json::json!({"type":"auth","token":token,"codec":codec}),
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Text(raw))) => {
                    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    if value["type"] == "joined" || value["type"] == "error" {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended before joining: {other:?}"),
            }
        }
    })
    .await
    .expect("no joined or error");
    if reply["type"] == "error" {
        return Err(reply["message"].as_str().unwrap_or_default().to_string());
    }
    let id = reply["id"].as_u64().unwrap() as u32;
    Ok((ws, id, reply))
}

pub(super) async fn talk(ws: &mut Ws, enabled: bool) {
    send_json(
        ws,
        serde_json::json!({"type":"transmitting","enabled":enabled}),
    )
    .await;
}

pub(super) async fn tone(ws: &mut Ws, frames: usize) {
    for i in 0..frames {
        ws.send(WsMessage::Binary(pcm_bytes(&sine_frame(i, 300.0)).into()))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn the_channel_cap_and_talk_floor_hold_for_thirty_two_participants() {
    let limits = floor::Limits {
        max_participants: 32,
        max_talkers: 4,
    };
    let crowd = crowd(33, Some(31), limits, false).await;
    let mut bots = Vec::new();
    for i in 0..32 {
        let codec = if i % 4 == 3 { "opus" } else { "pcm16" };
        let (ws, id, joined) = join_at(crowd.address, &format!("bot{i}-token"), codec)
            .await
            .unwrap();
        assert_eq!(joined["max_participants"], 32);
        assert_eq!(joined["max_talkers"], 4);
        bots.push((ws, id));
    }
    // The 33rd is refused with a retryable "full" (watch `voiceRetryable`).
    let refused = join_at(crowd.address, "bot32-token", "pcm16")
        .await
        .err()
        .unwrap();
    assert_eq!(refused, "Voice channel is full (32 participants)");

    // Bots 0..8 ask in order: four go on air, four wait.
    for i in 0..8 {
        talk(&mut bots[i].0, true).await;
        let floor = next_text(&mut bots[i].0, "floor").await;
        assert_eq!(
            floor["state"],
            if i < 4 { "on_air" } else { "waiting" },
            "bot{i}"
        );
        assert_eq!(floor["max_talkers"], 4);
    }
    let roster = loop {
        let roster = next_text(&mut bots[20].0, "roster").await;
        let peers = roster["peers"].as_array().unwrap().clone();
        if peers.iter().filter(|p| p["waiting"] == true).count() == 4 {
            break peers;
        }
    };
    assert_eq!(roster.len(), 32);
    let on_air: Vec<u32> = roster
        .iter()
        .filter(|p| p["transmitting"] == true)
        .map(|p| p["id"].as_u64().unwrap() as u32)
        .collect();
    assert_eq!(on_air, (0..4).map(|i| bots[i].1).collect::<Vec<_>>());

    // A waiting bot's audio is not forwarded; on-air audio is.
    tone(&mut bots[0].0, 10).await;
    tone(&mut bots[4].0, 10).await;
    let heard = frames_within(&mut bots[20].0, Duration::from_millis(500)).await;
    assert!(heard.iter().any(|(id, _)| *id == bots[0].1));
    assert!(!heard.iter().any(|(id, _)| *id == bots[4].1));

    // Bot 1 releases: the oldest waiter (bot 4) goes on air.
    talk(&mut bots[1].0, false).await;
    assert_eq!(next_text(&mut bots[4].0, "floor").await["state"], "on_air");
    assert_eq!(next_text(&mut bots[1].0, "floor").await["state"], "idle");

    // The administrator (bot 31) overrides a full floor: bot 0, on air
    // longest, goes back to waiting.
    tone(&mut bots[0].0, 3).await;
    talk(&mut bots[31].0, true).await;
    assert_eq!(next_text(&mut bots[31].0, "floor").await["state"], "on_air");
    let bumped = next_text(&mut bots[0].0, "floor").await;
    assert_eq!(bumped["state"], "waiting");
    assert_eq!(bumped["reason"], "priority");

    // A talker that goes quiet yields to the next waiter (bot 5) within
    // the quiet-yield time plus one status tick.
    let started = std::time::Instant::now();
    let floor = next_text(&mut bots[5].0, "floor").await;
    assert_eq!(floor["state"], "on_air");
    assert!(started.elapsed() < Duration::from_millis(floor::QUIET_YIELD_MS + 2_500));
    assert!(floor["talkers"].as_u64().unwrap() <= 4);

    // Leaving frees the slot and the participant place.
    let (ws, _) = bots.remove(2);
    drop(ws);
    let (_late, _, _) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(joined) = join_at(crowd.address, "bot32-token", "pcm16").await {
                return joined;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

/// One load run: `bots` clients (every fourth one Opus, like a watch)
/// join, all ask for the floor, the on-air talkers send a 20 ms frame
/// every 20 ms, halfway through the talkers leave so waiters take over,
/// and at the end everyone leaves.
#[derive(Debug, Default)]
struct LoadReport {
    joined: usize,
    refused: usize,
    join_ms_max: f64,
    seconds: f64,
    server_cpu_s: f64,
    latency_ms: Vec<f64>,
    frames_received: u64,
    bytes_received: u64,
    max_on_air_seen: usize,
    ever_on_air: usize,
    left_cleanly: bool,
}

impl LoadReport {
    fn percentile(&self, p: f64) -> f64 {
        let mut v = self.latency_ms.clone();
        v.sort_by(f64::total_cmp);
        if v.is_empty() {
            return f64::NAN;
        }
        v[((v.len() - 1) as f64 * p).round() as usize]
    }
}

/// Server thread CPU time: the dedicated runtime and SQLite workers.
fn server_cpu_ns() -> u64 {
    let mut total = 0;
    for task in std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
    {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        if comm.starts_with("gs-voice-srv") || comm.starts_with("sqlx-sqlite") {
            total += std::fs::read_to_string(task.path().join("schedstat"))
                .ok()
                .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    total
}

const LOAD_MAGIC: u64 = 0x4c4f_4144_5445_5354;

async fn voice_load(bots: usize, limits: floor::Limits, seconds: f64) -> LoadReport {
    use std::sync::atomic::AtomicBool;
    let crowd = crowd(bots + 1, None, limits, true).await;
    let address = crowd.address;
    let epoch = std::time::Instant::now();
    let half = Duration::from_secs_f64(seconds / 2.0);
    let total = Duration::from_secs_f64(seconds);
    // Join everyone concurrently.
    let mut joins = Vec::new();
    for i in 0..bots {
        joins.push(tokio::spawn(async move {
            let codec = if i % 4 == 3 { "opus" } else { "pcm16" };
            let started = std::time::Instant::now();
            let joined = join_at(address, &format!("bot{i}-token"), codec).await;
            (i, codec, joined, started.elapsed())
        }));
    }
    let mut report = LoadReport::default();
    let mut sockets = Vec::new();
    for join in joins {
        let (i, codec, joined, took) = join.await.unwrap();
        match joined {
            Ok((ws, id, _)) => {
                report.joined += 1;
                report.join_ms_max = report.join_ms_max.max(took.as_secs_f64() * 1e3);
                sockets.push((i, codec, ws, id));
            }
            Err(_) => report.refused += 1,
        }
    }
    if join_at(address, &format!("bot{bots}-token"), "pcm16")
        .await
        .is_err()
    {
        report.refused += 1;
    }
    let cpu_start = server_cpu_ns();
    let wall_start = std::time::Instant::now();
    let max_on_air = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ever = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
    let mut tasks = Vec::new();
    for (_, codec, ws, id) in sockets {
        let (max_on_air, ever) = (max_on_air.clone(), ever.clone());
        tasks.push(tokio::spawn(async move {
            let (mut sink, mut stream) = ws.split();
            let on_air = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let reader = {
                let (on_air, stop) = (on_air.clone(), stop.clone());
                tokio::spawn(async move {
                    let (mut latency, mut frames, mut bytes) = (Vec::new(), 0u64, 0u64);
                    while let Some(Ok(message)) = stream.next().await {
                        match message {
                            WsMessage::Binary(b) => {
                                frames += 1;
                                bytes += b.len() as u64;
                                if b.len() == 4 + FRAME_BYTES
                                    && u64::from_le_bytes(b[12..20].try_into().unwrap())
                                        == LOAD_MAGIC
                                {
                                    let sent = u64::from_le_bytes(b[4..12].try_into().unwrap());
                                    let now = epoch.elapsed().as_micros() as u64;
                                    latency.push(now.saturating_sub(sent) as f64 / 1e3);
                                }
                            }
                            WsMessage::Text(raw) => {
                                let v: serde_json::Value =
                                    serde_json::from_str(&raw).unwrap_or_default();
                                if v["type"] == "floor" {
                                    let air = v["state"] == "on_air";
                                    on_air.store(air, Ordering::SeqCst);
                                    if air {
                                        ever.lock().await.insert(id);
                                    }
                                }
                                if v["type"] == "roster" {
                                    let n = v["peers"].as_array().map_or(0, |p| {
                                        p.iter().filter(|p| p["transmitting"] == true).count()
                                    });
                                    max_on_air.fetch_max(n, Ordering::SeqCst);
                                }
                            }
                            _ => {}
                        }
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    (latency, frames, bytes)
                })
            };
            sink.send(WsMessage::Text(
                serde_json::json!({"type":"transmitting","enabled":true})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let mut encoder =
                opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).unwrap();
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut index = 0;
            let mut talked_in_first_half = false;
            while wall_start.elapsed() < total {
                tick.tick().await;
                let air = on_air.load(Ordering::SeqCst);
                // Halfway the first talkers leave; waiters take over.
                if talked_in_first_half && wall_start.elapsed() >= half {
                    break;
                }
                if !air {
                    continue;
                }
                talked_in_first_half |= wall_start.elapsed() < half;
                let samples = sine_frame(index, 300.0);
                index += 1;
                let payload = if codec == "opus" {
                    let mut out = [0u8; MAX_OPUS_BYTES];
                    let n = encoder.encode(&samples, &mut out).unwrap();
                    out[..n].to_vec()
                } else {
                    let mut pcm = pcm_bytes(&samples);
                    pcm[0..8].copy_from_slice(&(epoch.elapsed().as_micros() as u64).to_le_bytes());
                    pcm[8..16].copy_from_slice(&LOAD_MAGIC.to_le_bytes());
                    pcm
                };
                if sink.send(WsMessage::Binary(payload.into())).await.is_err() {
                    break;
                }
            }
            stop.store(true, Ordering::SeqCst);
            let _ = sink.close().await;
            tokio::time::timeout(Duration::from_secs(5), reader)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        }));
    }
    for task in tasks {
        let (latency, frames, bytes) = task.await.unwrap();
        report.latency_ms.extend(latency);
        report.frames_received += frames;
        report.bytes_received += bytes;
    }
    report.seconds = wall_start.elapsed().as_secs_f64();
    report.server_cpu_s = (server_cpu_ns() - cpu_start) as f64 / 1e9;
    report.max_on_air_seen = max_on_air.load(Ordering::SeqCst);
    report.ever_on_air = ever.lock().await.len();
    // Everyone left: a newcomer is alone in the roster.
    report.left_cleanly = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok((mut ws, _, _)) = join_at(address, "bot0-token", "pcm16").await {
                if next_text(&mut ws, "roster").await["peers"]
                    .as_array()
                    .unwrap()
                    .len()
                    == 1
                {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false);
    report
}

fn print_load(label: &str, bots: usize, limits: floor::Limits, r: &LoadReport) {
    let listeners = r.joined.saturating_sub(1).max(1) as f64;
    println!(
        "voice load [{label}] bots={bots} cap={}/{} joined={} refused={} join_max={:.1}ms seconds={:.2} \
             server_cpu={:.3}s ({:.1}% of one core) latency p50={:.1}ms p99={:.1}ms max={:.1}ms \
             frames={} egress={:.2}Mbit/s (~{:.0}kbit/s per listener) max_on_air={} ever_on_air={} left_cleanly={}",
        limits.max_participants,
        limits.max_talkers,
        r.joined,
        r.refused,
        r.join_ms_max,
        r.seconds,
        r.server_cpu_s,
        100.0 * r.server_cpu_s / r.seconds,
        r.percentile(0.5),
        r.percentile(0.99),
        r.percentile(1.0),
        r.frames_received,
        r.bytes_received as f64 * 8.0 / r.seconds / 1e6,
        r.bytes_received as f64 * 8.0 / r.seconds / 1e3 / listeners,
        r.max_on_air_seen,
        r.ever_on_air,
        r.left_cleanly,
    );
}

/// Sustained 32-client audio load. Opt-in (like `voice_load_report`): run in
/// the normal suite it saturated the machine and starved the timing-bounded
/// board-recovery tests running beside it. The caps themselves are covered
/// by the 32-client socket floor test, which stays in the suite. Run with
/// `cargo test -p groundstation_backend thirty_two_bots -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn thirty_two_bots_join_talk_and_leave_within_the_caps() {
    let limits = floor::Limits {
        max_participants: 32,
        max_talkers: 4,
    };
    let r = voice_load(32, limits, 4.0).await;
    print_load("suite", 32, limits, &r);
    assert_eq!(r.joined, 32);
    assert_eq!(r.refused, 1, "the 33rd is refused");
    assert!(r.max_on_air_seen <= 4 && r.max_on_air_seen >= 1, "{r:?}");
    assert!(
        (8..=12).contains(&r.ever_on_air),
        "waiters took over when talkers left: {}",
        r.ever_on_air
    );
    assert!(r.left_cleanly);
    // 28+ listeners × ~4 talkers × 50 frames/s × 4 s, with generous slack
    // for a loaded test machine.
    assert!(
        r.frames_received > 28 * 4 * 50,
        "{} frames",
        r.frames_received
    );
    assert!(r.percentile(0.99) < 500.0, "p99 {} ms", r.percentile(0.99));
}

/// Measurement run behind the defaults in docs/backend/crew-voice.md:
/// `VOICE_LOAD_BOTS=32 VOICE_LOAD_TALKERS=4 VOICE_LOAD_SECONDS=20 cargo test
/// -p groundstation_backend --release voice_load_report -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn voice_load_report() {
    let read = |name: &str, default: f64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let bots = read("VOICE_LOAD_BOTS", 32.0) as usize;
    let limits = floor::Limits {
        max_participants: bots,
        max_talkers: read("VOICE_LOAD_TALKERS", 4.0) as usize,
    };
    let r = voice_load(bots, limits, read("VOICE_LOAD_SECONDS", 20.0)).await;
    print_load("report", bots, limits, &r);
}
