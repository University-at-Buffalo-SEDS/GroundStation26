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
