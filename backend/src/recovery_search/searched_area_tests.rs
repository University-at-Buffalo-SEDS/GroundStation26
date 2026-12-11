//! The shared searched-area layer: ingest, per-user merge, per-device sweep
//! width, dedupe, attribution, clearing, gating and persistence.
use super::*;
use crate::auth::{CalibrationAccess, CommandAccess, Permissions, StreamRole};
use serde_json::{Value, json};

const T0: i64 = 1_767_225_600_000;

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

fn lead() -> AuthPrincipal {
    principal("lead", false, true)
}

/// Opts a device in with its own sweep width; returns the opt-in id.
fn share(state: &AppState, user: &str, device: &str, width: Option<f64>) -> String {
    let mut request = json!({"device_id": device, "device_name": format!("{user} phone"), "platform": "ios", "sharing": true});
    if let Some(w) = width {
        request["swath_width_m"] = w.into();
    }
    opt_in(
        state,
        &principal(user, false, false),
        request.to_string().as_bytes(),
        T0 + 1_000,
    )
    .expect("opt in")["opt_in_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A northward walk at x through y = 0..200 m, one fix per 5 m.
fn walk_batch(state: &AppState, id: &str, device: &str, x: f64, seq0: u64) -> Value {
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
            json!({"seq": seq0 + i, "t_ms": T0 + 10_000 + i as i64 * 4_000, "lat": lat, "lon": lon, "acc_m": 5.0})
        })
        .collect();
    json!({"v": 1, "session_id": session, "opt_in_id": id, "device_id": device, "points": points})
}

fn send(state: &AppState, user: &str, batch: &Value) -> Result<Value, Refusal> {
    upload(
        state,
        &principal(user, false, false),
        batch.to_string().as_bytes(),
        Instant::now(),
        T0 + 400_000,
    )
}

async fn started() -> Arc<AppState> {
    let state = crate::state::tests::test_app_state().await;
    start(&state, &lead(), br#"{"swath_width_m": 30}"#, T0).expect("start");
    state
}

fn user<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == name)
        .unwrap_or_else(|| panic!("{name} in {doc}"))
}

#[tokio::test]
async fn two_users_merge_into_one_layer_with_a_colour_and_label_each() {
    let state = started().await;
    let a = share(&state, "alice", "dev-a", Some(20.0));
    let b = share(&state, "bob", "dev-b", None);
    send(&state, "alice", &walk_batch(&state, &a, "dev-a", 0.0, 1)).unwrap();
    send(&state, "bob", &walk_batch(&state, &b, "dev-b", 100.0, 1)).unwrap();
    let doc = state.recovery_search.searched_area();
    assert_eq!(doc["format"], AREA_FORMAT);
    assert_eq!(doc["active"], true);
    let overlay = &doc["overlay"];
    assert_eq!(overlay["id"], OVERLAY_ID);
    assert_eq!(overlay["kind"], "searched_area");
    let areas = overlay["areas"].as_array().unwrap();
    assert_eq!(areas.len(), 2, "{overlay}");
    let (alice, bob) = (user(&doc, "alice"), user(&doc, "bob"));
    assert_ne!(alice["color"], bob["color"], "a colour per user");
    for (u, area) in [(alice, &areas[0]), (bob, &areas[1])] {
        let area = areas.iter().find(|x| x["user"] == u["id"]).unwrap_or(area);
        assert_eq!(area["color"], u["color"]);
        assert_eq!(area["label"], u["label"]);
        assert_eq!(area["last_ms"], u["last_ms"]);
    }
    assert_eq!(alice["label"], "Searched by alice");
    assert_eq!(alice["last_ms"], T0 + 10_000 + 40 * 4_000);
    // Each device sweeps its own width: alice 20 m, bob the session's 30 m,
    // over a 200 m walk (plus the round ends).
    assert_eq!(alice["swath_width_m"], json!([20.0]));
    assert_eq!(bob["swath_width_m"], json!([30.0]));
    let (aa, ba) = (
        alice["area_m2"].as_f64().unwrap(),
        bob["area_m2"].as_f64().unwrap(),
    );
    assert!((aa - 20.0 * 200.0).abs() < 900.0, "{aa}");
    assert!((ba - 30.0 * 200.0).abs() < 1_200.0, "{ba}");
    // The status's coverage uses the same widths.
    let s = state.recovery_search.status_body(T0 + 400_000);
    let swept = s["stats"]["swath_m2"].as_f64().unwrap();
    assert!((swept - aa - ba).abs() < 400.0, "{swept} vs {aa} + {ba}");
    // Names users, never devices or opt-in ids.
    let text = doc.to_string();
    assert!(!text.contains("dev-a") && !text.contains(&a), "{text}");
}

#[tokio::test]
async fn a_users_devices_share_one_colour_and_one_merged_area() {
    let state = started().await;
    let phone = share(&state, "alice", "dev-phone", None);
    let tablet = share(&state, "alice", "dev-tablet", None);
    share(&state, "bob", "dev-b", None);
    send(
        &state,
        "alice",
        &walk_batch(&state, &phone, "dev-phone", 0.0, 1),
    )
    .unwrap();
    // The tablet walks the same lane: the user's area does not double.
    send(
        &state,
        "alice",
        &walk_batch(&state, &tablet, "dev-tablet", 0.0, 1),
    )
    .unwrap();
    let doc = state.recovery_search.searched_area();
    let alice = user(&doc, "alice");
    assert_eq!(alice["devices"], 2);
    assert_eq!(alice["points"], 82);
    assert!((alice["area_m2"].as_f64().unwrap() - 30.0 * 200.0).abs() < 1_200.0);
    let s = state.recovery_search.status_body(T0 + 400_000);
    let colors: Vec<&Value> = s["searchers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|x| x["username"] == "alice")
        .map(|x| &x["color"])
        .collect();
    assert_eq!(colors.len(), 2);
    assert_eq!(colors[0], colors[1]);
    assert_ne!(user(&doc, "bob")["color"], alice["color"]);
}

#[tokio::test]
async fn retried_batches_do_not_change_the_layer() {
    let state = started().await;
    let a = share(&state, "alice", "dev-a", None);
    let batch = walk_batch(&state, &a, "dev-a", 0.0, 1);
    assert_eq!(send(&state, "alice", &batch).unwrap()["accepted"], 41);
    let once = state.recovery_search.searched_area();
    let again = send(&state, "alice", &batch).unwrap();
    assert_eq!(
        (again["accepted"].as_u64(), again["duplicates"].as_u64()),
        (Some(0), Some(41))
    );
    assert_eq!(state.recovery_search.searched_area(), once);
}

#[tokio::test]
async fn nothing_is_taken_while_recovery_is_not_active() {
    let state = crate::state::tests::test_app_state().await;
    let refused = opt_in(
        &state,
        &principal("alice", false, false),
        br#"{"device_id":"dev-a","device_name":"a","sharing":true,"swath_width_m":20}"#,
        T0,
    );
    assert_eq!(refused.unwrap_err().1, "search_off");
    let doc = state.recovery_search.searched_area();
    assert_eq!(doc["active"], false);
    assert!(doc["overlay"]["areas"].as_array().unwrap().is_empty());
    // A width outside 2–500 m is refused.
    start(&state, &lead(), b"", T0).unwrap();
    for bad in ["1", "501", "null"] {
        let body = format!(
            r#"{{"device_id":"dev-a","device_name":"a","sharing":true,"swath_width_m":{bad}}}"#
        );
        let result = opt_in(
            &state,
            &principal("alice", false, false),
            body.as_bytes(),
            T0,
        );
        if bad == "null" {
            assert!(result.is_ok(), "null keeps the session's width");
        } else {
            assert_eq!(result.unwrap_err().0, StatusCode::BAD_REQUEST, "{bad}");
        }
    }
}

fn clear_as(
    state: &AppState,
    who: &AuthPrincipal,
    user: Option<&str>,
    now: i64,
) -> Result<usize, Refusal> {
    clear::clear_tracks(state, who, user, now)
}

fn uid(name: &str) -> String {
    clear::user_id(name)
}

#[tokio::test]
async fn everyone_clears_their_own_area_and_an_administrator_anyones() {
    let state = started().await;
    let a = share(&state, "alice", "dev-a", None);
    let a2 = share(&state, "alice", "dev-a2", None);
    let b = share(&state, "bob", "dev-b", None);
    send(&state, "alice", &walk_batch(&state, &a, "dev-a", 0.0, 1)).unwrap();
    send(&state, "alice", &walk_batch(&state, &a2, "dev-a2", 40.0, 1)).unwrap();
    send(&state, "bob", &walk_batch(&state, &b, "dev-b", 100.0, 1)).unwrap();
    let alice = principal("alice", false, false);
    // The status tells each caller what they may clear.
    let s = status(&state, &alice, None);
    assert_eq!(s["can_clear_own"], true);
    assert_eq!(s["can_clear_all"], false);
    assert_eq!(s["own_user_id"], uid("alice"));
    assert_eq!(
        status(&state, &lead(), None)["can_clear_own"],
        false,
        "no area"
    );
    let root = principal("root", true, true);
    assert_eq!(status(&state, &root, None)["can_clear_all"], true);
    // Nobody but an administrator clears someone else's area or all of it,
    // the operator who started the search included.
    for refused in [&alice, &lead()] {
        assert_eq!(
            clear_as(&state, refused, Some(&uid("bob")), T0 + 500_000)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            clear_as(&state, refused, None, T0 + 500_000).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
    }
    let mut anonymous = alice.clone();
    anonymous.anonymous = true;
    assert_eq!(
        clear_as(&state, &anonymous, Some(&uid("alice")), T0 + 500_000)
            .unwrap_err()
            .1,
        "sign_in"
    );
    assert_eq!(
        clear_as(&state, &root, Some("ffffffffffff"), T0 + 500_000)
            .unwrap_err()
            .1,
        "unknown_user"
    );
    // Alice clears her own: both her devices, not Bob's; she keeps sharing.
    assert_eq!(
        clear_as(&state, &alice, Some(&uid("alice")), T0 + 500_000).unwrap(),
        82
    );
    let doc = state.recovery_search.searched_area();
    assert_eq!(user(&doc, "alice")["points"], 0);
    assert_eq!(user(&doc, "bob")["points"], 41);
    assert!(
        doc["cleared_by"].is_null(),
        "a user's clear is not a clear-all"
    );
    // Fixes recorded after her clear (a batch that waited for signal) stay.
    let mut later = walk_batch(&state, &a, "dev-a", 0.0, 100);
    for p in later["points"].as_array_mut().unwrap() {
        p["t_ms"] = (p["t_ms"].as_i64().unwrap() + 600_000).into();
    }
    upload(
        &state,
        &alice,
        later.to_string().as_bytes(),
        Instant::now(),
        T0 + 800_000,
    )
    .unwrap();
    assert_eq!(
        user(&state.recovery_search.searched_area(), "alice")["points"],
        41
    );
    // An administrator clears Bob's, then everything.
    assert_eq!(
        clear_as(&state, &root, Some(&uid("bob")), T0 + 800_000).unwrap(),
        41
    );
    clear_as(&state, &root, None, T0 + 900_000).unwrap();
    let doc = state.recovery_search.searched_area();
    assert!(
        doc["overlay"]["areas"].as_array().unwrap().is_empty(),
        "{doc}"
    );
    assert_eq!(doc["cleared_by"], "root");
    // Sharing devices stay opted in and keep adding to the fresh layer.
    // A late batch of fixes from before the clear does not bring them back.
    let late = send(&state, "bob", &walk_batch(&state, &b, "dev-b", 50.0, 200)).unwrap();
    assert_eq!(
        (late["accepted"].as_u64(), late["rejected"].as_u64()),
        (Some(0), Some(41))
    );
    let mut fresh = walk_batch(&state, &b, "dev-b", 50.0, 200);
    for p in fresh["points"].as_array_mut().unwrap() {
        p["t_ms"] = (p["t_ms"].as_i64().unwrap() + 900_000).into();
    }
    upload(
        &state,
        &principal("bob", false, false),
        fresh.to_string().as_bytes(),
        Instant::now(),
        T0 + 1_000_000,
    )
    .unwrap();
    assert_eq!(
        state.recovery_search.searched_area()["overlay"]["areas"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn the_layer_survives_a_station_restart_and_is_in_the_export() {
    let dir = crate::recording_export::tests::TestDirectory::new();
    let state = crate::state::tests::test_app_state().await;
    load(&state, dir.0.clone());
    start(&state, &lead(), b"", T0).unwrap();
    let a = share(&state, "alice", "dev-a", Some(10.0));
    let b = share(&state, "bob", "dev-b", None);
    send(&state, "alice", &walk_batch(&state, &a, "dev-a", 0.0, 1)).unwrap();
    send(&state, "bob", &walk_batch(&state, &b, "dev-b", 100.0, 1)).unwrap();
    let before = state.recovery_search.searched_area();
    save_if_dirty(&state);
    let again = crate::state::tests::test_app_state().await;
    load(&again, dir.0.clone());
    assert_eq!(again.recovery_search.searched_area(), before);
    assert_eq!(user(&before, "alice")["swath_width_m"], json!([10.0]));
    let export = export(&again, None, None).unwrap();
    assert_eq!(export["searched_area"], before);
}

#[tokio::test]
async fn the_pushed_route_serves_the_same_document() {
    let state = started().await;
    let a = share(&state, "alice", "dev-a", None);
    send(&state, "alice", &walk_batch(&state, &a, "dev-a", 0.0, 1)).unwrap();
    assert_eq!(
        pushed_searched_area(state.clone()).await,
        state.recovery_search.searched_area()
    );
    assert!(
        crate::resource_push::registry::RESOURCES
            .iter()
            .any(|r| r.path == SEARCHED_AREA_PATH)
    );
}
