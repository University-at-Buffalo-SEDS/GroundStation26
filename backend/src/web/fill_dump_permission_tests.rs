//! The fill and dump test's Start begins the existing fill and its Open Dump
//! and Vent runs Cancel fill: each needs that control's permission too.
use super::command_dispatch_tests::preauth_fixture;
use super::*;

fn allow_only(root: &std::path::Path, allowed: &[&str]) {
    std::fs::write(
        root.join("auth.json"),
        serde_json::json!({"users":[{
            "username":"operator", "roles":[], "password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"send_commands":true},
            "command_access":{"allowed_commands": allowed}
        }]})
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn start_and_open_dump_check_the_fill_controls_allow_list() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let (directory, state, mut commands, headers) = preauth_fixture().await;
    allow_only(&directory.0, &["StartFillDumpTest", "OpenDumpForTest"]);
    for cmd in [
        TelemetryCommand::StartFillDumpTest,
        TelemetryCommand::OpenDumpForTest,
    ] {
        let result = send_command(State(state.clone()), headers.clone(), Json(cmd.clone())).await;
        assert_eq!(
            result,
            (StatusCode::FORBIDDEN, "command not allowed".to_string()),
            "{cmd:?}"
        );
    }
    assert!(commands.try_recv().is_err(), "nothing was queued");
    // With StartFill and CancelFill allowed too, the permission passes and
    // only the station's own admission decides (no test is running here).
    allow_only(
        &directory.0,
        &[
            "StartFillDumpTest",
            "OpenDumpForTest",
            "StartFill",
            "CancelFill",
        ],
    );
    state.last_command_ms.lock().unwrap().clear();
    let result = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::OpenDumpForTest),
    )
    .await;
    assert_ne!(result.1, "command not allowed");
    assert!(commands.try_recv().is_err(), "refused by admission");
}

#[tokio::test]
async fn a_proxied_start_without_a_token_is_refused_before_anything_is_queued() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let (_directory, state, mut commands, _headers) = preauth_fixture().await;
    let principal = crate::auth::AuthPrincipal {
        roles: Vec::new(),
        username: Some("operator".into()),
        permissions: crate::auth::Permissions {
            view_data: true,
            send_commands: true,
            ..Default::default()
        },
        expires_at_ms: None,
        anonymous: false,
        session_type: Some("session".into()),
        command_access: Default::default(),
        calibration_access: Default::default(),
    };
    let result = dispatch_proxied_command(
        state.clone(),
        principal,
        TelemetryCommand::StartFillDumpTest,
        None,
    )
    .await;
    assert_eq!(
        result,
        (
            StatusCode::FORBIDDEN,
            crate::gse::fill_dump::TOKEN_REFUSAL.to_string()
        )
    );
    assert!(commands.try_recv().is_err(), "nothing was queued");
}
