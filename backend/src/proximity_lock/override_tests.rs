//! The pad-centred geofence, the station-served exemptions, safing under
//! the lock, and the override and one-device ignore in every station mode.
use super::tests::*;
use super::*;
use serde_json::json;

const MODES: [crate::station_mode::Mode; 5] = [
    crate::station_mode::Mode::Normal,
    crate::station_mode::Mode::Testing,
    crate::station_mode::Mode::TestFire,
    crate::station_mode::Mode::Hitl,
    crate::station_mode::Mode::IntegratedGroundTest,
];

/// Safing that must run whatever the lock says.
const ALWAYS: [&str; 3] = ["Abort", "CancelFill", "PauseFill"];

fn device_id(state: &AppState, name: &str) -> String {
    status(state)
        .devices
        .into_iter()
        .find(|d| d.name == name)
        .unwrap()
        .id
}

#[tokio::test]
async fn the_geofence_is_the_pad_and_no_pad_only_warns() {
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
    // Pad set, everyone out of range: nothing refused; the status serves the
    // pad as the only coordinates.
    let with_pad = status(&state);
    assert!(!with_pad.active, "{with_pad:?}");
    assert_eq!(with_pad.pad, pad());
    // No pad: distance cannot be checked, so the lock only warns and says
    // why; nothing is refused for proximity (in every station mode: this
    // test runs in each). The live rocket position is never a stand-in.
    set_pad(None);
    let no_pad = status(&state);
    assert!(
        !no_pad.active && !no_pad.condition && no_pad.pad.is_none(),
        "{no_pad:?}"
    );
    assert_eq!(no_pad.reason, None);
    let warning = no_pad.warning.as_deref().unwrap();
    assert!(
        warning.contains(NO_PAD)
            && warning.contains("distance cannot be checked")
            && warning.contains("devices near the pad are not detected")
            && warning.contains("automatic fill pause cannot trigger")
            && warning.contains("warning only"),
        "{warning}"
    );
    for name in ALWAYS
        .iter()
        .copied()
        .chain(["ValveSelfTest", "NitrogenTest", "StartFill"])
    {
        assert_eq!(refusal_at(&state, &cmd(name), now), None, "{name}");
    }
    // Bo's verdict was measured against the pad that is now gone.
    assert_eq!(no_pad.counts.unknown, 1, "{no_pad:?}");
    // A device that cannot tell (no pad) only warns.
    let mut cannot_tell = report("phone-c", "Cy's phone", true, None);
    cannot_tell["cannot_tell"] = json!("no_reference");
    send(&state, "cy", &cannot_tell, now).unwrap();
    let blocked_policy = status(&state);
    assert!(
        !blocked_policy.active && blocked_policy.counts.unknown == 2,
        "{blocked_policy:?}"
    );
    assert_eq!(refusal_at(&state, &TelemetryCommand::StartFill, now), None);
    // A report measured against anything but the pad is refused.
    let mut rocket = report("pixel-b", "Bo's Pixel", true, Some(false));
    rocket["reference"] = json!("rocket");
    assert_eq!(
        send(&state, "bo", &rocket, now).unwrap_err().0,
        StatusCode::BAD_REQUEST
    );
    set_pad(pad());
}

#[tokio::test]
async fn exemptions_come_from_the_settings_and_safing_cannot_be_gated() {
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
    // Defaults: the safing commands, the valve self-test and the nitrogen
    // pressure test are exempt and served as allowed; the rest is served as
    // blocked.
    let s = status(&state);
    assert_eq!(
        s.settings.exempt_commands,
        [
            "Abort",
            "CancelFill",
            "PauseFill",
            "ValveSelfTest",
            "NitrogenTest"
        ]
    );
    for name in ALWAYS
        .iter()
        .copied()
        .chain(["ValveSelfTest", "NitrogenTest"])
    {
        assert!(s.allowed_commands.iter().any(|a| a == name), "{name}");
        assert!(!s.blocked_commands.contains(&name), "{name}");
    }
    for name in [
        "StartFill",
        "ContinueFillSequence",
        "Turbocharge",
        "Launch",
        "Postinit",
    ] {
        assert!(s.blocked_commands.contains(&name), "{name}");
    }
    assert!(refusal_at(&state, &cmd("NitrogenTest"), now).is_none());
    // The station decides: gate the nitrogen test again, exempt Turbocharge.
    // Removing the safing commands changes nothing for them.
    enable(
        &state,
        json!({"exempt_commands": ["ValveSelfTest", "Turbocharge"]}),
    );
    let s = status(&state);
    assert!(s.blocked_commands.contains(&"NitrogenTest"));
    assert!(!s.blocked_commands.contains(&"Turbocharge"));
    assert!(refusal_at(&state, &cmd("NitrogenTest"), now).is_some());
    assert_eq!(refusal_at(&state, &cmd("Turbocharge"), now), None);
    for name in ALWAYS {
        assert_eq!(refusal_at(&state, &cmd(name), now), None, "{name}");
        assert!(s.allowed_commands.iter().any(|a| a == name), "{name}");
    }
    // Only commands the lock knows may be listed, once each.
    for bad in [
        json!({"exempt_commands": ["Teleport"]}),
        json!({"exempt_commands": ["Launch", "Launch"]}),
    ] {
        assert_eq!(
            update_settings(&state, &admin(), bad.to_string().as_bytes())
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    // The change is audited.
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::Settings && e.text.contains("exempt commands"))
    );
}

#[tokio::test]
async fn abort_cancel_and_pause_run_in_range_unknown_and_without_a_pad() {
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    enable(&state, json!({}));
    let now = Instant::now();
    let check = |label: &str| {
        assert!(status(&state).active, "{label}: the lock is active");
        for name in ALWAYS {
            assert_eq!(refusal_at(&state, &cmd(name), now), None, "{label}: {name}");
        }
        assert!(
            refusal_at(&state, &TelemetryCommand::StartFill, now).is_some(),
            "{label}"
        );
    };
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    check("in range");
    let mut unknown = report("phone-a", "Alex's iPhone", true, None);
    unknown["cannot_tell"] = json!("no_fix");
    send(&state, "alex", &unknown, now).unwrap();
    // An unknown device only warns: nothing is refused.
    assert!(!status(&state).active, "unknown only warns");
    for name in ALWAYS.into_iter().chain(["StartFill"]) {
        assert_eq!(refusal_at(&state, &cmd(name), now), None, "unknown: {name}");
    }
    // Without a pad nothing is refused (warning only).
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    set_pad(None);
    assert!(!status(&state).active, "no pad only warns");
    for name in ALWAYS.into_iter().chain(["StartFill"]) {
        assert_eq!(refusal_at(&state, &cmd(name), now), None, "no pad: {name}");
    }
    set_pad(pad());
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        now,
    )
    .unwrap();
    check("in range, pad set again");
    // Over the command path too: Abort is accepted while locked.
    let (code, _) = crate::web::dispatch_authorized_command(
        state.clone(),
        principal(false, "op"),
        TelemetryCommand::Abort,
        0,
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn the_override_and_a_device_ignore_work_in_every_station_mode() {
    for mode in MODES {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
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
        assert!(
            refusal_at(&state, &TelemetryCommand::StartFill, now).is_some(),
            "{mode:?}"
        );
        // Whole-lock override by a command-permission session, confirmed,
        // then ended; a view-only session may not start it.
        assert_eq!(
            start_override(
                &state,
                &viewer(),
                br#"{"minutes":5,"reason":"stuck phone","confirm":true}"#,
                now,
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN,
            "{mode:?}"
        );
        start_override(
            &state,
            &principal(false, "op"),
            br#"{"minutes":5,"reason":"stuck phone","confirm":true}"#,
            now,
        )
        .unwrap_or_else(|e| panic!("{mode:?}: {e:?}"));
        assert_eq!(
            refusal_at(&state, &TelemetryCommand::StartFill, now),
            None,
            "{mode:?}"
        );
        end_override(&state, &principal(false, "op")).unwrap();
        assert!(refusal_at(&state, &TelemetryCommand::StartFill, now).is_some());
        // Ignore only the stuck device.
        let id = device_id(&state, "Alex's iPhone");
        let body = json!({"id": id, "minutes": 5, "reason": "phone crashed in the trailer", "confirm": true});
        assert_eq!(
            start_ignore(&state, &viewer(), body.to_string().as_bytes(), now)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN,
            "{mode:?}"
        );
        let status = start_ignore(
            &state,
            &principal(false, "op"),
            body.to_string().as_bytes(),
            now,
        )
        .unwrap_or_else(|e| panic!("{mode:?}: {e:?}"));
        assert!(!status.active, "{mode:?}: {status:?}");
        assert_eq!(status.counts.ignored, 1);
        assert_eq!(
            refusal_at(&state, &TelemetryCommand::StartFill, now),
            None,
            "{mode:?}"
        );
        end_ignore(
            &state,
            &principal(false, "op"),
            json!({"id": id}).to_string().as_bytes(),
        )
        .unwrap();
        assert!(refusal_at(&state, &TelemetryCommand::StartFill, now).is_some());
        // Abort is never refused in any mode.
        assert_eq!(refusal_at(&state, &TelemetryCommand::Abort, now), None);
        // Without a pad the lock only warns in every mode: a device that
        // cannot tell does not block and the gated commands run.
        set_pad(None);
        let mut cannot_tell = report("phone-a", "Alex's iPhone", true, None);
        cannot_tell["cannot_tell"] = json!("no_reference");
        send(&state, "alex", &cannot_tell, now).unwrap();
        let no_pad = super::status(&state);
        assert!(
            !no_pad.active
                && no_pad
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains(NO_PAD)),
            "{mode:?}: {no_pad:?}"
        );
        assert_eq!(
            refusal_at(&state, &TelemetryCommand::StartFill, now),
            None,
            "{mode:?}"
        );
        set_pad(pad());
    }
}

#[tokio::test]
async fn a_device_ignore_needs_command_permission_is_confirmed_scoped_audited_and_expires() {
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
    let id = device_id(&state, "Alex's iPhone");
    let body = |confirm: bool, minutes: u32| {
        json!({"id": id, "minutes": minutes, "reason": "stuck in range", "confirm": confirm})
            .to_string()
    };
    assert_eq!(
        start_ignore(&state, &viewer(), body(true, 5).as_bytes(), now)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );
    for bad in [body(false, 5), body(true, 0), body(true, 31)] {
        assert_eq!(
            start_ignore(&state, &admin(), bad.as_bytes(), now)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let missing = json!({"id": "nope", "minutes": 5, "reason": "stuck", "confirm": true});
    assert_eq!(
        start_ignore(&state, &admin(), missing.to_string().as_bytes(), now)
            .unwrap_err()
            .0,
        StatusCode::NOT_FOUND
    );
    // Command permission is enough (no administrator needed).
    let status = start_ignore(
        &state,
        &principal(false, "op"),
        body(true, 5).as_bytes(),
        now,
    )
    .unwrap();
    let alex = status
        .devices
        .iter()
        .find(|d| d.name == "Alex's iPhone")
        .unwrap();
    let ignored = alex.ignored.as_ref().expect("shown on the device");
    assert_eq!((ignored.by.as_str(), ignored.remaining_s), ("op", 300));
    assert!(
        status.summary.contains("1 ignored (Alex's iPhone)"),
        "{}",
        status.summary
    );
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::Ignored)
    );
    // Scoped: a second device in range still blocks.
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(true)),
        now,
    )
    .unwrap();
    let reason = refusal_at(&state, &TelemetryCommand::StartFill, now).unwrap();
    assert!(
        reason.contains("Bo's Pixel") && !reason.contains("Alex"),
        "{reason}"
    );
    send(
        &state,
        "bo",
        &report("pixel-b", "Bo's Pixel", true, Some(false)),
        now,
    )
    .unwrap();
    assert_eq!(refusal_at(&state, &TelemetryCommand::StartFill, now), None);
    // Expires by itself: Alex counts again.
    let after = now + Duration::from_secs(301);
    send(
        &state,
        "alex",
        &report("phone-a", "Alex's iPhone", true, Some(true)),
        after,
    )
    .unwrap();
    assert!(refusal_at(&state, &TelemetryCommand::StartFill, after).is_some());
    assert!(
        state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == AuditKind::IgnoreEnded && e.text.contains("expired"))
    );
    // Ending one that is not ignored is a 404.
    assert_eq!(
        end_ignore(
            &state,
            &principal(false, "op"),
            json!({"id": id}).to_string().as_bytes()
        )
        .unwrap_err()
        .0,
        StatusCode::NOT_FOUND
    );
}
