use super::*;
use serde_json::{Value, json};

pub(super) use super::test_support::principal;

pub(super) fn admin() -> AuthPrincipal {
    principal(true, "admin")
}

/// A signed-in session that may view but not send commands.
pub(super) fn viewer() -> AuthPrincipal {
    let mut viewer = principal(false, "viewer");
    viewer.permissions.send_commands = false;
    viewer
}

/// The pad (saved pad position) the tests measure against.
const PAD: Pad = Pad {
    lat_deg: 31.0,
    lon_deg: -102.0,
};

pub(super) fn pad() -> Option<Pad> {
    Some(PAD)
}

pub(super) fn set_pad(pad: Option<Pad>) {
    TEST_PAD.with(|cell| cell.set(pad));
}

/// Turns the lock on with a pad set (the lock refuses while none is).
pub(super) fn enable(state: &AppState, extra: Value) {
    set_pad(pad());
    let mut body = json!({"enabled": true});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().cloned().unwrap_or_default());
    update_settings(state, &admin(), body.to_string().as_bytes()).expect("enable");
}

pub(super) fn report(id: &str, name: &str, participating: bool, in_range: Option<bool>) -> Value {
    json!({
        "v": 1, "device_id": id, "device_name": name, "platform": "ios",
        "participating": participating, "in_range": in_range, "accuracy": "high",
        "reference": "pad", "background": true, "seq": 1, "sent_ms": 1_700_000_000_000i64,
    })
}

pub(super) fn send(
    state: &AppState,
    user: &str,
    body: &Value,
    now: Instant,
) -> Result<Status, (StatusCode, String)> {
    accept_report(
        state,
        &principal(false, user),
        body.to_string().as_bytes(),
        now,
    )
}

pub(super) fn cmd(name: &str) -> TelemetryCommand {
    serde_json::from_value(json!(name)).unwrap()
}

/// Every client command name that the lock never refuses, whatever state.
const SAFING: &[&str] = &[
    "Abort",
    "Nitrogen",
    "Nitrous",
    "Pilot",
    "Dump",
    "NormallyOpen",
    "NitrogenClose",
    "NitrousClose",
    "PauseFill",
    "CancelFill",
    "RetractPlumbing",
    "ResetSim",
    "ResetTClock",
    "ToggleAvBayUnderglow",
    "ToggleFlightBuzzer",
    "FcSdRetry",
    "RewindFlightState",
    "ResetFlightState",
    "ResetLaunchLatch",
    "DeployParachute",
    "ExpandParachute",
    "IgtExit",
    "ReinitSensors",
    "ReinitBarometer",
    "ReinitIMU",
    "DisableIMU",
    "KalmanStop",
    "KalmanReset",
    "ToggleButtonInterlock",
    "ToggleLaunchInterlock",
    "ToggleSupplyInterlock",
];

#[test]
fn classes_cover_arming_fill_and_launch_and_never_safing() {
    let opening = |_: &str| true;
    let closing = |_: &str| false;
    for name in [
        "Postinit",
        "AdvanceFlightState",
        "IgtEnter",
        "IgtThrust",
        "KalmanStart",
    ] {
        assert_eq!(classify(name, opening), Some(ActionClass::Arming), "{name}");
    }
    for name in [
        "StartFill",
        "ContinueFillSequence",
        "NitrogenTest",
        "ValveSelfTest",
        "Turbocharge",
    ] {
        assert_eq!(classify(name, opening), Some(ActionClass::Fill), "{name}");
    }
    for name in [
        "Launch",
        "GroundStationLaunch",
        "IgniterSequence",
        "Igniter",
    ] {
        assert_eq!(classify(name, opening), Some(ActionClass::Launch), "{name}");
    }
    // Manual valve commands are never gated, opening or closing.
    for name in [
        "Nitrogen",
        "Nitrous",
        "Pilot",
        "NitrogenClose",
        "NitrousClose",
        "NormallyOpen",
        "Dump",
    ] {
        assert_eq!(classify(name, opening), None, "{name}");
        assert!(NEVER_GATED.contains(&name), "{name}");
        assert!(!CLASSIFIED.contains(&name), "{name}");
    }
    // The valve self-test and nitrogen pressure test run on the pad with
    // people next to the vehicle: classified, but exempt by default.
    let defaults = Settings::default();
    for name in ["ValveSelfTest", "NitrogenTest"] {
        assert!(defaults.exempt_commands.iter().any(|e| e == name), "{name}");
        assert_eq!(defaults.gated_class(name, opening), None, "{name}");
    }
    // A toggle that would close (supply, PILOT) or turn off (igniter) is safing.
    for name in ["Nitrogen", "Nitrous", "Pilot", "Igniter"] {
        assert_eq!(classify(name, closing), None, "{name} closing");
    }
    for name in SAFING {
        assert_eq!(
            classify(name, opening),
            None,
            "{name} must never be refused"
        );
        assert!(!CLASSIFIED.contains(name));
    }
    // Every client command of every mode is either listed as classified or
    // never refused: a new command needs an explicit decision here.
    for mode in [
        crate::station_mode::Mode::Normal,
        crate::station_mode::Mode::Hitl,
        crate::station_mode::Mode::TestFire,
        crate::station_mode::Mode::Testing,
        crate::station_mode::Mode::IntegratedGroundTest,
    ] {
        for name in crate::types::client_command_names(mode) {
            let classified = classify(name, opening).is_some();
            assert_eq!(classified, CLASSIFIED.contains(name), "{name}");
            assert!(
                classified
                    || SAFING.contains(name)
                    || NEVER_GATED.contains(name)
                    || name.starts_with("Toggle")
                    || name.starts_with("Reinit"),
                "{name} has no decision"
            );
        }
    }
}

#[tokio::test]
async fn off_by_default_and_nothing_is_kept() {
    let state = crate::state::tests::test_app_state().await;
    let status = status(&state);
    assert!(!status.settings.enabled && !status.active);
    assert_eq!(status.summary, "Proximity lock off");
    assert!(status.blocked_commands.is_empty());
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert!(state.proximity.inner.lock().unwrap().devices.is_empty());
    assert_eq!(refusal_at(&state, &TelemetryCommand::Launch, now), None);
}

#[tokio::test]
async fn in_range_refuses_each_enabled_class_and_never_safing() {
    // HITL deserializes every client command.
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    let status = send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert!(status.active);
    assert_eq!(
        status.reason.as_deref(),
        Some("Proximity lock: 1 person within 150 m of the pad (Alex's iPhone)")
    );
    assert_eq!(
        status.counts,
        Counts {
            reporting: 1,
            in_range: 1,
            unknown: 0,
            opted_out: 0,
            ignored: 0
        }
    );
    for name in [
        "Postinit",
        "StartFill",
        "Turbocharge",
        "Launch",
        "IgniterSequence",
    ] {
        let reason =
            refusal_at(&state, &cmd(name), now).unwrap_or_else(|| panic!("{name} admitted"));
        assert!(reason.contains("Alex's iPhone"), "{reason}");
    }
    // By default the pad team may run the valve self-test and the nitrogen
    // pressure test (exempt) and work single valves by hand; only the fill
    // and launch sequences (and arming) lock.
    assert_eq!(
        refusal_at(&state, &TelemetryCommand::ValveSelfTest, now),
        None
    );
    assert_eq!(refusal_at(&state, &cmd("NitrogenTest"), now), None);
    assert_eq!(refusal_at(&state, &TelemetryCommand::Nitrogen, now), None);
    // Manual valve commands always run, even from a settings file or client
    // that still asks to block them (the retired `manual_valves` flag).
    enable(
        &state,
        json!({"blocks": {"arming": true, "fill": true, "launch": true, "manual_valves": true}}),
    );
    for valve in [
        TelemetryCommand::Nitrogen,
        TelemetryCommand::Nitrous,
        TelemetryCommand::Pilot,
        TelemetryCommand::NitrogenClose,
        TelemetryCommand::NitrousClose,
        TelemetryCommand::NormallyOpen,
        TelemetryCommand::Dump,
    ] {
        assert_eq!(refusal_at(&state, &valve, now), None, "{valve:?}");
    }
    assert!(refusal_at(&state, &TelemetryCommand::StartFill, now).is_some());
    assert_eq!(
        refusal_at(&state, &TelemetryCommand::ValveSelfTest, now),
        None
    );
    for name in SAFING
        .iter()
        .filter(|n| crate::types::client_command_names(crate::station_mode::Mode::Hitl).contains(n))
    {
        assert_eq!(refusal_at(&state, &cmd(name), now), None, "{name}");
    }
    // Each class can be turned off by itself.
    enable(
        &state,
        json!({"blocks": {"arming": false, "fill": true, "launch": false}}),
    );
    assert_eq!(refusal_at(&state, &TelemetryCommand::Postinit, now), None);
    assert_eq!(refusal_at(&state, &TelemetryCommand::Launch, now), None);
    assert!(refusal_at(&state, &TelemetryCommand::StartFill, now).is_some());
    enable(
        &state,
        json!({"blocks": {"arming": true, "fill": false, "launch": false}}),
    );
    assert!(refusal_at(&state, &TelemetryCommand::Postinit, now).is_some());
    assert_eq!(refusal_at(&state, &TelemetryCommand::StartFill, now), None);
    enable(
        &state,
        json!({"blocks": {"arming": false, "fill": false, "launch": true}}),
    );
    assert!(refusal_at(&state, &TelemetryCommand::GroundStationLaunch, now).is_some());
    assert_eq!(refusal_at(&state, &TelemetryCommand::Nitrous, now), None);
    // At least one class while enabled.
    let none = update_settings(
        &state,
        &admin(),
        br#"{"blocks":{"arming":false,"fill":false,"launch":false,"manual_valves":false}}"#,
    );
    assert_eq!(none.unwrap_err().0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn manual_valve_commands_are_admitted_with_someone_in_range() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert!(status(&state).active);
    // Opening or closing, from any position: never refused, and served as
    // always allowed.
    let key = crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8;
    for held_open in [false, true] {
        state.set_pending_umbilical_valve_state(key, held_open);
        for valve in [
            TelemetryCommand::Nitrogen,
            TelemetryCommand::Nitrous,
            TelemetryCommand::Pilot,
            TelemetryCommand::NitrogenClose,
            TelemetryCommand::NitrousClose,
        ] {
            assert_eq!(
                admission_refusal(&state, &valve, Some("op")),
                None,
                "{valve:?}"
            );
        }
    }
    let allowed = status(&state).allowed_commands;
    for name in [
        "Nitrogen",
        "Nitrous",
        "Pilot",
        "NitrogenClose",
        "NitrousClose",
    ] {
        assert!(allowed.iter().any(|a| a == name), "{name}");
    }
    // A gated command is still refused, naming who is near the pad, and only
    // the client that attempted it hears it (nothing broadcast).
    let before = state.notifications_snapshot().len();
    let refused = admission_refusal(&state, &TelemetryCommand::StartFill, Some("op")).unwrap();
    assert!(refused.contains("Alex's iPhone"), "{refused}");
    assert_eq!(state.notifications_snapshot().len(), before);
}

#[tokio::test]
async fn out_of_range_and_opted_out_devices_do_not_block() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    assert!(refusal_at(&state, &TelemetryCommand::StartFill, now).is_some());
    // Alex opts out: that device stops affecting the lock at once.
    let mut out = report("phone-a", "Alex's iPhone", false, Some(true));
    out["opt_out"] = json!("user");
    let status = send(&state, "alex", &out, now).unwrap();
    assert!(!status.active, "{status:?}");
    assert_eq!(refusal_at(&state, &TelemetryCommand::StartFill, now), None);
    assert_eq!(
        status.counts,
        Counts {
            reporting: 1,
            in_range: 0,
            unknown: 0,
            opted_out: 1,
            ignored: 0
        }
    );
    assert_eq!(
        status.summary,
        "Proximity lock: 1 device reporting, 0 opted out".replace("0 opted out", "1 opted out")
    );
    let alex = status
        .devices
        .iter()
        .find(|d| d.name == "Alex's iPhone")
        .unwrap();
    assert_eq!(alex.state, DeviceState::OptedOut);
    assert_eq!(alex.opt_out, Some(OptOut::User));
    assert_eq!(
        alex.accuracy, None,
        "nothing kept from a non-participating device"
    );
    // An opted-out device is never unknown, however long it is silent.
    let later = now + Duration::from_secs(3600);
    let status = state.proximity.status_at(later, pad());
    assert_eq!(status.counts.opted_out, 1);
    assert_eq!(status.counts.unknown, 1, "only Bo, who was participating");
    // Permission denied counts as opting out and is shown as such.
    let mut denied = report("phone-a", "Alex's iPhone", false, None);
    denied["opt_out"] = json!("permission_denied");
    let status = send(&state, "alex", &denied, now + Duration::from_secs(1)).unwrap();
    let alex = status
        .devices
        .iter()
        .find(|d| d.name == "Alex's iPhone")
        .unwrap();
    assert_eq!(alex.opt_out, Some(OptOut::PermissionDenied));
}

/// Freshness is the age of the last report, never how long the device's
/// answer stayed the same: a device that stays put and keeps reporting the
/// same flag (its heartbeat) is current however long it does, and one whose
/// reports stop is unknown just after the heartbeat timeout.
#[tokio::test]
async fn an_unchanged_report_keeps_a_device_current_and_silence_makes_it_unknown() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let start = Instant::now();
    let same = report("pixel-s", "Sam's Pixel", true, Some(true));
    // The same in-range report every 15 s for 12 minutes.
    let mut last = start;
    for i in 0..=48u64 {
        last = start + Duration::from_secs(15 * i);
        let status = send(&state, "sam", &same, last).unwrap();
        assert_eq!(status.counts.unknown, 0, "report {i}");
        assert_eq!(status.counts.in_range, 1, "report {i}");
        assert!(status.active, "report {i}");
        let between = state
            .proximity
            .status_at(last + Duration::from_secs(14), pad());
        assert_eq!(between.counts.unknown, 0, "between reports {i}");
    }
    assert!(last.duration_since(start) >= Duration::from_secs(600));
    // Reports stop: current up to the 60 s timeout, unknown after it (warn only).
    assert_eq!(
        state
            .proximity
            .status_at(last + Duration::from_secs(60), pad())
            .counts
            .unknown,
        0
    );
    let stale = state
        .proximity
        .status_at(last + Duration::from_secs(61), pad());
    assert_eq!(stale.counts.unknown, 1);
    assert_eq!(stale.counts.in_range, 0);
    assert!(!stale.active, "stale is warn only by default");
    assert!(
        stale.warning.as_deref().unwrap().contains("Sam's Pixel"),
        "{stale:?}"
    );
}

#[tokio::test]
async fn stale_devices_only_warn_and_clear_when_they_report_again() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    let fresh = now + Duration::from_secs(59);
    assert_eq!(state.proximity.status_at(fresh, pad()).counts.unknown, 0);
    let stale = now + Duration::from_secs(61);
    let status = state.proximity.status_at(stale, pad());
    assert_eq!(status.counts.unknown, 1);
    assert!(!status.active);
    assert!(
        status.warning.as_deref().unwrap().contains("Bo's Pixel"),
        "{status:?}"
    );
    assert!(status.warning.as_deref().unwrap().contains("only warn"));
    assert_eq!(
        refusal_at(&state, &TelemetryCommand::StartFill, stale),
        None
    );
    // "cannot tell" (in_range null) is unknown too.
    send(&state, "cy", &report("cy-1", "Cy's phone", true, None), now).unwrap();
    assert_eq!(state.proximity.status_at(now, pad()).counts.unknown, 1);
    // Unknown devices only warn; "block" can no longer be chosen.
    assert_eq!(
        update_settings(&state, &admin(), br#"{"stale_policy":"block"}"#)
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );
    let status = state.proximity.status_at(stale, pad());
    assert!(!status.active && status.reason.is_none(), "{status:?}");
    assert_eq!(
        refusal_at(&state, &TelemetryCommand::StartFill, stale),
        None
    );
    // Reporting again clears the warning.
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        stale,
    )
    .unwrap();
    send(
        &state,
        "cy",
        &report("cy-1", "Cy's phone", true, Some(false)),
        stale,
    )
    .unwrap();
    assert_eq!(state.proximity.status_at(stale, pad()).warning, None);
    // An administrator may remove a device that left.
    let status = state
        .proximity
        .status_at(stale + Duration::from_secs(120), pad());
    assert_eq!(status.counts.unknown, 2, "{status:?}");
    for id in status
        .devices
        .iter()
        .map(|d| d.id.clone())
        .collect::<Vec<_>>()
    {
        assert_eq!(
            dismiss(
                &state,
                &principal(false, "op"),
                json!({"id": id}).to_string().as_bytes()
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );
        dismiss(&state, &admin(), json!({"id": id}).to_string().as_bytes()).unwrap();
    }
    assert!(
        !state
            .proximity
            .status_at(stale + Duration::from_secs(120), pad())
            .active
    );
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::Dismissed && e.text.contains("Bo's Pixel"))
    );
}

#[tokio::test]
async fn the_override_needs_command_permission_is_confirmed_and_expires() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    let body = json!({"minutes": 10, "reason": "pad crew filling", "confirm": true}).to_string();
    // View-only sessions are refused; command permission is enough (no
    // administrator needed).
    assert_eq!(
        start_override(&state, &viewer(), body.as_bytes(), now)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    let unconfirmed =
        json!({"minutes": 10, "reason": "pad crew filling", "confirm": false}).to_string();
    assert_eq!(
        start_override(&state, &admin(), unconfirmed.as_bytes(), now)
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );
    for minutes in [0, 31] {
        let b = json!({"minutes": minutes, "reason": "pad crew", "confirm": true}).to_string();
        assert_eq!(
            start_override(&state, &admin(), b.as_bytes(), now)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let status = start_override(&state, &principal(false, "op"), body.as_bytes(), now).unwrap();
    assert!(!status.active && status.condition, "{status:?}");
    let o = status.override_view.as_ref().unwrap();
    assert_eq!(
        (o.by.as_str(), o.reason.as_str(), o.remaining_s),
        ("op", "pad crew filling", 600)
    );
    assert!(
        status
            .warning
            .as_deref()
            .unwrap()
            .contains("Overridden by op")
    );
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::Override && e.text.contains("OVERRIDDEN by op"))
    );
    assert_eq!(refusal_at(&state, &TelemetryCommand::StartFill, now), None);
    // Still in force a moment before it expires; gone after.
    assert_eq!(
        refusal_at(
            &state,
            &TelemetryCommand::StartFill,
            now + Duration::from_secs(599)
        ),
        None
    );
    let after = now + Duration::from_secs(601);
    // Alex kept reporting in range; once the override expires the lock is back.
    assert!(
        state
            .proximity
            .status_at(after - Duration::from_secs(2), pad())
            .override_view
            .is_some()
    );
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        after,
    )
    .unwrap();
    assert!(refusal_at(&state, &TelemetryCommand::StartFill, after).is_some());
    assert!(
        state.proximity.inner.lock().unwrap().override_.is_none(),
        "expired override is removed"
    );
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::OverrideEnded && e.text.contains("expired"))
    );
    // Ended early by an operator.
    start_override(&state, &admin(), body.as_bytes(), after).unwrap();
    end_override(&state, &principal(false, "op")).unwrap();
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::OverrideEnded && e.text.contains("ended by op"))
    );
    // Turning the lock off forgets the override and devices.
    update_settings(&state, &admin(), br#"{"enabled":false}"#).unwrap();
    assert!(state.proximity.inner.lock().unwrap().devices.is_empty());
}

#[tokio::test]
async fn audit_log_records_changes_with_names_and_never_places() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({"radius_m": 200}));
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(false)),
        now,
    )
    .unwrap();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now + Duration::from_secs(1),
    )
    .unwrap();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(false)),
        now + Duration::from_secs(2),
    )
    .unwrap();
    let mut out = report("phone-a", "Alex's iPhone", false, None);
    out["opt_out"] = json!("user");
    send(&state, "alex", &out, now + Duration::from_secs(3)).unwrap();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(false)),
        now + Duration::from_secs(4),
    )
    .unwrap();
    refresh_at(&state, now + Duration::from_secs(100));
    assert!(refusal_at(&state, &TelemetryCommand::Launch, now).is_none());
    let audit = state.proximity.audit();
    let kinds: Vec<AuditKind> = audit.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            AuditKind::Settings,
            AuditKind::LeftRange,
            AuditKind::EnteredRange,
            AuditKind::LeftRange,
            AuditKind::OptedOut,
            AuditKind::OptedIn,
            AuditKind::Unknown,
        ],
        "{audit:#?}"
    );
    assert!(
        audit[0].text.contains("changed by admin")
            && audit[0].text.contains("lock on")
            && audit[0].text.contains("radius 150 m -> 200 m")
    );
    assert!(
        audit[2]
            .text
            .contains("Alex's iPhone (alex) entered the 200 m lockout radius")
    );
    assert!(audit.iter().all(|e| e.at_ms > 0));
    // A refusal is audited with the command and the actor.
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now + Duration::from_secs(101),
    )
    .unwrap();
    let message = admission_refusal(&state, &TelemetryCommand::StartFill, Some("op")).unwrap();
    assert_eq!(
        message,
        "StartFill refused. Proximity lock: 1 person within 200 m of the pad (Alex's iPhone)."
    );
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::Refused && e.text.contains("StartFill from op"))
    );
    let text = serde_json::to_string(&state.proximity.audit()).unwrap();
    for word in ["lat", "lon", "distance", "bearing"] {
        assert!(!text.contains(word), "audit mentions {word}: {text}");
    }
}

#[tokio::test]
async fn reports_with_any_location_field_are_refused_and_nothing_is_stored() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    for (field, value) in [
        ("lat", json!(42.0)),
        ("lon", json!(-78.0)),
        ("latitude", json!(42.0)),
        ("longitude", json!(-78.0)),
        ("distance_m", json!(12.5)),
        ("bearing_deg", json!(90)),
        ("location", json!({"lat": 1, "lon": 2})),
        ("accuracy_m", json!(5.0)),
    ] {
        let mut body = report("phone-a", "Alex's iPhone", true, Some(true));
        body[field] = value;
        let error = send(&state, "alex", &body, now).unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST, "{field}");
        assert!(error.1.contains("never coordinates"), "{}", error.1);
    }
    assert!(
        state.proximity.inner.lock().unwrap().devices.is_empty(),
        "a refused report stores nothing"
    );
    // The accuracy class is a word, not metres.
    let mut body = report("phone-a", "Alex's iPhone", true, Some(true));
    body["accuracy"] = json!(5.0);
    assert_eq!(
        send(&state, "alex", &body, now).unwrap_err().0,
        StatusCode::BAD_REQUEST
    );
    // A valid report: the status has no place for anyone.
    let status = send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    let value = serde_json::to_value(&status).unwrap();
    assert_eq!(
        value["pad"],
        json!({"lat_deg": PAD.lat_deg, "lon_deg": PAD.lon_deg}),
        "the pad is the only place in the status"
    );
    let device = &value["devices"][0];
    let keys: std::collections::BTreeSet<&str> = device
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "accuracy",
            "background",
            "id",
            "last_report_ms",
            "name",
            "platform",
            "reference",
            "state",
            "user"
        ]
        .into()
    );
    // Other bad input.
    for (mutate, expect) in [
        (json!({"v": 2}), StatusCode::BAD_REQUEST),
        (json!({"device_id": "has space"}), StatusCode::BAD_REQUEST),
        (json!({"device_name": ""}), StatusCode::BAD_REQUEST),
        (
            json!({"device_name": "x".repeat(49)}),
            StatusCode::BAD_REQUEST,
        ),
        (json!({"platform": "toaster"}), StatusCode::BAD_REQUEST),
    ] {
        let mut body = report("phone-a", "Alex's iPhone", true, Some(true));
        body.as_object_mut()
            .unwrap()
            .extend(mutate.as_object().cloned().unwrap());
        assert_eq!(
            send(&state, "alex", &body, now).unwrap_err().0,
            expect,
            "{mutate}"
        );
    }
    let mut anonymous = principal(false, "");
    anonymous.anonymous = true;
    let body = report("phone-z", "Anon", true, Some(true)).to_string();
    assert_eq!(
        accept_report(&state, &anonymous, body.as_bytes(), now)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn reports_are_rate_limited_per_device() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    let body = report("phone-a", "Alex's iPhone", true, Some(false));
    for i in 0..RATE_MAX {
        send(&state, "alex", &body, now + Duration::from_millis(i as u64)).unwrap();
    }
    assert_eq!(
        send(&state, "alex", &body, now + Duration::from_secs(1))
            .unwrap_err()
            .0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another device is unaffected; the window moves on.
    send(
        &state,
        "alex",
        &report("phone-b", "Alex's iPad", true, Some(false)),
        now,
    )
    .unwrap();
    send(
        &state,
        "alex",
        &body,
        now + RATE_WINDOW + Duration::from_secs(1),
    )
    .unwrap();
    // Devices per account are bounded.
    for i in 2..MAX_DEVICES_PER_USER {
        send(
            &state,
            "alex",
            &report(&format!("dev-{i}"), "Spare", true, Some(false)),
            now,
        )
        .unwrap();
    }
    let error = send(
        &state,
        "alex",
        &report("dev-x", "One too many", true, Some(false)),
        now,
    )
    .unwrap_err();
    assert_eq!(error.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn settings_are_admin_only_validated_audited_and_persisted() {
    let state = crate::state::tests::test_app_state().await;
    let dir = std::env::temp_dir().join(format!("gs-proximity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    load(&state, dir.clone());
    assert_eq!(
        update_settings(&state, &principal(false, "op"), br#"{"enabled":true}"#)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    for body in [
        r#"{"radius_m":24}"#,
        r#"{"radius_m":2001}"#,
        r#"{"exit_margin_m":4}"#,
        r#"{"heartbeat_timeout_s":10}"#,
        r#"{"stale_policy":"ignore"}"#,
        r#"{"stale_policy":"block"}"#,
        r#"{"surprise":true}"#,
    ] {
        assert_eq!(
            update_settings(&state, &admin(), body.as_bytes())
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST,
            "{body}"
        );
    }
    let status = update_settings(
        &state,
        &admin(),
        br#"{"enabled":true,"radius_m":300,"exit_margin_m":40,"stale_policy":"warn","heartbeat_timeout_s":90}"#,
    )
    .unwrap();
    assert_eq!(status.settings.radius_m, 300);
    assert!(
        status.blocked_commands.contains(&"StartFill")
            && status.blocked_commands.contains(&"Launch")
    );
    let saved: Settings = serde_json::from_slice(&std::fs::read(dir.join(FILE)).unwrap()).unwrap();
    assert_eq!(saved, status.settings);
    // A fresh station reads it back.
    let other = crate::state::tests::test_app_state().await;
    load(&other, dir.clone());
    assert_eq!(crate::proximity_lock::status(&other).settings, saved);
    let audit = state.proximity.audit();
    assert_eq!(audit.len(), 1);
    assert!(
        audit[0].text.contains("heartbeat timeout 60 s -> 90 s"),
        "{}",
        audit[0].text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn controls_are_disabled_with_the_reason_and_safing_stays_enabled() {
    let state = crate::state::tests::test_app_state().await;
    enable(
        &state,
        json!({"blocks": {"arming": true, "fill": true, "launch": true, "manual_valves": true}}),
    );
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        Instant::now(),
    )
    .unwrap();
    let control =
        |cmd: &str, enabled: bool, actuated: Option<bool>| crate::sequences::ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: None,
            cmd: cmd.into(),
            enabled,
            blink: crate::sequences::BlinkMode::None,
            actuated,
            requested: None,
            network_note: None,
            progress: None,
        };
    let mut policy = crate::sequences::ActionPolicyMsg {
        command_flags: Default::default(),
        local_phase_controls: false,
        local_phase_controls_reason: None,
        launch_zero: None,
        station_recovery: None,
        hitl_launch_reset: None,
        key_enabled: true,
        software_buttons_enabled: true,
        controls: vec![
            control("StartFill", true, None),
            control("Nitrogen", true, Some(true)),
            control("Nitrous", true, Some(false)),
            control("Abort", true, None),
            control("Dump", true, Some(false)),
            control("NitrousClose", true, None),
            control("Launch", false, None),
        ],
    };
    policy.controls[6].disabled_reason = Some("Not Armed.".into());
    project_policy(&state, &mut policy);
    let get = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .unwrap()
            .clone()
    };
    let fill = get("StartFill");
    assert!(!fill.enabled);
    assert_eq!(
        fill.disabled_reason.as_deref(),
        Some("Proximity lock: 1 person within 150 m of the pad (Alex's iPhone).")
    );
    // The lock alone: the short line is shown only when someone tries it.
    assert_eq!(
        fill.attempt_message.as_deref(),
        Some("Refused: proximity lock (Alex's iPhone within 150 m)")
    );
    // Manual valves are never disabled (or marked) for the lock.
    for valve in ["Nitrogen", "Nitrous"] {
        assert!(get(valve).enabled, "{valve}");
        assert_eq!(get(valve).attempt_message, None, "{valve}");
    }
    for safe in ["Abort", "Dump", "NitrousClose"] {
        assert!(get(safe).enabled, "{safe}");
    }
    assert_eq!(
        get("Launch").disabled_reason.as_deref(),
        Some("Not Armed. Also: Proximity lock: 1 person within 150 m of the pad (Alex's iPhone).")
    );
    // Disabled for another reason too: that reason is shown as before.
    assert_eq!(get("Launch").attempt_message, None);
}

#[tokio::test]
async fn the_command_path_answers_409_with_the_names() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        Instant::now(),
    )
    .unwrap();
    let (status, message) = crate::web::dispatch_authorized_command(
        state.clone(),
        principal(false, "op"),
        TelemetryCommand::StartFill,
        0,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        message,
        "StartFill refused. Proximity lock: 1 person within 150 m of the pad (Alex's iPhone)."
    );
    // Abort is never refused.
    let (status, _) = crate::web::dispatch_authorized_command(
        state.clone(),
        principal(false, "op"),
        TelemetryCommand::Abort,
        0,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn automatic_arming_waits_while_active() {
    let state = crate::state::tests::test_app_state().await;
    assert!(!holds_automatic_arming(&state));
    enable(&state, json!({}));
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        Instant::now(),
    )
    .unwrap();
    assert!(holds_automatic_arming(&state));
    assert!(
        holds_automatic_arming(&state),
        "announced once, held every tick"
    );
    enable(
        &state,
        json!({"blocks": {"arming": false, "fill": true, "launch": true}}),
    );
    assert!(!holds_automatic_arming(&state));
}

#[tokio::test]
async fn status_and_recorded_row_shapes() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    let mut out = report("bo-1", "Bo's Pixel", false, None);
    out["opt_out"] = json!("user");
    send(&state, "bo", &out, now).unwrap();
    send(
        &state,
        "cy",
        &report("cy-1", "Cy's phone", true, Some(false)),
        now,
    )
    .unwrap();
    let status = state.proximity.status_at(now, pad());
    assert_eq!(
        status.summary,
        "Proximity lock: 2 devices reporting, 1 in range (Alex's iPhone), 1 opted out"
    );
    let json = serde_json::to_value(&status).unwrap();
    let keys: std::collections::BTreeSet<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "active",
            "allowed_commands",
            "blocked_commands",
            "condition",
            "gateable_commands",
            "counts",
            "devices",
            "heartbeat_interval_s",
            "pad",
            "reason",
            "settings",
            "summary",
        ]
        .into()
    );
    assert_eq!(json["pad"], json!({"lat_deg": 31.0, "lon_deg": -102.0}));
    assert_eq!(json["settings"]["stale_policy"], "warn");
    let row = status_row(&status);
    let crate::telemetry_db::DbWrite::Telemetry {
        data_type,
        payload_json,
        ..
    } = row
    else {
        panic!()
    };
    assert_eq!(data_type, "GS_PROXIMITY_LOCK");
    assert!(
        !payload_json.contains("Alex"),
        "the recording logs counts, not names: {payload_json}"
    );
    let payload: Value = serde_json::from_str(&payload_json).unwrap();
    assert_eq!(
        (
            payload["in_range"].as_u64(),
            payload["opted_out"].as_u64(),
            payload["active"].as_bool()
        ),
        (Some(1), Some(1), Some(true))
    );
}

#[tokio::test]
async fn the_safety_catalog_shows_the_live_lock() {
    let state = crate::state::tests::test_app_state().await;
    let rule = |state: &AppState| {
        crate::safety_catalog::catalog(state)
            .sections
            .into_iter()
            .flat_map(|s| s.rules)
            .find(|r| r.id == "proximity-lock")
            .unwrap()
            .summary
    };
    assert!(rule(&state).contains("Now: Off"), "{}", rule(&state));
    enable(&state, json!({}));
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        Instant::now(),
    )
    .unwrap();
    let summary = rule(&state);
    assert!(
        summary.contains("within 150 m")
            && summary.contains(
                "Now: ACTIVE. Proximity lock: 1 person within 150 m of the pad (Alex's iPhone)."
            ),
        "{summary}"
    );
    assert!(
        summary.contains("arming, fill/pressurizing, launch/ignition"),
        "{summary}"
    );
}

#[tokio::test]
async fn an_rrls_judges_forwarded_names_by_the_mirrored_controls() {
    let state = crate::state::tests::test_app_state().await;
    enable(
        &state,
        json!({"blocks": {"arming": true, "fill": true, "launch": true, "manual_valves": true}}),
    );
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        Instant::now(),
    )
    .unwrap();
    let mut policy = crate::sequences::default_action_policy();
    if let Some(control) = policy.controls.iter_mut().find(|c| c.cmd == "Nitrogen") {
        control.actuated = Some(true);
    }
    state.set_pending_umbilical_valve_state(
        crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8,
        true,
    );
    state.set_action_policy(policy);
    assert_eq!(
        rrls_forward_refusal(&state, "Nitrogen", Some("op")),
        None,
        "closing an open supply"
    );
    assert_eq!(
        rrls_forward_refusal(&state, "NitrogenClose", Some("op")),
        None
    );
    assert_eq!(rrls_forward_refusal(&state, "Abort", Some("op")), None);
    assert_eq!(
        rrls_forward_refusal(&state, "Nitrous", Some("op")),
        None,
        "manual valves are never gated"
    );
    assert!(
        rrls_forward_refusal(&state, "StartFill", Some("op"))
            .unwrap()
            .contains("Alex's iPhone")
    );
    assert!(rrls_forward_refusal(&state, "Launch", Some("op")).is_some());
}

#[tokio::test]
async fn unknown_devices_say_why() {
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    // Field report: an iPhone kept reporting with in_range null and no
    // accuracy or reference (no pad location set at the station).
    let mut no_reference = report("phone-r", "rylan's iPhone", true, None);
    no_reference["cannot_tell"] = json!("no_reference");
    no_reference["accuracy"] = Value::Null;
    no_reference["reference"] = Value::Null;
    send(&state, "rylan", &no_reference, now).unwrap();
    let mut no_fix = report("watch-c", "Cy's phone", true, None);
    no_fix["cannot_tell"] = json!("no_fix");
    send(&state, "cy", &no_fix, now).unwrap();
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now - Duration::from_secs(61),
    )
    .unwrap();
    let status = state.proximity.status_at(now, pad());
    assert_eq!(status.counts.unknown, 3, "{status:?}");
    let warning = status.warning.as_deref().unwrap();
    assert!(
        warning.contains("rylan's iPhone: cannot tell: no pad location set at the station"),
        "{warning}"
    );
    assert!(
        warning.contains("Cy's phone: cannot tell: no recent location fix on the device"),
        "{warning}"
    );
    assert!(
        warning.contains("Bo's Pixel: no report for over 60 s"),
        "{warning}"
    );
    let by_name = |name: &str| {
        status
            .devices
            .iter()
            .find(|d| d.name == name)
            .unwrap()
            .clone()
    };
    assert_eq!(
        by_name("rylan's iPhone").cannot_tell,
        Some(CannotTell::NoReference)
    );
    assert_eq!(by_name("Cy's phone").cannot_tell, Some(CannotTell::NoFix));
    assert_eq!(by_name("Bo's Pixel").cannot_tell, None);
    assert_eq!(
        by_name("Bo's Pixel").unknown_reason.as_deref(),
        Some("no report for over 60 s")
    );
    let json = serde_json::to_value(by_name("rylan's iPhone")).unwrap();
    assert_eq!(json["cannot_tell"], "no_reference");
    // A definite answer clears the reason; a reason with in_range set is ignored.
    let mut definite = report("phone-r", "rylan's iPhone", true, Some(false));
    definite["cannot_tell"] = json!("no_fix");
    send(&state, "rylan", &definite, now).unwrap();
    let device = state
        .proximity
        .status_at(now, pad())
        .devices
        .into_iter()
        .find(|d| d.name == "rylan's iPhone")
        .unwrap();
    assert_eq!(
        (device.state, device.cannot_tell, device.unknown_reason),
        (DeviceState::OutOfRange, None, None)
    );
    // The audit names the reason too.
    refresh_at(&state, now);
    assert!(
        state.proximity.audit().iter().any(|e| e.kind == AuditKind::Unknown
            && e.text.contains("Cy's phone (cy) position unknown (cannot tell: no recent location fix on the device)")),
        "{:#?}",
        state.proximity.audit()
    );
    // ...but it is not broadcast: the clients show it in the Actions tab,
    // from the status, to the accounts that act on it.
    assert!(
        !state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains("position unknown")),
        "an unknown device is not a page-wide notification"
    );
    // An unknown reason value is refused like any other bad field.
    let mut bad = report("phone-r", "rylan's iPhone", true, None);
    bad["cannot_tell"] = json!("somewhere");
    assert_eq!(
        send(&state, "rylan", &bad, now).unwrap_err().0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn clearing_or_moving_the_pad_drops_in_range_reports() {
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    let status = send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert!(status.active);

    // Pad cleared: the old "in range" no longer counts and nothing is refused.
    set_pad(None);
    let status = state.proximity.status_at(now, None);
    assert!(!status.active, "{:?}", status.reason);
    assert_eq!(status.counts.in_range, 0);
    assert_eq!(refusal_at(&state, &TelemetryCommand::Launch, now), None);
    let device = &status.devices[0];
    assert_eq!(device.state, DeviceState::Unknown);
    assert_eq!(
        device.unknown_reason.as_deref(),
        Some("cannot tell: no pad location set at the station")
    );

    // Setting the pad again does not bring the old verdict back.
    set_pad(pad());
    let status = state.proximity.status_at(now, pad());
    assert_eq!(status.counts.in_range, 0);

    // A pad moved elsewhere also waits for fresh reports.
    let status = send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert_eq!(status.counts.in_range, 1);
    let moved = Some(Pad {
        lat_deg: 31.01,
        lon_deg: -102.0,
    });
    set_pad(moved);
    let status = state.proximity.status_at(now, moved);
    assert_eq!(status.counts.in_range, 0);
    let status = send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    assert_eq!(status.counts.in_range, 1);
    assert!(status.active);
}
