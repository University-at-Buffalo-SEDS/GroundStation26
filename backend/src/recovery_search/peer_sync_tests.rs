//! A primary and a paired RRLS in one process: phones on either station,
//! signed frames carried by a link that can drop, lose replies or go away
//! (takeover).
use super::runtime::{Observer, respond};
use super::wire::{self, Body, Frame};
use super::*;
use crate::auth::{CalibrationAccess, CommandAccess, Permissions, StreamRole};
use ring::signature::Ed25519KeyPair;

const T0: i64 = 1_767_225_600_000;
const SESSION: u32 = 42;
const INSTALLATION: &str = "search-test";

fn principal(user: &str, admin: bool, commands: bool) -> AuthPrincipal {
    AuthPrincipal {
        roles: if admin {
            vec![StreamRole::Admin]
        } else {
            Vec::new()
        },
        username: Some(user.into()),
        permissions: Permissions {
            view_data: true,
            send_commands: commands,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: CommandAccess::default(),
        calibration_access: CalibrationAccess::default(),
    }
}

/// The primary's accounts: `root` is an administrator there, `eve` is not
/// (whatever the RRLS thinks), `mallory` does not exist.
fn primary_account(user: &str) -> Option<AuthPrincipal> {
    match user.to_lowercase().as_str() {
        "mallory" => None,
        "root" => Some(principal("root", true, true)),
        name => Some(principal(name, false, name == "lead")),
    }
}

struct Pair {
    primary: Arc<AppState>,
    rrls: Arc<AppState>,
    key: Ed25519KeyPair,
    observer: Observer,
    /// Mesh clock (ms) of the RRLS worker.
    now: u64,
    /// Wall clock the primary applies at.
    wall: i64,
    up: bool,
    lose_replies: bool,
    frames: usize,
    max_frame: usize,
}

impl Pair {
    async fn new() -> Self {
        Self {
            primary: crate::state::tests::test_app_state().await,
            rrls: crate::state::tests::test_app_state().await,
            key: Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap(),
            observer: Observer::new(),
            now: 1_000_000,
            wall: T0,
            up: true,
            lose_replies: false,
            frames: 0,
            max_frame: 0,
        }
    }

    /// One worker cycle, a few seconds later.
    fn step(&mut self) {
        self.now += 6_000;
        let mut sent = None;
        self.observer
            .poll(
                &self.rrls.recovery_search,
                &self.key,
                INSTALLATION,
                SESSION,
                self.now,
                false,
                |f| {
                    sent = Some(f.to_vec());
                    true
                },
            )
            .unwrap();
        let Some(sync) = sent else { return };
        self.max_frame = self.max_frame.max(sync.len());
        if !self.up {
            return;
        }
        let (reply, _) = respond(
            &self.primary.recovery_search,
            &self.key,
            INSTALLATION,
            SESSION,
            &sync,
            primary_account,
            self.wall,
            false,
        )
        .unwrap();
        self.frames += 1;
        self.max_frame = self.max_frame.max(reply.len());
        if self.lose_replies {
            return;
        }
        self.observer
            .receive(&self.rrls.recovery_search, &self.key, INSTALLATION, &reply)
            .unwrap();
    }

    /// Exchanges until both sides have nothing more to say.
    fn settle(&mut self) {
        for _ in 0..40 {
            self.step();
        }
    }
}

fn opt(state: &AppState, user: &str, device: &str, now: i64) -> String {
    let body = json!({"device_id": device, "device_name": format!("{user} phone"), "platform": "ios", "sharing": true});
    opt_in(
        state,
        &principal(user, false, false),
        body.to_string().as_bytes(),
        now,
    )
    .expect("opt in")["opt_in_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A walk at x through y = 0..200 m, one fix per 5 m from `t0`.
fn walk(state: &AppState, id: &str, device: &str, x: f64, seq0: u64, t0: i64) -> Vec<u8> {
    let frame = coverage::Frame::new(31.758, -102.046);
    let session = state
        .recovery_search
        .inner
        .lock()
        .unwrap()
        .session
        .session_id
        .clone();
    let points: Vec<Value> = (0..=40)
        .map(|i| {
            let (lat, lon) = frame.to_geo(x, i as f64 * 5.0);
            json!({"seq": seq0 + i, "t_ms": t0 + i as i64 * 4_000, "lat": lat, "lon": lon, "acc_m": 5.0})
        })
        .collect();
    json!({"v": 1, "session_id": session, "opt_in_id": id, "device_id": device, "points": points})
        .to_string()
        .into_bytes()
}

fn upload_as(state: &AppState, user: &str, batch: &[u8], now: i64) -> Value {
    upload(
        state,
        &principal(user, false, false),
        batch,
        Instant::now(),
        now,
    )
    .expect("upload")
}

fn points_of(state: &AppState, user: &str) -> u64 {
    state.recovery_search.searched_area()["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == user)
        .map_or(0, |u| u["points"].as_u64().unwrap())
}

fn session_of(state: &AppState) -> Option<String> {
    state
        .recovery_search
        .inner
        .lock()
        .unwrap()
        .session
        .session_id
        .clone()
}

/// Both stations show the same searched area (users, fixes, colours; areas
/// within rounding of the 1e-7° coordinates on the link).
fn same_layer(pair: &Pair) {
    let (a, b) = (
        pair.primary.recovery_search.searched_area(),
        pair.rrls.recovery_search.searched_area(),
    );
    assert_eq!(a["session_id"], b["session_id"]);
    let (ua, ub) = (
        a["users"].as_array().unwrap(),
        b["users"].as_array().unwrap(),
    );
    assert_eq!(ua.len(), ub.len(), "{a}\n{b}");
    for (x, y) in ua.iter().zip(ub) {
        for field in ["id", "username", "color", "points", "devices"] {
            assert_eq!(x[field], y[field], "{field}: {x} vs {y}");
        }
        let (m, n) = (
            x["area_m2"].as_f64().unwrap(),
            y["area_m2"].as_f64().unwrap(),
        );
        assert!((m - n).abs() <= 0.01 * m.max(1.0), "{m} vs {n}");
    }
}

async fn running() -> Pair {
    let mut pair = Pair::new().await;
    start(
        &pair.primary,
        &principal("lead", false, true),
        br#"{"swath_width_m": 30}"#,
        T0,
    )
    .unwrap();
    pair.settle();
    pair
}

#[test]
fn frames_round_trip_and_refuse_tampering() {
    let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let other = Ed25519KeyPair::from_seed_unchecked(&[8; 32]).unwrap();
    let frame = Frame {
        session: SESSION,
        nonce: 9,
        body: Body::Sync(wire::SyncBody {
            search: 5,
            cursor: 77,
            groups: vec![wire::Group {
                id: [1, 2, 3, 4, 5, 6],
                meta: Some(wire::Meta {
                    username: "alice".into(),
                    device_id: "dev-a".into(),
                    name: "alice phone".into(),
                    platform: "ios".into(),
                    color: 2,
                    sharing: true,
                    swath_width_m: Some(20.0),
                    opted_in_ms: Some(T0),
                    opted_out_ms: None,
                    opt_in_id: Some("abc".into()),
                }),
                fixes: vec![
                    wire::Fix {
                        seq: 3,
                        t_ms: T0 + 5,
                        lat: 31.7581234,
                        lon: -102.0461234,
                        acc_m: Some(4.0),
                    },
                    wire::Fix {
                        seq: 4,
                        t_ms: T0 + 4_005,
                        lat: 31.7581634,
                        lon: -102.0461034,
                        acc_m: None,
                    },
                ],
            }],
            clears: vec![wire::WireClear {
                id: 11,
                scope: Scope::Device("alice:dev-a".into()),
                before_ms: i64::MAX,
                at_ms: T0,
                by: "alice".into(),
            }],
        }),
    };
    let sealed = wire::seal(&key, INSTALLATION, &frame).unwrap();
    assert!(wire::recognizes(&sealed));
    assert_eq!(wire::open(&key, INSTALLATION, &sealed).unwrap(), frame);
    // Two fixes, metadata and a clear stay small.
    assert!(sealed.len() < 200, "{}", sealed.len());
    assert!(
        wire::open(&other, INSTALLATION, &sealed).is_err(),
        "another key"
    );
    assert!(wire::open(&key, "other-installation", &sealed).is_err());
    let mut flipped = sealed.clone();
    flipped[20] ^= 1;
    assert!(wire::open(&key, INSTALLATION, &flipped).is_err());
    let mut tail = sealed.clone();
    tail.push(0);
    assert!(wire::open(&key, INSTALLATION, &tail).is_err());
}

#[tokio::test]
async fn the_rrls_follows_the_primary_search_and_refuses_to_run_its_own() {
    let mut pair = running().await;
    assert_eq!(session_of(&pair.rrls), session_of(&pair.primary));
    let shown = status(&pair.rrls, &principal("lead", false, true), None);
    assert_eq!(shown["active"], true);
    assert_eq!(shown["settings"]["swath_width_m"], 30.0);
    assert_eq!(shown["primary_link"]["following"], true);
    assert_eq!(shown["primary_link"]["linked"], true);
    assert!(status(&pair.primary, &principal("lead", false, true), None)["primary_link"].is_null());
    let refused = stop(&pair.rrls, &principal("lead", false, true), T0 + 1).unwrap_err();
    assert_eq!(refused.1, "primary_owns_search");
    // The primary's area and stop come across; a new search replaces the old.
    let area = json!({"target": {"polygon": [[31.758, -102.046], [31.759, -102.046], [31.759, -102.045]], "label": "area"}});
    update_settings(
        &pair.primary,
        &principal("lead", false, true),
        area.to_string().as_bytes(),
        T0 + 2,
    )
    .unwrap();
    stop(&pair.primary, &principal("lead", false, true), T0 + 3).unwrap();
    pair.settle();
    let s = status(&pair.rrls, &principal("x", false, false), None);
    assert_eq!(s["active"], false);
    assert_eq!(s["target"]["label"], "area");
    let old = session_of(&pair.rrls);
    start(&pair.primary, &principal("lead", false, true), b"", T0 + 10).unwrap();
    pair.settle();
    assert_ne!(session_of(&pair.rrls), old);
    assert_eq!(session_of(&pair.rrls), session_of(&pair.primary));
    assert!(pair.max_frame <= wire::MAX_WIRE);
}

#[tokio::test]
async fn a_phone_on_the_rrls_reaches_the_primary_and_both_show_one_layer() {
    let mut pair = running().await;
    // Alice's phone is on the RRLS, Bob's on the primary.
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    let b = opt(&pair.primary, "bob", "dev-b", T0 + 1_000);
    upload_as(
        &pair.primary,
        "bob",
        &walk(&pair.primary, &b, "dev-b", 100.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    // Mallory has an account on the RRLS only: the primary refuses her.
    let m = opt(&pair.rrls, "mallory", "dev-m", T0 + 1_000);
    upload_as(
        &pair.rrls,
        "mallory",
        &walk(&pair.rrls, &m, "dev-m", 50.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pair.wall = T0 + 400_000;
    pair.settle();
    assert_eq!(points_of(&pair.primary, "alice"), 41);
    assert_eq!(points_of(&pair.rrls, "bob"), 41);
    assert_eq!(points_of(&pair.primary, "mallory"), 0);
    // Once Mallory deletes her local track the two layers are the same.
    let gone = json!({"device_id": "dev-m", "device_name": "m", "sharing": false, "delete_my_track": true});
    opt_in(
        &pair.rrls,
        &principal("mallory", false, false),
        gone.to_string().as_bytes(),
        T0 + 400_001,
    )
    .unwrap();
    pair.settle();
    same_layer(&pair);
    // The primary keeps Alice sharing, with the opt-in id her phone uses.
    let primary = pair.primary.recovery_search.inner.lock().unwrap();
    let alice = &primary.session.searchers[&key_of("alice", "dev-a")];
    assert!(alice.sharing && alice.points.values().all(|p| p.peer));
    assert_eq!(alice.opt_in_id.as_deref(), Some(a.as_str()));
    drop(primary);
    // A repeat of everything changes nothing.
    pair.rrls
        .recovery_search
        .inner
        .lock()
        .unwrap()
        .session
        .peer
        .forwarded = 0;
    pair.settle();
    assert_eq!(points_of(&pair.primary, "alice"), 41);
    // Opting out at the RRLS reaches the primary.
    let out = json!({"device_id": "dev-a", "device_name": "alice phone", "sharing": false});
    opt_in(
        &pair.rrls,
        &principal("alice", false, false),
        out.to_string().as_bytes(),
        T0 + 500_000,
    )
    .unwrap();
    pair.settle();
    let s = status(&pair.primary, &principal("x", false, false), None);
    assert_eq!(s["stats"]["sharing"], 1, "only Bob");
    assert!(pair.frames > 0 && pair.max_frame <= wire::MAX_WIRE);
}

#[tokio::test]
async fn the_rrls_buffers_while_the_link_is_down_and_flushes_once_it_is_back() {
    let mut pair = running().await;
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    pair.settle();
    pair.up = false;
    for (i, x) in [0.0, 30.0, 60.0, 90.0].iter().enumerate() {
        let seq0 = 1 + 100 * i as u64;
        let t0 = T0 + 10_000 + 200_000 * i as i64;
        upload_as(
            &pair.rrls,
            "alice",
            &walk(&pair.rrls, &a, "dev-a", *x, seq0, t0),
            t0 + 170_000,
        );
        pair.step();
    }
    assert_eq!(
        points_of(&pair.rrls, "alice"),
        164,
        "kept and drawn on the RRLS"
    );
    assert_eq!(points_of(&pair.primary, "alice"), 0);
    let s = status(&pair.rrls, &principal("alice", false, false), None);
    assert_eq!(s["primary_link"]["waiting_fixes"], 164);
    // Lost replies: the primary applies the repeats once.
    pair.up = true;
    pair.wall = T0 + 900_000;
    pair.lose_replies = true;
    pair.step();
    pair.step();
    pair.lose_replies = false;
    pair.settle();
    assert_eq!(points_of(&pair.primary, "alice"), 164);
    let s = status(&pair.rrls, &principal("alice", false, false), None);
    assert_eq!(s["primary_link"]["waiting_fixes"], 0);
    same_layer(&pair);
}

#[tokio::test]
async fn clears_through_the_rrls_follow_the_primary_permissions() {
    let mut pair = running().await;
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    let b = opt(&pair.primary, "bob", "dev-b", T0 + 1_000);
    upload_as(
        &pair.primary,
        "bob",
        &walk(&pair.primary, &b, "dev-b", 100.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pair.wall = T0 + 400_000;
    pair.settle();
    // Alice may not clear Bob's area on the RRLS either.
    let alice = principal("alice", false, false);
    assert_eq!(
        clear::clear_tracks(
            &pair.rrls,
            &alice,
            Some(&clear::user_id("bob")),
            T0 + 450_000
        )
        .unwrap_err()
        .0,
        StatusCode::FORBIDDEN
    );
    // Her own clear applies at once on the RRLS, then on the primary, even
    // when made while the link is down.
    pair.up = false;
    clear::clear_tracks(
        &pair.rrls,
        &alice,
        Some(&clear::user_id("alice")),
        T0 + 450_000,
    )
    .unwrap();
    assert_eq!(points_of(&pair.rrls, "alice"), 0);
    // Fixes she records after the clear reach the primary after it, and stay.
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 100, T0 + 460_000),
        T0 + 700_000,
    );
    pair.step();
    pair.up = true;
    pair.wall = T0 + 700_000;
    pair.settle();
    assert_eq!(points_of(&pair.primary, "alice"), 41);
    assert_eq!(points_of(&pair.primary, "bob"), 41);
    same_layer(&pair);
    // Eve is an administrator on the RRLS but not on the primary: her clear
    // of Bob is refused there, and the primary's layer wins on both.
    let eve = principal("eve", true, true);
    clear::clear_tracks(&pair.rrls, &eve, Some(&clear::user_id("bob")), T0 + 710_000).unwrap();
    pair.settle();
    assert_eq!(points_of(&pair.primary, "bob"), 41);
    // An administrator on both clears Bob through the RRLS, then everything.
    let root = principal("root", true, true);
    clear::clear_tracks(
        &pair.rrls,
        &root,
        Some(&clear::user_id("bob")),
        T0 + 720_000,
    )
    .unwrap();
    pair.settle();
    assert_eq!(points_of(&pair.primary, "bob"), 0);
    assert_eq!(points_of(&pair.primary, "alice"), 41);
    clear::clear_tracks(&pair.rrls, &root, None, T0 + 730_000).unwrap();
    pair.settle();
    for state in [&pair.primary, &pair.rrls] {
        let doc = state.recovery_search.searched_area();
        assert!(
            doc["overlay"]["areas"].as_array().unwrap().is_empty(),
            "{doc}"
        );
        assert_eq!(doc["cleared_by"], "root");
    }
    // A clear at the primary reaches the RRLS.
    upload_as(
        &pair.primary,
        "bob",
        &walk(&pair.primary, &b, "dev-b", 100.0, 200, T0 + 740_000),
        T0 + 950_000,
    );
    pair.settle();
    assert_eq!(points_of(&pair.rrls, "bob"), 41);
    clear::clear_tracks(
        &pair.primary,
        &principal("bob", false, false),
        Some(&clear::user_id("bob")),
        T0 + 960_000,
    )
    .unwrap();
    pair.settle();
    assert_eq!(points_of(&pair.rrls, "bob"), 0);
}

#[tokio::test]
async fn in_a_takeover_the_rrls_carries_on_with_its_own_copy() {
    let mut pair = running().await;
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    let b = opt(&pair.primary, "bob", "dev-b", T0 + 1_000);
    upload_as(
        &pair.primary,
        "bob",
        &walk(&pair.primary, &b, "dev-b", 100.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pair.wall = T0 + 400_000;
    pair.settle();
    // The primary goes away; the RRLS's link goes stale (its takeover).
    pair.up = false;
    pair.rrls.recovery_search.inner.lock().unwrap().link = Link::default();
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pair.step();
    assert_eq!(points_of(&pair.rrls, "alice"), 41);
    assert_eq!(
        points_of(&pair.rrls, "bob"),
        41,
        "its copy of the primary's layer"
    );
    // Its own operators may now change the search there.
    update_settings(
        &pair.rrls,
        &principal("lead", false, true),
        br#"{"swath_width_m": 40}"#,
        T0 + 410_000,
    )
    .unwrap();
    // The primary comes back: Alice's fixes reach it and its settings win.
    pair.up = true;
    pair.wall = T0 + 500_000;
    pair.settle();
    assert_eq!(points_of(&pair.primary, "alice"), 41);
    same_layer(&pair);
    let s = status(&pair.rrls, &principal("x", false, false), None);
    assert_eq!(s["primary_link"]["linked"], true);
}

#[tokio::test]
async fn the_frames_ride_the_settings_channel_beside_the_other_documents() {
    use crate::rrls::{Mesh, Role};
    let mut primary = Mesh::new(Role::Primary, SESSION);
    let mut rr = Mesh::new(Role::Rrls, 99);
    primary.authenticated_settings_peer(0);
    let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
    let session = Session::default();
    let wire = wire::seal(
        &key,
        INSTALLATION,
        &Frame {
            session: SESSION,
            nonce: 1,
            body: Body::Delta(build_delta(&session, 0, wire::BODY_BUDGET)),
        },
    )
    .unwrap();
    assert!(primary.queue_background(&wire, 0));
    let frame = primary.pop(0).unwrap();
    assert!(rr.incoming(frame.command, &frame.bytes, 0).is_none());
    assert!(
        rr.take_settings().is_none(),
        "not a mission settings document"
    );
    assert_eq!(rr.take_recovery_search(), Some(wire));
}

/// The next pushed searched-area frame matching `want`, within 2 s (the
/// periodic publisher is not running: only the change push can send it).
async fn pushed(
    frames: &mut tokio::sync::broadcast::Receiver<Arc<crate::resource_push::Frame>>,
    want: impl Fn(&str) -> bool,
) -> String {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = frames.recv().await.expect("hub open");
            if frame.text.contains(SEARCHED_AREA_PATH) && want(&frame.text) {
                return frame.text.to_string();
            }
        }
    })
    .await
    .expect("pushed at once")
}

#[tokio::test]
async fn the_rrls_pushes_its_own_phones_changes_at_once_without_the_primary() {
    let mut pair = running().await;
    spawn_push(pair.rrls.clone());
    let mut frames = pair.rrls.resource_push.frames();
    // The primary is unreachable: nothing waits for a round trip.
    pair.up = false;
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pushed(&mut frames, |t| {
        t.contains("Searched by alice") && t.contains("\"points\":41")
    })
    .await;
    // Her own clear, at once.
    clear::clear_tracks(
        &pair.rrls,
        &principal("alice", false, false),
        Some(&clear::user_id("alice")),
        T0 + 450_000,
    )
    .unwrap();
    pushed(&mut frames, |t| t.contains("\"points\":0")).await;
    // What arrives from the primary is pushed as soon as it is applied.
    pair.up = true;
    let b = opt(&pair.primary, "bob", "dev-b", T0 + 1_000);
    upload_as(
        &pair.primary,
        "bob",
        &walk(&pair.primary, &b, "dev-b", 100.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    pair.wall = T0 + 460_000;
    pair.settle();
    pushed(&mut frames, |t| t.contains("Searched by bob")).await;
}

#[tokio::test]
async fn while_the_link_is_busy_the_rrls_asks_less_often_with_smaller_frames() {
    let pair = running().await;
    let a = opt(&pair.rrls, "alice", "dev-a", T0 + 1_000);
    upload_as(
        &pair.rrls,
        "alice",
        &walk(&pair.rrls, &a, "dev-a", 0.0, 1, T0 + 10_000),
        T0 + 400_000,
    );
    let sizes = |busy: bool| {
        let mut observer = Observer::new();
        let mut sent = Vec::new();
        for step in 0..4u64 {
            observer
                .poll(
                    &pair.rrls.recovery_search,
                    &pair.key,
                    INSTALLATION,
                    SESSION,
                    1_000_000 + step * 6_000,
                    busy,
                    |f| {
                        sent.push(f.len());
                        true
                    },
                )
                .unwrap();
        }
        sent
    };
    let (quiet, busy) = (sizes(false), sizes(true));
    // Unanswered: quiet asks again after 5 s, busy only after 20 s.
    assert_eq!((quiet.len(), busy.len()), (4, 1), "{quiet:?} {busy:?}");
    assert!(busy[0] < quiet[0] && busy[0] < 400, "{busy:?} vs {quiet:?}");
}
