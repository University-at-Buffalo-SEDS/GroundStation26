//! Full-call waiting, automatic-rejoin fences and administrator moderation
//! over real sockets (`moderation`, docs/backend/crew-voice.md "Moderation").
use super::tests::{Ws, frames_within, next_text, send_json, talk, tone};
use super::*;
use futures::StreamExt;
use tokio_tungstenite::tungstenite::Message as WsMessage;

struct Moderated {
    _root: crate::recording_export::tests::TestDirectory,
    app: Arc<AppState>,
    /// The station's database queue: audit rows arrive here.
    queue: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<crate::telemetry_db::DbQueueItem>>,
    address: std::net::SocketAddr,
    state: Arc<VoiceState>,
}

/// Accounts `bot0..bot{bots}` (token `bot{i}-token`) with voice; `bot0` is an
/// application administrator.
async fn moderated(bots: usize, max_participants: usize) -> Moderated {
    moderated_with(bots, max_participants, 1).await
}

/// As `moderated`, with `bot0..bot{admins}` administrators.
async fn moderated_with(bots: usize, max_participants: usize, admins: usize) -> Moderated {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let mut app = export_state(&root.0, true).await;
    let (queue_tx, queue) = tokio::sync::mpsc::channel(4);
    Arc::get_mut(&mut app).unwrap().db_queue_tx = queue_tx;
    let users: Vec<_> = (0..bots)
        .map(|i| {
            serde_json::json!({"username":format!("bot{i}"),
                "roles": if i < admins { vec!["admin"] } else { vec![] },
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
        for suffix in ["token", "second"] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,0,9999999999999)")
                .bind(crate::auth::session_row_key(&format!("bot{i}-{suffix}"))).bind(format!("bot{i}")).execute(&app.auth_db).await.unwrap();
        }
    }
    let (address, state) = serve(&app, max_participants).await;
    Moderated {
        _root: root,
        app,
        queue: tokio::sync::Mutex::new(queue),
        address,
        state,
    }
}

impl Moderated {
    /// The next audit row (station message) within two seconds.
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
    /// Rewrites the accounts file with these administrators.
    fn set_admins(&self, bots: usize, admins: &[usize]) {
        let users: Vec<_> = (0..bots)
            .map(|i| {
                serde_json::json!({"username":format!("bot{i}"),
                    "roles": if admins.contains(&i) { vec!["admin"] } else { vec![] },
                    "password":{"salt_b64":"","hash_b64":""},
                    "permissions":{"view_data":true,"voice_transmit":true}})
            })
            .collect();
        std::fs::write(
            self.app.auth.path(),
            serde_json::json!({ "users": users }).to_string(),
        )
        .unwrap();
    }
}

/// A voice station (fresh in-memory state) on `app`.
async fn serve(
    app: &Arc<AppState>,
    max_participants: usize,
) -> (std::net::SocketAddr, Arc<VoiceState>) {
    let limits = floor::Limits {
        max_participants,
        max_talkers: 4,
    };
    let state = Arc::new(VoiceState::new(
        app.clone(),
        Arc::new(VoiceHub::default()),
        limits,
    ));
    // The station's clock synced (the test host's).
    state.moderation.lock().unwrap().clock = moderation::Clock::Host;
    let router = router(state.clone()).with_state(app.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (address, state)
}

impl Moderated {
    /// The station restarts: a new voice state on the same database.
    async fn restart(&mut self) {
        let (address, state) = serve(&self.app, self.state.limits.max_participants).await;
        self.address = address;
        self.state = state;
    }
}

/// Opens a voice socket and sends `auth` with `extra` fields; returns the
/// first `joined`, `waiting` or `error` reply.
async fn auth(m: &Moderated, token: &str, extra: serde_json::Value) -> (Ws, serde_json::Value) {
    let mut ws = tokio_tungstenite::connect_async(format!("ws://{}/api/voice/ws", m.address))
        .await
        .unwrap()
        .0;
    let mut body = serde_json::json!({"type":"auth","token":token});
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    send_json(&mut ws, body).await;
    let reply = first_of(&mut ws, &["joined", "waiting", "error"]).await;
    (ws, reply)
}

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

async fn joined(m: &Moderated, i: usize) -> (Ws, u32) {
    let (ws, reply) = auth(m, &format!("bot{i}-token"), serde_json::json!({})).await;
    assert_eq!(reply["type"], "joined", "bot{i}: {reply}");
    (ws, reply["id"].as_u64().unwrap() as u32)
}

async fn moderate(m: &Moderated, as_bot: usize, body: serde_json::Value) -> reqwest::StatusCode {
    reqwest::Client::new()
        .post(format!("http://{}/api/voice/moderation", m.address))
        .bearer_auth(format!("bot{as_bot}-token"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
}

/// Whether the socket closes (after any messages) within `window`.
async fn closes_within(ws: &mut Ws, window: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => return false,
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(WsMessage::Close(_)))) => return true,
            Ok(Some(Ok(_))) => {}
        }
    }
}

#[test]
fn the_default_voice_call_holds_at_least_twenty_four() {
    // Rylan, 2026-12: the default cap stays 32.
    assert_eq!(floor::DEFAULT_MAX_PARTICIPANTS, 32);
    assert_eq!(floor::Limits::default().max_participants, 32);
    assert!(floor::MAX_PARTICIPANTS_RANGE.0 <= 24 && 24 <= floor::MAX_PARTICIPANTS_RANGE.1);
}

#[tokio::test]
async fn a_full_call_says_so_and_admits_a_waiting_client_when_a_place_frees() {
    let m = moderated(26, 24).await;
    let mut crowd = Vec::new();
    for i in 0..24 {
        crowd.push(joined(&m, i).await);
    }
    // Old clients and watches: refused, with the text watches retry on.
    let (_, refused) = auth(&m, "bot24-token", serde_json::json!({})).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "full");
    assert_eq!(
        refused["message"],
        "Voice channel is full (24 participants)"
    );
    assert_eq!(refused["participants"], 24);
    // A client that asks to wait (fresh join or rejoin) is told and kept.
    let (mut waiter, waiting) = auth(&m, "bot24-token", serde_json::json!({"wait":true})).await;
    assert_eq!(waiting["type"], "waiting");
    assert_eq!(waiting["reason"], "full");
    assert_eq!(waiting["message"], "Voice call is full (24/24)");
    assert_eq!(waiting["max_participants"], 24);
    // Nothing more is sent while the call stays full (no polling traffic).
    assert!(frames_or_text_within(&mut waiter, Duration::from_millis(1500)).await == 0);
    // A place frees: the waiter joins on the same socket, unprompted.
    drop(crowd.pop());
    let admitted = first_of(&mut waiter, &["joined"]).await;
    assert_eq!(admitted["max_participants"], 24);
}

async fn frames_or_text_within(ws: &mut Ws, window: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + window;
    let mut n = 0;
    while let Ok(Some(Ok(_))) = tokio::time::timeout_at(deadline, ws.next()).await {
        n += 1;
    }
    n
}

#[tokio::test]
async fn only_administrators_moderate_and_never_themselves() {
    let m = moderated(3, 32).await;
    let (_a, admin_id) = joined(&m, 0).await;
    let (_b, bob_id) = joined(&m, 1).await;
    let forbidden = moderate(&m, 1, serde_json::json!({"action":"mute","peer":admin_id})).await;
    assert_eq!(forbidden, reqwest::StatusCode::FORBIDDEN);
    let own = moderate(&m, 0, serde_json::json!({"action":"kick","peer":admin_id})).await;
    assert_eq!(own, reqwest::StatusCode::BAD_REQUEST);
    let gone = moderate(&m, 0, serde_json::json!({"action":"kick","peer":9999})).await;
    assert_eq!(gone, reqwest::StatusCode::NOT_FOUND);
    let ok = moderate(&m, 0, serde_json::json!({"action":"mute","peer":bob_id})).await;
    assert_eq!(ok, reqwest::StatusCode::OK);
}

#[tokio::test]
async fn administrators_cannot_moderate_each_other() {
    let m = moderated_with(3, 32, 2).await;
    let (_a, _) = joined(&m, 0).await;
    let (mut other, other_id) = joined(&m, 1).await;
    for body in [
        serde_json::json!({"action":"kick","peer":other_id}),
        serde_json::json!({"action":"mute","peer":other_id}),
        serde_json::json!({"action":"deafen","peer":other_id}),
        serde_json::json!({"action":"disable","peer":other_id,"minutes":5}),
        // Not in the call: the accounts file still says administrator.
        serde_json::json!({"action":"mute","user":"BOT1"}),
        serde_json::json!({"action":"disable","user":"bot1","minutes":5}),
    ] {
        assert_eq!(
            moderate(&m, 0, body.clone()).await,
            reqwest::StatusCode::FORBIDDEN,
            "{body}"
        );
    }
    // Nothing changed for the other administrator: still in the call.
    assert!(!closes_within(&mut other, Duration::from_millis(300)).await);
    assert!(
        m.state
            .moderation
            .lock()
            .unwrap()
            .flags("bot1")
            .eq(&moderation::Flags::default())
    );
    // Yourself, by any spelling, is refused too.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","user":"Bot0"})).await,
        reqwest::StatusCode::BAD_REQUEST
    );
    // A non-administrator is still moderated.
    let (_c, carl_id) = joined(&m, 2).await;
    assert_eq!(
        moderate(&m, 1, serde_json::json!({"action":"mute","peer":carl_id})).await,
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn a_server_mute_drops_the_audio_at_the_station_and_survives_a_rejoin() {
    let m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (mut bob, bob_id) = joined(&m, 1).await;
    let (mut carl, _) = joined(&m, 2).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    let notice = next_text(&mut bob, "moderation").await;
    assert_eq!(notice["muted"], true);
    // A client that ignores the notice still cannot talk: no floor, and its
    // frames are dropped at the station.
    talk(&mut bob, true).await;
    tone(&mut bob, 15).await;
    let heard = frames_within(&mut carl, Duration::from_millis(500)).await;
    assert!(heard.is_empty(), "{} frames reached carl", heard.len());
    // Leaving and rejoining does not undo it.
    drop(bob);
    let (mut bob, reply) = auth(&m, "bot1-token", serde_json::json!({"rejoin":true})).await;
    assert_eq!(reply["type"], "joined");
    assert_eq!(next_text(&mut bob, "moderation").await["muted"], true);
    talk(&mut bob, true).await;
    tone(&mut bob, 15).await;
    assert!(
        frames_within(&mut carl, Duration::from_millis(500))
            .await
            .is_empty()
    );
    // Only an administrator unmutes.
    let new_id = reply["id"].as_u64().unwrap();
    loop {
        let roster = next_text(&mut carl, "roster").await;
        if roster["peers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == new_id && p["admin_muted"] == true)
        {
            break;
        }
    }
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"unmute","user":"bot1"})).await,
        reqwest::StatusCode::OK
    );
    // (Asking to talk while muted was answered with the muted state again.)
    while next_text(&mut bob, "moderation").await["muted"] != false {}
    talk(&mut bob, true).await;
    assert_eq!(next_text(&mut bob, "floor").await["state"], "on_air");
    tone(&mut bob, 15).await;
    assert!(
        !frames_within(&mut carl, Duration::from_millis(500))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_deafened_participant_is_sent_no_audio_until_undeafened() {
    let m = moderated(4, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (mut bob, _) = joined(&m, 1).await;
    let (mut carl, carl_id) = joined(&m, 2).await;
    let (mut dan, _) = joined(&m, 3).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"deafen","peer":carl_id})).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(next_text(&mut carl, "moderation").await["deafened"], true);
    talk(&mut bob, true).await;
    assert_eq!(next_text(&mut bob, "floor").await["state"], "on_air");
    tone(&mut bob, 15).await;
    assert!(
        frames_within(&mut carl, Duration::from_millis(500))
            .await
            .is_empty()
    );
    assert!(
        !frames_within(&mut dan, Duration::from_millis(100))
            .await
            .is_empty()
    );
    assert_eq!(
        moderate(
            &m,
            0,
            serde_json::json!({"action":"undeafen","user":"bot2"})
        )
        .await,
        reqwest::StatusCode::OK
    );
    assert_eq!(next_text(&mut carl, "moderation").await["deafened"], false);
    tone(&mut bob, 15).await;
    assert!(
        !frames_within(&mut carl, Duration::from_millis(500))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_kick_beats_an_automatic_rejoin_but_not_a_join_by_hand() {
    let m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (mut bob, bob_id) = joined(&m, 1).await;
    // Bob is busy sending audio when the kick lands: the notice still
    // reaches him before the socket closes.
    talk(&mut bob, true).await;
    tone(&mut bob, 5).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"kick","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    let notice = first_of(&mut bob, &["error"]).await;
    assert_eq!(notice["code"], "kicked");
    assert_eq!(notice["message"], "Removed from the call by an admin");
    assert!(closes_within(&mut bob, Duration::from_secs(3)).await);
    // The race: a client that lost the notice reconnects on its own. Its
    // automatic rejoin is refused with the same reason, even waiting.
    let (_, raced) = auth(
        &m,
        "bot1-token",
        serde_json::json!({"rejoin":true,"wait":true}),
    )
    .await;
    assert_eq!(raced["type"], "error");
    assert_eq!(raced["code"], "kicked");
    // Another session of the same account was not kicked.
    let (_, other) = auth(&m, "bot1-second", serde_json::json!({"rejoin":true})).await;
    assert_eq!(other["type"], "joined");
    // Joining again by hand is allowed (a kick is not a ban) and ends the fence.
    let (_, manual) = auth(&m, "bot1-token", serde_json::json!({})).await;
    assert_eq!(manual["type"], "joined");
}

/// A voice watch token linked to the session `parent`.
async fn watch_of(m: &Moderated, parent: &str) -> String {
    let principal = m
        .app
        .auth
        .authorize_token(&m.app.auth_db, Some(parent), Permission::ViewData)
        .await
        .unwrap();
    let grant = m
        .app
        .auth
        .issue_watch_token(
            &m.app.auth_db,
            parent,
            &principal,
            "wrist",
            &[],
            true,
            |_| false,
        )
        .await
        .unwrap();
    assert!(grant.voice);
    grant.token
}

#[tokio::test]
async fn a_kick_holds_off_the_linked_watch_until_the_phone_joins_by_hand() {
    let m = moderated(3, 3).await;
    let watch = watch_of(&m, "bot1-token").await;
    let (_admin, _) = joined(&m, 0).await;
    let (mut phone, phone_id) = joined(&m, 1).await;
    let (mut wrist, joined_watch) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
    assert_eq!(joined_watch["device"], "watch", "{joined_watch}");
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"kick","peer":phone_id})).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(first_of(&mut phone, &["error"]).await["code"], "kicked");
    assert_eq!(first_of(&mut wrist, &["error"]).await["code"], "kicked");
    assert!(closes_within(&mut wrist, Duration::from_secs(3)).await);
    // A watch that missed the notice sends no rejoin flag; it is refused
    // anyway, waiting or not, and the reason is not one it retries on.
    for extra in [
        serde_json::json!({"codec":"opus"}),
        serde_json::json!({"codec":"opus","wait":true}),
    ] {
        let (_, refused) = auth(&m, &watch, extra).await;
        assert_eq!(refused["type"], "error");
        assert_eq!(refused["code"], "kicked");
        assert!(!refused["message"].as_str().unwrap().contains("full"));
    }
    // The phone joining by hand ends the fence for its watch too.
    let (_phone_again, _) = joined(&m, 1).await;
    // A full call still refuses the watch with the reason it retries on.
    let (mut bob2, _) = joined(&m, 2).await;
    let (_, full) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
    assert_eq!(full["code"], "full");
    assert!(full["message"].as_str().unwrap().contains("full"), "{full}");
    let _ = bob2.close(None).await;
    assert!(closes_within(&mut bob2, Duration::from_secs(3)).await);
    let admitted = loop {
        let (_ws, reply) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
        if reply["type"] == "joined" {
            break reply;
        }
        assert_eq!(reply["code"], "full", "{reply}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(admitted["device"], "watch");
}

#[tokio::test]
async fn a_disable_removes_blocks_and_lifts_early_admitting_the_waiter() {
    let m = moderated(3, 32).await;
    let (mut admin, _) = joined(&m, 0).await;
    let (mut bob, bob_id) = joined(&m, 1).await;
    assert_eq!(
        moderate(
            &m,
            0,
            serde_json::json!({"action":"disable","peer":bob_id,"minutes":10})
        )
        .await,
        reqwest::StatusCode::OK
    );
    let notice = first_of(&mut bob, &["error"]).await;
    assert_eq!(notice["code"], "disabled");
    assert_eq!(notice["message"], "Voice disabled for 10 min by an admin");
    assert!(closes_within(&mut bob, Duration::from_secs(3)).await);
    // The administrator sees who is disabled and for how long.
    let list = loop {
        let list = first_of(&mut admin, &["moderation_list"]).await;
        if list["disabled"].as_array().is_some_and(|d| !d.is_empty()) {
            break list;
        }
    };
    let entry = &list["disabled"][0];
    assert_eq!(entry["user"], "bot1");
    let left = entry["remaining_ms"].as_u64().unwrap();
    assert!(left <= 600_000 && left > 590_000, "{left}");
    // Without waiting: refused. Waiting: held, told why.
    let (_, refused) = auth(&m, "bot1-token", serde_json::json!({"rejoin":true})).await;
    assert_eq!(refused["code"], "disabled");
    let (mut waiter, waiting) = auth(
        &m,
        "bot1-token",
        serde_json::json!({"rejoin":true,"wait":true}),
    )
    .await;
    assert_eq!(waiting["type"], "waiting");
    assert_eq!(waiting["reason"], "disabled");
    // Lifted early: the waiter joins at once.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"enable","user":"bot1"})).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(first_of(&mut waiter, &["joined"]).await["type"], "joined");
}

#[tokio::test]
async fn a_disable_expires_on_its_own_and_the_waiter_joins_without_polling() {
    let m = moderated(2, 32).await;
    m.state.moderation.lock().unwrap().disable(
        "bot1",
        std::time::Instant::now() + Duration::from_millis(700),
        "bot0",
    );
    let (mut waiter, waiting) = auth(&m, "bot1-token", serde_json::json!({"wait":true})).await;
    assert_eq!(waiting["reason"], "disabled");
    let started = std::time::Instant::now();
    assert_eq!(first_of(&mut waiter, &["joined"]).await["type"], "joined");
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn mutes_deafens_and_disables_survive_a_station_restart() {
    let mut m = moderated(4, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (_b, bob_id) = joined(&m, 1).await;
    let (_c, carl_id) = joined(&m, 2).await;
    let (_d, dan_id) = joined(&m, 3).await;
    for body in [
        serde_json::json!({"action":"mute","peer":bob_id}),
        serde_json::json!({"action":"deafen","peer":carl_id}),
        serde_json::json!({"action":"disable","peer":dan_id,"minutes":10}),
    ] {
        assert_eq!(moderate(&m, 0, body).await, reqwest::StatusCode::OK);
    }
    m.restart().await;
    // Bob is still muted and Carl deafened when they join again.
    let (mut bob, joined_bob) = auth(&m, "bot1-token", serde_json::json!({})).await;
    assert_eq!(joined_bob["type"], "joined");
    let state = first_of(&mut bob, &["moderation"]).await;
    assert_eq!(state["muted"], true);
    let (mut carl, _) = auth(&m, "bot2-token", serde_json::json!({})).await;
    assert_eq!(first_of(&mut carl, &["moderation"]).await["deafened"], true);
    // Dan is still disabled, with the same end (not a fresh 10 minutes).
    let (_, refused) = auth(&m, "bot3-token", serde_json::json!({})).await;
    assert_eq!(refused["code"], "disabled");
    let left = refused["remaining_ms"].as_u64().unwrap();
    assert!(left <= 600_000 && left > 580_000, "{left}");
    // A lift is stored too: after another restart Dan joins.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"enable","user":"bot3"})).await,
        reqwest::StatusCode::OK
    );
    m.restart().await;
    let (_, dan) = auth(&m, "bot3-token", serde_json::json!({})).await;
    assert_eq!(dan["type"], "joined");
}

#[tokio::test]
async fn a_disable_that_ends_while_the_station_is_down_does_not_come_back() {
    let mut m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (_b, bob_id) = joined(&m, 1).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        moderate(
            &m,
            0,
            serde_json::json!({"action":"disable","user":"bot1","minutes":5})
        )
        .await,
        reqwest::StatusCode::OK
    );
    // The station is down past the end of the disable.
    sqlx::query("UPDATE voice_moderation SET disabled_until_ms=? WHERE username='bot1'")
        .bind(moderation_store::now_ms() - 1_000)
        .execute(&m.app.auth_db)
        .await
        .unwrap();
    m.restart().await;
    let (mut bob, joined_bob) = auth(&m, "bot1-token", serde_json::json!({})).await;
    assert_eq!(joined_bob["type"], "joined", "{joined_bob}");
    // The mute was not lost with it.
    assert_eq!(first_of(&mut bob, &["moderation"]).await["muted"], true);
    // Pruned at load: the row keeps only the mute.
    let row: (bool, Option<i64>) = sqlx::query_as(
        "SELECT muted, disabled_until_ms FROM voice_moderation WHERE username='bot1'",
    )
    .fetch_one(&m.app.auth_db)
    .await
    .unwrap();
    assert_eq!(row, (true, None));
}

#[tokio::test]
async fn without_a_synced_clock_a_stored_disable_holds_until_the_clock_can_judge_it() {
    let mut m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    for user in ["bot1", "bot2"] {
        assert_eq!(
            moderate(
                &m,
                0,
                serde_json::json!({"action":"disable","user":user,"minutes":5})
            )
            .await,
            reqwest::StatusCode::OK
        );
    }
    // By real time both ended while the station was down.
    sqlx::query("UPDATE voice_moderation SET disabled_until_ms=?")
        .bind(moderation_store::now_ms() - 1_000)
        .execute(&m.app.auth_db)
        .await
        .unwrap();
    // The Pi boots with no real-time clock: not synced yet.
    m.restart().await;
    m.state.moderation.lock().unwrap().clock = moderation::Clock::Unsynced;
    let (_, refused) = auth(&m, "bot1-token", serde_json::json!({})).await;
    assert_eq!(refused["code"], "disabled", "{refused}");
    // Administrators see why, and the stored end.
    let (mut admin, _) = joined(&m, 0).await;
    let list = first_of(&mut admin, &["moderation_list"]).await;
    let entry = list["disabled"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["user"] == "bot1")
        .unwrap()
        .clone();
    assert_eq!(entry["clock_synced"], false);
    assert!(
        entry["note"]
            .as_str()
            .unwrap()
            .ends_with("(clock not yet synced)")
    );
    // An administrator can lift one meanwhile.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"enable","user":"bot2"})).await,
        reqwest::StatusCode::OK
    );
    let (_c, carl) = auth(&m, "bot2-token", serde_json::json!({})).await;
    assert_eq!(carl["type"], "joined", "{carl}");
    // The clock syncs: the ended disable is judged and gone.
    m.state.moderation.lock().unwrap().clock = moderation::Clock::Host;
    let (_b, bob) = auth(&m, "bot1-token", serde_json::json!({})).await;
    assert_eq!(bob["type"], "joined", "{bob}");
}

#[tokio::test]
async fn a_renewed_session_on_the_kicked_device_cannot_rejoin_past_the_kick() {
    let m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (_b, joined_bob) = auth(&m, "bot1-token", serde_json::json!({"device":"phone-1"})).await;
    let bob_id = joined_bob["id"].as_u64().unwrap();
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"kick","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    // The same device with a renewed session (another token): still kicked.
    let (_, renewed) = auth(
        &m,
        "bot1-second",
        serde_json::json!({"device":"phone-1","rejoin":true}),
    )
    .await;
    assert_eq!(renewed["code"], "kicked", "{renewed}");
    // Another device of the account is not held off.
    let (_l, laptop) = auth(
        &m,
        "bot1-second",
        serde_json::json!({"device":"laptop-1","rejoin":true}),
    )
    .await;
    assert_eq!(laptop["type"], "joined", "{laptop}");
    // A join by hand on the kicked device lifts it.
    let (_h, by_hand) = auth(&m, "bot1-second", serde_json::json!({"device":"phone-1"})).await;
    assert_eq!(by_hand["type"], "joined", "{by_hand}");
}

#[tokio::test]
async fn disabled_accounts_waiting_never_take_places_from_full_call_waiters() {
    // A call of two, full; the lobby for it holds two.
    let m = moderated(7, 2).await;
    let (_admin, _) = joined(&m, 0).await;
    let (_full, _) = joined(&m, 6).await;
    let mut held = Vec::new();
    for user in ["bot1", "bot2", "bot3"] {
        assert_eq!(
            moderate(
                &m,
                0,
                serde_json::json!({"action":"disable","user":user,"minutes":5})
            )
            .await,
            reqwest::StatusCode::OK
        );
        let (ws, reply) = auth(
            &m,
            &format!("{user}-token"),
            serde_json::json!({"wait":true}),
        )
        .await;
        assert_eq!(reply["reason"], "disabled", "{reply}");
        held.push(ws);
    }
    // Both full-call places are still there.
    for user in ["bot4", "bot5"] {
        let (ws, reply) = auth(
            &m,
            &format!("{user}-token"),
            serde_json::json!({"wait":true}),
        )
        .await;
        assert_eq!(reply["reason"], "full", "{reply}");
        held.push(ws);
    }
}

#[tokio::test]
async fn an_account_named_in_any_case_is_the_same_account_and_an_unknown_one_is_refused() {
    let m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","user":"BOT1"})).await,
        reqwest::StatusCode::OK
    );
    assert_eq!(
        m.audit_row().await.as_deref(),
        Some("Voice moderation: bot0 muted bot1 in voice chat")
    );
    // bot1 joins: muted, whatever case the administrator typed.
    let (mut bob, _) = joined(&m, 1).await;
    assert_eq!(first_of(&mut bob, &["moderation"]).await["muted"], true);
    // Listed with the accounts file's spelling.
    let list = m.state.moderation.lock().unwrap().restricted_list();
    assert_eq!(list[0]["user"], "bot1");
    // Undone by another spelling too.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"unmute","user":"Bot1"})).await,
        reqwest::StatusCode::OK
    );
    assert!(!m.state.moderation.lock().unwrap().flags("bot1").muted);
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","user":"nobody"})).await,
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_administrators_watch_is_an_administrator_and_moderation_fails_closed() {
    let m = moderated_with(3, 32, 2).await;
    let watch = watch_of(&m, "bot1-token").await;
    let (mut admin, _) = joined(&m, 0).await;
    let (mut wrist, joined_watch) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
    let watch_id = joined_watch["id"].as_u64().unwrap();
    // The watch of administrator bot1 is marked so in the roster and refused.
    let row = loop {
        let roster = first_of(&mut admin, &["roster"]).await;
        if let Some(row) = roster["peers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == watch_id)
        {
            break row.clone();
        }
    };
    assert_eq!(row["admin"], true);
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"kick","peer":watch_id})).await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert!(!closes_within(&mut wrist, Duration::from_millis(300)).await);
    // The accounts file cannot be read: no moderation at all, not even of
    // a non-administrator (fail closed).
    // A participant held in the call map directly: a connected one would
    // be dropped by its own 1 s re-authorization once the file is broken,
    // racing this check.
    let carl_id = 9_999;
    {
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let (ctl, _) = tokio::sync::mpsc::channel(1);
        m.state.peers.lock().await.insert(
            carl_id,
            Peer {
                name: "bot2".into(),
                account: "bot2".into(),
                server_muted: false,
                deafened: false,
                wants_since: None,
                on_air_since: None,
                priority: false,
                account_admin: false,
                last_voiced: std::time::Instant::now(),
                floor_sent: FloorState::Idle,
                radio_enabled: false,
                codec: Codec::Opus,
                group: "carl-group".into(),
                device_fence: None,
                watch: false,
                active_since: None,
                held: false,
                tx,
                ctl,
            },
        );
    }
    std::fs::write(m.app.auth.path(), "{not json").unwrap();
    for request in [
        moderation::Request {
            action: moderation::Action::Mute,
            peer: Some(carl_id),
            user: None,
            minutes: None,
        },
        moderation::Request {
            action: moderation::Action::Mute,
            peer: None,
            user: Some("bot2".into()),
            minutes: None,
        },
    ] {
        let refused = moderation::apply(&m.state, "bot0", request, std::time::Instant::now())
            .await
            .err()
            .unwrap();
        assert_eq!(refused.0, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    }
}

#[tokio::test]
async fn a_promoted_account_loses_its_mute_and_a_kick_fence_at_once() {
    let m = moderated(3, 32).await;
    let watch = watch_of(&m, "bot1-token").await;
    let (_admin, _) = joined(&m, 0).await;
    let (mut bob, bob_id) = joined(&m, 1).await;
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"mute","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    loop {
        if first_of(&mut bob, &["moderation"]).await["muted"] == true {
            break;
        }
    }
    // Promoted while in the call: unmuted within the 1 s tick.
    m.set_admins(3, &[0, 1]);
    loop {
        if first_of(&mut bob, &["moderation"]).await["muted"] == false {
            break;
        }
    }
    // Demoted again: the account's mute applies again.
    m.set_admins(3, &[0]);
    loop {
        if first_of(&mut bob, &["moderation"]).await["muted"] == true {
            break;
        }
    }
    // Kicked (with its watch fence), then promoted: the watch is let in.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"kick","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    let (_, refused) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
    assert_eq!(refused["code"], "kicked");
    m.set_admins(3, &[0, 1]);
    let (_w, admitted) = auth(&m, &watch, serde_json::json!({"codec":"opus"})).await;
    assert_eq!(admitted["type"], "joined", "{admitted}");
}

#[tokio::test]
async fn every_action_and_refusal_is_audited_even_with_a_busy_queue() {
    let m = moderated(3, 32).await;
    let (_admin, _) = joined(&m, 0).await;
    let (_b, bob_id) = joined(&m, 1).await;
    // The queue is three-quarters full: the row waits in the audit buffer
    // until the queue is at most half full (here: drained by `audit_row`).
    for _ in 0..3 {
        m.app
            .db_queue_tx
            .try_send(crate::telemetry_db::DbQueueItem::Write(
                crate::telemetry_db::DbWrite::FlightState {
                    timestamp_ms: 0,
                    state_code: 0,
                },
            ))
            .unwrap();
    }
    assert!(!crate::settings_access::audit_queue_has_room(
        &m.app.db_queue_tx
    ));
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"deafen","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    // Not added to the busy queue.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(m.app.db_queue_tx.capacity(), 1);
    assert_eq!(
        m.audit_row().await.as_deref(),
        Some("Voice moderation: bot0 deafened bot1 in voice chat")
    );
    // A repeat changes nothing and writes no second row.
    assert_eq!(
        moderate(&m, 0, serde_json::json!({"action":"deafen","peer":bob_id})).await,
        reqwest::StatusCode::OK
    );
    // A refused attempt by a non-administrator is audited.
    assert_eq!(
        moderate(&m, 1, serde_json::json!({"action":"mute","user":"bot0"})).await,
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        m.audit_row().await.as_deref(),
        Some("Voice moderation refused: bot1 is not an administrator")
    );
    assert_eq!(m.audit_row().await, None);
}

#[tokio::test]
async fn the_caller_is_authorized_before_the_body_is_read() {
    let m = moderated(2, 32).await;
    let anonymous = reqwest::Client::new()
        .post(format!("http://{}/api/voice/moderation", m.address))
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(anonymous, reqwest::StatusCode::UNAUTHORIZED);
    let admin = reqwest::Client::new()
        .post(format!("http://{}/api/voice/moderation", m.address))
        .bearer_auth("bot0-token")
        .body("{not json")
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(admin, reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn one_account_keeps_at_most_four_connections_waiting() {
    // A call of five, full; the lobby holds five overall.
    let m = moderated(9, 5).await;
    let mut full = Vec::new();
    for i in 4..9 {
        full.push(joined(&m, i).await);
    }
    let mut waiting = Vec::new();
    for _ in 0..LOBBY_PER_ACCOUNT {
        let (ws, reply) = auth(&m, "bot1-token", serde_json::json!({"wait":true})).await;
        assert_eq!(reply["type"], "waiting");
        waiting.push(ws);
    }
    let (_, refused) = auth(&m, "bot1-token", serde_json::json!({"wait":true})).await;
    assert_eq!(refused["code"], "full");
    // Another account still waits.
    let (_carl, carl) = auth(&m, "bot2-token", serde_json::json!({"wait":true})).await;
    assert_eq!(carl["type"], "waiting");
}

#[tokio::test]
async fn a_failed_first_load_is_tried_again() {
    let m = moderated(2, 32).await;
    // The first load fails (the name is taken by a view).
    sqlx::query("CREATE VIEW voice_moderation AS SELECT 1 AS x")
        .execute(&m.app.auth_db)
        .await
        .unwrap();
    let (_admin, _) = joined(&m, 0).await;
    assert!(m.state.loaded.get().is_none(), "a failed load is not kept");
    sqlx::query("DROP VIEW voice_moderation")
        .execute(&m.app.auth_db)
        .await
        .unwrap();
    // The next attempt comes after the retry wait.
    tokio::time::sleep(LOAD_RETRY + Duration::from_millis(100)).await;
    moderation_store::save(
        &m.state,
        "bot1",
        Some(moderation::Stored {
            name: "bot1".into(),
            muted: true,
            ..Default::default()
        }),
    )
    .await;
    let (mut bob, _) = joined(&m, 1).await;
    assert_eq!(first_of(&mut bob, &["moderation"]).await["muted"], true);
}

#[tokio::test]
async fn a_flood_of_refused_requests_never_fills_the_database_queue_or_delays_launch() {
    let m = moderated(3, 32).await;
    let client = reqwest::Client::new();
    // 64 at once: past the budget of 10, within a listen backlog of 128
    // (macOS resets connections past it).
    let floods = (0..64).map(|_| {
        client
            .post(format!("http://{}/api/voice/moderation", m.address))
            .bearer_auth("bot1-token")
            .json(&serde_json::json!({"action":"mute","user":"bot2"}))
            .send()
    });
    // The queue's free room, sampled throughout the flood.
    let sampling = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let sampler = {
        let tx = m.app.db_queue_tx.clone();
        let sampling = sampling.clone();
        tokio::spawn(async move {
            let mut least = tx.capacity();
            while sampling.load(std::sync::atomic::Ordering::Relaxed) {
                least = least.min(tx.capacity());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            least
        })
    };
    let statuses: Vec<_> = futures::future::join_all(floods)
        .await
        .into_iter()
        .map(|r| r.unwrap().status())
        .collect();
    tokio::time::sleep(Duration::from_millis(400)).await;
    sampling.store(false, std::sync::atomic::Ordering::Relaxed);
    let least = sampler.await.unwrap();
    let refused = statuses
        .iter()
        .filter(|s| **s == reqwest::StatusCode::FORBIDDEN)
        .count();
    let limited = statuses
        .iter()
        .filter(|s| **s == reqwest::StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert!(refused <= 11, "{refused} refused past the burst");
    assert_eq!(refused + limited, 64);
    assert!(limited >= 50, "{limited} rate limited");
    // At most the one collapsed row reached the queue: it never got past
    // half full, and Launch's recorder command goes in at once.
    let max = m.app.db_queue_tx.max_capacity();
    assert!(least * 2 >= max, "queue room fell to {least} of {max}");
    let started = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_millis(20),
        m.app
            .db_queue_tx
            .send(crate::telemetry_db::DbQueueItem::Control(
                crate::telemetry_db::RecordingCommand::StartNow,
            )),
    )
    .await
    .expect("StartNow waited for the queue")
    .unwrap();
    assert!(started.elapsed() < Duration::from_millis(20));
    assert_eq!(
        m.audit_row().await.as_deref(),
        Some("Voice moderation refused: bot1 is not an administrator")
    );
    assert_eq!(m.audit_row().await, None, "refusals collapse into one row");
}

#[tokio::test]
async fn a_table_from_before_the_name_column_is_upgraded() {
    let m = moderated(2, 32).await;
    sqlx::query(
        "CREATE TABLE voice_moderation (username TEXT PRIMARY KEY, muted INTEGER NOT NULL,
         deafened INTEGER NOT NULL, disabled_until_ms INTEGER, disabled_by TEXT NOT NULL DEFAULT '')",
    )
    .execute(&m.app.auth_db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO voice_moderation VALUES ('bot1', 1, 0, NULL, '')")
        .execute(&m.app.auth_db)
        .await
        .unwrap();
    let (mut bob, _) = joined(&m, 1).await;
    assert!(m.state.loaded.get().is_some());
    assert_eq!(first_of(&mut bob, &["moderation"]).await["muted"], true);
}

#[tokio::test]
async fn a_database_that_refuses_writes_still_loads_and_moderation_works_unsaved() {
    let m = moderated(3, 32).await;
    for statement in [
        "CREATE TABLE voice_moderation (username TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
         muted INTEGER NOT NULL, deafened INTEGER NOT NULL, disabled_until_ms INTEGER,
         disabled_by TEXT NOT NULL DEFAULT '')",
        "INSERT INTO voice_moderation VALUES ('bot1', 'bot1', 1, 0, NULL, '')",
        // An ended disable: pruning it would need a write.
        "INSERT INTO voice_moderation VALUES ('bot2', 'bot2', 0, 0, 1, 'bot0')",
        "CREATE TRIGGER no_insert BEFORE INSERT ON voice_moderation BEGIN SELECT RAISE(ABORT, 'read-only'); END",
        "CREATE TRIGGER no_update BEFORE UPDATE ON voice_moderation BEGIN SELECT RAISE(ABORT, 'read-only'); END",
        "CREATE TRIGGER no_delete BEFORE DELETE ON voice_moderation BEGIN SELECT RAISE(ABORT, 'read-only'); END",
    ] {
        sqlx::query(statement)
            .execute(&m.app.auth_db)
            .await
            .unwrap();
    }
    // Loaded from the reads alone: the stored mute applies, the ended
    // disable does not.
    let (_admin, _) = joined(&m, 0).await;
    let (mut bob, bob_id) = joined(&m, 1).await;
    assert!(m.state.loaded.get().is_some());
    assert_eq!(first_of(&mut bob, &["moderation"]).await["muted"], true);
    let (_carl, _) = joined(&m, 2).await;
    // A moderation action applies in memory and says it was not saved.
    let reply: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{}/api/voice/moderation", m.address))
        .bearer_auth("bot0-token")
        .json(&serde_json::json!({"action":"deafen","peer":bob_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["saved"], false);
    assert!(
        reply["summary"]
            .as_str()
            .unwrap()
            .ends_with(moderation::NOT_SAVED),
        "{reply}"
    );
    loop {
        if first_of(&mut bob, &["moderation"]).await["deafened"] == true {
            break;
        }
    }
    assert_eq!(
        m.audit_row().await.as_deref(),
        Some(
            format!(
                "Voice moderation: bot0 deafened bot1 in voice chat{}",
                moderation::NOT_SAVED
            )
            .as_str()
        )
    );
}
