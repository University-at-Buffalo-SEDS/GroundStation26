use super::*;
#[tokio::test]
async fn clock_permission_requires_a_current_enabled_user_and_is_revocable() {
    use crate::recording_export::tests::{TestDirectory, export_state};
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    let config = |allowed: bool, disabled: bool| {
        serde_json::json!({
            "version":1, "anonymous":{"view_data":true,"set_system_time":true},
            "users":[{"username":"clock-user", "password":{"iterations":120000,"salt_b64":"","hash_b64":""},
                "permissions":{"view_data":true,"send_commands":true,"set_system_time":allowed},"disabled":disabled}]
        })
    };
    let save = |allowed, disabled| {
        std::fs::write(
            root.0.join("auth.json"),
            config(allowed, disabled).to_string(),
        )
        .unwrap()
    };
    save(true, false);
    assert!(
        state
            .auth
            .authorize_token(&state.auth_db, None, Permission::SetSystemTime)
            .await
            .is_err()
    );
    let now = snapshot(false).utc_ms as i64;
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'clock-user','session',1,1,?,?)").bind(crate::auth::session_row_key("clock-test"))
        .bind(now).bind(now+60000).execute(&state.auth_db).await.unwrap();
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("clock-test"),
                Permission::SetSystemTime
            )
            .await
            .is_ok()
    );
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    assert!(state.topology_router.set(router.clone()).is_ok());
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        "Bearer clock-test".parse().unwrap(),
    );
    let mut previous = 0;
    for flight_state in 0..=15 {
        *state.state.lock().unwrap() = crate::types::u8_to_flight_state(flight_state).unwrap();
        let utc_ms = 1_800_000_000_000 + i64::from(flight_state) * 60_000;
        let reply = sync_network(
            State(state.clone()),
            headers.clone(),
            Json(SyncRequest::Client { utc_ms }),
        )
        .await;
        assert_eq!(
            reply.status(),
            StatusCode::OK,
            "UTC setter in state {flight_state}"
        );
        let reading = router.network_time().unwrap().unix_time_ms.unwrap();
        // SEDSnet slews subsequent corrections instead of jumping running
        // network clocks. Flight state must not prevent accepting a source.
        assert!(reading >= previous);
        previous = reading;
    }
    save(false, false);
    assert!(
        !sync_network(
            State(state.clone()),
            headers.clone(),
            Json(SyncRequest::Client {
                utc_ms: 1_900_000_000_000
            })
        )
        .await
        .status()
        .is_success()
    );
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("clock-test"),
                Permission::SetSystemTime
            )
            .await
            .is_err()
    );
    save(true, true);
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("clock-test"),
                Permission::SetSystemTime
            )
            .await
            .is_err()
    );
    save(true, false);
    sqlx::query("UPDATE auth_sessions SET expires_at_ms=0")
        .execute(&state.auth_db)
        .await
        .unwrap();
    assert!(
        state
            .auth
            .authorize_token(
                &state.auth_db,
                Some("clock-test"),
                Permission::SetSystemTime
            )
            .await
            .is_err()
    );
    // All rejected HTTP requests return before reaching the OS helper.
    let reply = sync(
        State(state),
        HeaderMap::new(),
        Json(SyncRequest::Client {
            utc_ms: 1_800_000_000_000,
        }),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
}
#[test]
fn timestamp_is_validated_and_not_shell_input() {
    assert_eq!(time_argument(1_800_000_000_123).unwrap(), "@1800000000.123");
    for invalid in [-1, 0, i64::MAX, 4_102_444_800_000] {
        assert!(time_argument(invalid).is_err());
    }
    assert!(
        serde_json::from_str::<SyncRequest>(r#"{"source":"client","utc_ms":"; reboot"}"#).is_err()
    );
}
#[test]
fn clock_authority_is_separate_and_defaults_off() {
    let p: crate::auth::Permissions =
        serde_json::from_str(r#"{"view_data":true,"send_commands":true}"#).unwrap();
    assert!(!p.allows(Permission::SetSystemTime));
    let p: crate::auth::Permissions = serde_json::from_str(r#"{"set_system_time":true}"#).unwrap();
    assert!(p.allows(Permission::SetSystemTime));
    assert!(!p.allows(Permission::SendCommands));
}
#[test]
fn kernel_capability_is_distinct_from_application_permission() {
    assert!(capability_from_linux_status(
        "Name:\tstation\nCapEff:\t0000000002000000\n"
    ));
    assert!(!capability_from_linux_status("CapEff:\t0000000000000000\n"));
    assert!(!capability_from_linux_status("CapEff: not-hex"));
    assert!(!capability_from_linux_status(""));
    let denied = snapshot(false);
    assert!(!denied.can_set_system_time && !denied.set_system_time_permission);
    #[cfg(not(target_os = "linux"))]
    assert!(
        snapshot(true)
            .system_time_unavailable_reason
            .unwrap()
            .contains("Linux")
    );
}

#[tokio::test]
async fn explicit_os_update_then_checked_network_source_uses_only_injected_setter() {
    use std::sync::atomic::{AtomicI64, Ordering};
    let observed = AtomicI64::new(0);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    let desired = 1_800_000_000_123;
    update_os_and_network_time(
        desired,
        |utc| {
            observed.store(utc, Ordering::Relaxed);
            async { Ok(()) }
        },
        |utc| select_client_network_source(&router, utc),
    )
    .await
    .unwrap();
    assert_eq!(observed.load(Ordering::Relaxed), desired);
    let reading = router.network_time_ms().unwrap();
    assert!((desired as u64..desired as u64 + 1000).contains(&reading));
    refresh_network_source(&router, 1_900_000_000_000);
    assert!(router.network_time_ms().unwrap() < desired as u64 + 1000);
}

#[tokio::test]
async fn clock_update_failures_report_which_side_changed() {
    use std::cell::Cell;
    let os_calls = Cell::new(0);
    let network_calls = Cell::new(0);
    let invalid = update_os_and_network_time(
        -1,
        |_| {
            os_calls.set(os_calls.get() + 1);
            async { Ok(()) }
        },
        |_| {
            network_calls.set(network_calls.get() + 1);
            Ok(())
        },
    )
    .await;
    assert!(invalid.is_err());
    assert_eq!((os_calls.get(), network_calls.get()), (0, 0));
    let failed = update_os_and_network_time(
        1_800_000_000_000,
        |_| {
            os_calls.set(os_calls.get() + 1);
            async { Err("mock kernel denied clock update".into()) }
        },
        |_| {
            network_calls.set(network_calls.get() + 1);
            Ok(())
        },
    )
    .await
    .unwrap_err();
    assert!(failed.contains("kernel denied"));
    assert_eq!((os_calls.get(), network_calls.get()), (1, 0));
    let partial = update_os_and_network_time(
        1_800_000_000_000,
        |_| {
            os_calls.set(os_calls.get() + 1);
            async { Ok(()) }
        },
        |_| {
            network_calls.set(network_calls.get() + 1);
            Err("mock SDK admission failure".into())
        },
    )
    .await
    .unwrap_err();
    assert!(
        partial.contains("OS clock was updated")
            && partial.contains("network UTC source was not accepted")
    );
    assert_eq!((os_calls.get(), network_calls.get()), (2, 1));
}
#[tokio::test]
async fn flight_sim_refuses_actual_os_setter_before_platform_or_privilege_checks() {
    if crate::flight_sim_runtime::enabled() {
        let error = super::set_os_time(1_800_000_000_000)
            .await
            .expect_err("FlightSim must never call clock_settime");
        assert!(error.contains("isolated FlightSim"), "{error}");
        return;
    }
    let output=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact","system_clock::tests::flight_sim_refuses_actual_os_setter_before_platform_or_privilege_checks","--nocapture"])
        .env("GS_EXECUTION_MODE","flight_sim").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
