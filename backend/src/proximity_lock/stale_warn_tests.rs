//! A phone that stops reporting only warns (Rylan, 2026-12-24): an offline
//! client never blocks arming, pressurizing or Launch, and its warning goes
//! away by itself once it reports again. A fresh in-range report still
//! blocks and still pauses a fill (gse/pause_resume_tests.rs).
use super::tests::*;
use super::*;
use serde_json::json;

/// Gated commands of every class, Launch included.
const GATED: [&str; 5] = [
    "Postinit",
    "StartFill",
    "Turbocharge",
    "Launch",
    "IgniterSequence",
];

fn all_classes() -> serde_json::Value {
    json!({"blocks": {"arming": true, "fill": true, "launch": true}})
}

#[tokio::test]
async fn a_silent_phone_with_a_pad_set_never_blocks_arming_fill_or_launch() {
    // HITL deserializes every client command.
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    enable(&state, all_classes());
    let now = Instant::now();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    let mut cannot_tell = report("phone-c", "Cy's phone", true, None);
    cannot_tell["cannot_tell"] = json!("no_fix");
    send(&state, "cy", &cannot_tell, now).unwrap();
    let stale = now + Duration::from_secs(61);
    let status = state.proximity.status_at(stale, pad());
    assert_eq!(status.counts.unknown, 2, "{status:?}");
    assert!(!status.active && !status.condition, "{status:?}");
    assert_eq!(status.reason, None, "{status:?}");
    let warning = status.warning.as_deref().expect("a warning names them");
    assert!(
        warning.contains("Bo's Pixel")
            && warning.contains("Cy's phone")
            && warning.contains("only warn"),
        "{warning}"
    );
    for name in GATED {
        assert_eq!(refusal_at(&state, &cmd(name), stale), None, "{name}");
    }
    assert!(state.proximity.blocking(stale, pad()).is_none());
}

#[tokio::test]
async fn block_for_silent_phones_can_no_longer_be_chosen() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, all_classes());
    let refused = update_settings(&state, &admin(), br#"{"stale_policy":"block"}"#).unwrap_err();
    assert_eq!(refused.0, StatusCode::BAD_REQUEST, "{refused:?}");
    assert_eq!(status(&state).settings.stale_policy, StalePolicy::Warn);
    // "warn" stays accepted (an older client may still send it).
    update_settings(&state, &admin(), br#"{"stale_policy":"warn"}"#).unwrap();
}

#[tokio::test]
async fn a_saved_block_setting_loads_as_warn_and_keeps_the_lock_on() {
    let dir = std::env::temp_dir().join(format!("gs-prox-stale-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut saved = serde_json::to_value(Settings::default()).unwrap();
    saved["enabled"] = json!(true);
    saved["blocks"]["launch"] = json!(true);
    saved["stale_policy"] = json!("block");
    std::fs::write(dir.join(FILE), saved.to_string()).unwrap();
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    load(&state, dir.clone());
    set_pad(pad());
    let settings = status(&state).settings;
    assert!(settings.enabled, "the rest of the saved settings is kept");
    assert_eq!(settings.stale_policy, StalePolicy::Warn);
    let now = Instant::now();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    let stale = now + Duration::from_secs(61);
    for name in GATED {
        assert_eq!(refusal_at(&state, &cmd(name), stale), None, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_warning_clears_by_itself_when_that_phone_reports_again() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, all_classes());
    let mut published = state.proximity.subscribe();
    let now = Instant::now();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    let stale = now + Duration::from_secs(61);
    refresh_at(&state, stale);
    assert!(
        published
            .borrow_and_update()
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("Bo's Pixel")),
        "the silent phone is warned about"
    );
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        stale,
    )
    .unwrap();
    refresh_at(&state, stale);
    let shown = published.borrow_and_update().clone();
    assert_eq!(shown.warning, None, "{shown:?}");
    assert_eq!(shown.counts.unknown, 0);
}

#[tokio::test]
async fn a_fresh_in_range_report_still_blocks() {
    // HITL deserializes every client command.
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    enable(&state, all_classes());
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert!(status(&state).active);
    for name in GATED {
        assert!(refusal_at(&state, &cmd(name), now).is_some(), "{name}");
    }
}
