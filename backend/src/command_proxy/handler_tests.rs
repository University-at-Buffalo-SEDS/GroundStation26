use super::*;
use crate::{
    auth::{AuthManager, Permission},
    types::TelemetryCommand,
};
pub(super) fn child(name: &str, role: &str) -> bool {
    if std::env::var_os("GS_PROXY_HANDLER_CHILD").is_some() {
        return true;
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env("GS_PROXY_HANDLER_CHILD", "1")
        .env("GS_RRLS_ROLE", role)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    false
}
pub(super) fn configure() -> crate::rrls::Shared {
    crate::rrls::configure(&crate::comms_config::CommsLinkConfig::Serial {
        serial: crate::comms_config::SerialLinkConfig {
            port: "fixture-no-serial-open".into(),
            hardware_flow_control: false,
            rfd_profile: None,
            baud_rate: 115200,
            protocol: crate::comms_config::SerialProtocol::RawUart,
        },
    })
    .unwrap();
    let mesh = crate::rrls::settings_transport().unwrap();
    {
        let mut m = mesh.lock().unwrap();
        let now = m.now();
        m.tick(now);
    }
    mesh
}
pub(super) fn user(auth: &AuthManager, send: bool, time: bool, disabled: bool, commands: &[&str]) {
    std::fs::write(auth.path(),serde_json::to_vec(&serde_json::json!({"version":1,"users":[{"username":"operator","password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":send,"set_system_time":time},"command_access":{"allowed_commands":commands},"disabled":disabled}]})).unwrap()).unwrap();
}
pub(super) fn clients(p: &Pairing, r: &Pairing, view: Transport) -> (Runtime, Runtime, Transport) {
    let rv = Transport {
        sequence: view.sequence.wrapping_sub(1),
        ..view
    };
    let mut primary = Runtime::new(Role::Primary);
    let mut rr = Runtime::new(Role::Rrls);
    primary.connect(Some(view));
    rr.connect(Some(rv));
    let query = rr.query(r, rv).unwrap();
    let Received::Reply(reply) = primary
        .receive(p, view, crate::station_mode::local_mode(), &query)
        .unwrap()
    else {
        panic!("reply")
    };
    rr.receive(r, rv, Mode::Normal, &reply).unwrap();
    (primary, rr, rv)
}
#[expect(
    clippy::too_many_arguments,
    reason = "Fixture independently controls primary and recovery identities, sessions and operation"
)]
fn request(
    p: &Pairing,
    r: &Pairing,
    primary: &mut Runtime,
    rr: &Runtime,
    pv: Transport,
    rv: Transport,
    id: u8,
    operation: Operation,
) -> VerifiedRequest {
    let bytes = rr
        .request(
            r,
            rv,
            crate::station_mode::local_mode(),
            [id; 16],
            "operator".into(),
            operation,
        )
        .unwrap();
    let Received::Execute(request) = primary
        .receive(p, pv, crate::station_mode::local_mode(), &bytes)
        .unwrap()
    else {
        panic!("request")
    };
    request
}
#[tokio::test]
async fn primary_actual_dispatch_rechecks_actor_policy_and_nonblocking_admission() {
    if !child(
        "command_proxy::handler_tests::primary_actual_dispatch_rechecks_actor_policy_and_nonblocking_admission",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.action_policy.lock().unwrap().software_buttons_enabled = true;
    user(&state.auth, true, false, false, &["ToggleAvBayUnderglow"]);
    let work = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        1,
        Operation::Command("ToggleAvBayUnderglow".into()),
    );
    assert_eq!(execute_primary(state.clone(), &work).await, Outcome::Queued);
    assert!(matches!(
        rx.try_recv().unwrap(),
        TelemetryCommand::QueuedOperator { generation, command , .. }
            if generation == crate::gse::automatic_generation(&state)
                && matches!(*command, TelemetryCommand::ToggleAvBayUnderglow)
    ));
    assert!(rx.try_recv().is_err());
    let reply = primary.finish(&p, work.clone(), Outcome::Queued).unwrap();
    assert!(!reply.is_empty());
    user(&state.auth, true, false, true, &["ToggleFlightBuzzer"]);
    let denied = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        2,
        Operation::Command("ToggleFlightBuzzer".into()),
    );
    assert_eq!(
        execute_primary(state.clone(), &denied).await,
        Outcome::Denied
    );
    assert!(rx.try_recv().is_err());
    user(&state.auth, true, false, false, &["ToggleFlightBuzzer"]);
    let disallowed = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        3,
        Operation::Command("ToggleAvBayUnderglow".into()),
    );
    assert_eq!(
        execute_primary(state.clone(), &disallowed).await,
        Outcome::Denied
    );
    state.cmd_tx.try_send(TelemetryCommand::Postinit).unwrap();
    let full = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        4,
        Operation::Command("ToggleFlightBuzzer".into()),
    );
    assert_eq!(
        execute_primary(state.clone(), &full).await,
        Outcome::Unavailable
    );
    assert!(matches!(rx.try_recv().unwrap(), TelemetryCommand::Postinit));
    let after = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        5,
        Operation::Command("ToggleFlightBuzzer".into()),
    );
    assert_eq!(
        execute_primary(state.clone(), &after).await,
        Outcome::Queued
    );
    assert!(
        matches!(rx.try_recv().unwrap(), TelemetryCommand::QueuedOperator { generation, command , .. }
            if generation == crate::gse::automatic_generation(&state)
                && matches!(*command, TelemetryCommand::ToggleFlightBuzzer)),
        "a refused queue slot must not be recorded as an accepted duplicate"
    );
    state.action_policy.lock().unwrap().software_buttons_enabled = false;
    let interlock = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        6,
        Operation::Command("ToggleFlightBuzzer".into()),
    );
    assert_eq!(
        execute_primary(state.clone(), &interlock).await,
        Outcome::Denied
    );
    assert!(rx.try_recv().is_err());
    user(&state.auth, false, false, false, &[]);
    assert!(
        state
            .auth
            .paired_proxy_actor("operator", Permission::SendCommands)
            .is_err()
    );
    state.request_shutdown();
}
#[tokio::test]
async fn primary_network_utc_uses_its_current_time_permission_and_router() {
    if !child(
        "command_proxy::handler_tests::primary_network_utc_uses_its_current_time_permission_and_router",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    let router = Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
        Box::new(|| 0),
    ));
    state.topology_router.set(router.clone()).ok().unwrap();
    user(&state.auth, true, false, false, &[]);
    let denied = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        1,
        Operation::NetworkUtc(1_800_000_000_000),
    );
    assert_eq!(
        execute_primary(state.clone(), &denied).await,
        Outcome::Denied
    );
    assert_eq!(router.network_time_ms(), None);
    user(&state.auth, false, true, false, &[]);
    let allowed = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        2,
        Operation::NetworkUtc(1_800_000_000_000),
    );
    assert_eq!(
        execute_primary(state.clone(), &allowed).await,
        Outcome::Queued
    );
    assert_eq!(router.network_time_ms(), Some(1_800_000_000_000));
    let invalid = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        3,
        Operation::NetworkUtc(0),
    );
    assert_eq!(
        execute_primary(state.clone(), &invalid).await,
        Outcome::Invalid
    );
    state.request_shutdown();
}
#[tokio::test]
async fn recovery_cannot_execute_proxied_hardware_locally_even_with_granted_actor() {
    if !child(
        "command_proxy::handler_tests::recovery_cannot_execute_proxied_hardware_locally_even_with_granted_actor",
        "rrls",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    user(&state.auth, true, true, false, &[]);
    let principal = state
        .auth
        .paired_proxy_actor("operator", Permission::SendCommands)
        .unwrap();
    assert!(!state.is_command_allowed(&TelemetryCommand::ToggleAvBayUnderglow));
    assert_eq!(
        crate::web::dispatch_proxied_command(
            state.clone(),
            principal,
            TelemetryCommand::ToggleAvBayUnderglow,
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let pv = Transport {
        session: 7,
        sequence: 21,
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let work = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        1,
        Operation::Command("ToggleAvBayUnderglow".into()),
    );
    assert_eq!(execute_primary(state.clone(), &work).await, Outcome::Denied);
    assert!(rx.try_recv().is_err());
    state.request_shutdown();
}

#[tokio::test]
async fn recovery_submission_rechecks_session_is_bounded_and_never_claims_device_confirmation() {
    if !child(
        "command_proxy::handler_tests::recovery_submission_rechecks_session_is_bounded_and_never_claims_device_confirmation",
        "rrls",
    ) {
        return;
    }
    let (root, _, _) = super::tests::fixtures();
    let mesh = configure();
    // Complete real mesh HEALTH decoding instead of inventing a connected flag.
    let mut health = 7u32.to_le_bytes().to_vec();
    health.extend(20u32.to_le_bytes());
    health.push(1);
    let health = crate::rrls::encode(0, &health);
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.incoming(true, &health, now);
    }
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    user(
        &state.auth,
        true,
        false,
        false,
        &["ToggleAvBayUnderglow", "ToggleFlightBuzzer"],
    );
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token"))
        .execute(&state.auth_db).await.unwrap();
    let principal = state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap();
    {
        let mut broker = broker().lock().unwrap();
        broker.status.available = true;
        broker.status.supported_commands =
            vec!["ToggleAvBayUnderglow".into(), "ToggleFlightBuzzer".into()];
    }
    let operation = Operation::Command("ToggleAvBayUnderglow".into());
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), operation.clone())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let first = status();
    assert_eq!(first.pending.as_ref().unwrap().phase, "pending_primary");
    assert!(!first.pending.as_ref().unwrap().primary_accepted);
    assert!(!first.pending.as_ref().unwrap().device_confirmed);
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), operation)
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        status().pending.unwrap().request_id,
        first.pending.unwrap().request_id
    );
    assert_eq!(
        submit(
            &state,
            &principal,
            Some("fixture-token"),
            Operation::Command("ToggleFlightBuzzer".into())
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    user(&state.auth, true, false, true, &[]);
    assert_eq!(
        submit(
            &state,
            &principal,
            Some("fixture-token"),
            Operation::Command("ToggleFlightBuzzer".into())
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let id = broker().lock().unwrap().pending.as_ref().unwrap().id;
    finish_pending([0; 16], "accepted_by_primary", true, None);
    assert!(
        status().pending.is_some(),
        "unmatched results cannot confirm anything"
    );
    finish_pending(id, "accepted_by_primary", true, None);
    let last = status().last.unwrap();
    assert!(last.primary_accepted);
    assert!(!last.device_confirmed);
    let encoded = serde_json::to_string(&status()).unwrap();
    assert!(!encoded.contains("fixture-token"));
    // Revoking a credential cannot prove a request already handed to radio
    // never executed. Only a request never admitted to Mesh is definitively denied.
    user(&state.auth, true, false, false, &["ToggleFlightBuzzer"]);
    for attempts in [0, 1] {
        assert_eq!(
            submit(
                &state,
                &principal,
                Some("fixture-token"),
                Operation::Command("ToggleFlightBuzzer".into())
            )
            .await
            .status(),
            StatusCode::ACCEPTED
        );
        let mut pending = broker().lock().unwrap().pending.clone().unwrap();
        pending.attempts = attempts;
        finish_revoked(&pending);
        let last = status().last.unwrap();
        assert_eq!(last.phase, if attempts == 0 { "denied" } else { "unknown" });
        assert!(!last.primary_accepted && !last.device_confirmed);
    }
    state.request_shutdown();
}

#[tokio::test]
async fn recovery_websocket_policy_uses_primary_projection_and_new_signed_observations_publish_immediately()
 {
    if !child(
        "command_proxy::handler_tests::recovery_websocket_policy_uses_primary_projection_and_new_signed_observations_publish_immediately",
        "rrls",
    ) {
        return;
    }
    let (root, _, _) = super::tests::fixtures();
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    crate::primary_mirror::invalidate_control_observation(&state);
    let mut published = state.action_policy_tx.subscribe();
    state.set_action_policy(crate::sequences::ActionPolicyMsg {
        command_flags: Default::default(),
        local_phase_controls: false,
        local_phase_controls_reason: None,
        launch_zero: None,
        station_recovery: None,
        hitl_launch_reset: None,
        key_enabled: true,
        software_buttons_enabled: true,
        controls: vec![crate::sequences::ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: None,
            requested: None,
            network_note: None,
            progress: None,
            cmd: "ToggleAvBayUnderglow".into(),
            enabled: true,
            blink: crate::sequences::BlinkMode::None,
            actuated: Some(true),
        }],
    });
    let unknown = published.try_recv().unwrap();
    assert!(!unknown.key_enabled && !unknown.software_buttons_enabled);
    assert_eq!(unknown, state.action_policy_snapshot());
    assert!(
        !unknown
            .controls
            .iter()
            .any(|c| c.cmd == "ToggleAvBayUnderglow" && c.enabled)
    );
    // Valid optional presentation bytes represent a verified nonce/result at
    // this private boundary; tests do not create any hardware authority.
    let mut observation = vec![0; 57];
    observation[0] = 1;
    observation[1] = 3;
    let bit = command_catalog()
        .iter()
        .position(|c| *c == "ToggleAvBayUnderglow")
        .unwrap();
    observation[2..10].copy_from_slice(&(1u64 << bit).to_le_bytes());
    assert!(accept_presentation(&state, &observation, 0, [1; 16], 7));
    let current = published.try_recv().unwrap();
    assert!(current.key_enabled && current.software_buttons_enabled);
    assert!(
        current
            .controls
            .iter()
            .any(|c| c.cmd == "ToggleAvBayUnderglow" && c.enabled && c.actuated.is_none())
    );
    assert!(!accept_presentation(&state, &[255], 0, [1; 16], 7));
    assert!(published.try_recv().is_err());
    invalidate_presentation(&state);
    let expired = published.try_recv().unwrap();
    assert!(!expired.key_enabled && !expired.software_buttons_enabled);
    state.request_shutdown();
}

#[tokio::test]
async fn explicit_supply_close_authenticated_snapshot_keeps_inverse_pending_unknown_and_age_bounds()
{
    if !child(
        "command_proxy::handler_tests::explicit_supply_close_authenticated_snapshot_keeps_inverse_pending_unknown_and_age_bounds",
        "primary",
    ) {
        return;
    }
    let (_root, p, r) = super::tests::fixtures();
    let source = crate::state::tests::test_app_state().await;
    let receiver = crate::state::tests::test_app_state().await;
    source.set_action_policy(crate::sequences::default_action_policy());
    let report = |key: u8, on: bool| {
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            crate::telemetry_task::get_current_timestamp_ms(),
            Arc::<[u8]>::from(vec![key, u8::from(on)]),
        )
        .unwrap();
        crate::telemetry_task::apply_umbilical_status_at_ingress(&source, &packet).unwrap();
    };
    let view = Transport {
        session: 7,
        sequence: 21,
    };
    let remote = Transport {
        session: 7,
        sequence: 20,
    };
    let mut primary = Runtime::new(Role::Primary);
    let mut recovery = Runtime::new(Role::Rrls);
    primary.connect(Some(view));
    let mut receive_snapshot = || {
        recovery.connect(None);
        recovery.connect(Some(remote));
        primary.observation = crate::primary_mirror::encode_control_observation(&source, 96);
        let query = recovery.query(&r, remote).unwrap();
        let Received::Reply(capability) = primary
            .receive(&p, view, crate::station_mode::local_mode(), &query)
            .unwrap()
        else {
            panic!("actual signed capability")
        };
        let mut altered = capability.clone();
        altered[80] ^= 1;
        assert!(
            recovery
                .receive(&r, remote, Mode::Normal, &altered)
                .is_err(),
            "altered snapshot must fail signature before projection"
        );
        let Received::Capability { observation, .. } = recovery
            .receive(&r, remote, Mode::Normal, &capability)
            .unwrap()
        else {
            panic!("verified capability")
        };
        assert!(crate::primary_mirror::accept_control_observation(
            &receiver,
            &observation,
            60
        ));
        observation
    };
    let close = |name: &str| {
        crate::primary_mirror::action_policy(&receiver)
            .unwrap()
            .controls
            .into_iter()
            .find(|c| c.cmd == name)
            .unwrap()
    };
    for on in [true, false] {
        for key in [9, 10] {
            report(key, on);
        }
        receive_snapshot();
        for name in ["NitrogenClose", "NitrousClose"] {
            assert_eq!(
                close(name).actuated,
                Some(!on),
                "authenticated {name} follows fresh actual source"
            );
        }
    }
    for key in [9, 10] {
        source.set_pending_umbilical_valve_state(key, false);
    }
    source.set_action_policy(crate::sequences::default_action_policy());
    receive_snapshot();
    for name in ["NitrogenClose", "NitrousClose"] {
        assert_eq!(
            close(name).actuated,
            None,
            "pending desired close is not physical confirmation"
        );
    }
    for key in [9, 10] {
        report(key, false);
    }
    let known = receive_snapshot();
    assert!(crate::primary_mirror::accept_control_observation(
        &receiver, &known, 1501
    ));
    for name in ["NitrogenClose", "NitrousClose"] {
        assert_eq!(
            close(name).actuated,
            None,
            "expired signed source/RTT remains unknown"
        );
    }
}

#[tokio::test]
async fn recovery_revokes_actual_handler_paused_after_auth_before_queue_admission() {
    if !child(
        "command_proxy::handler_tests::recovery_revokes_actual_handler_paused_after_auth_before_queue_admission",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.action_policy.lock().unwrap().software_buttons_enabled = true;
    user(&state.auth, true, false, false, &["ToggleAvBayUnderglow"]);
    let work = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        83,
        Operation::Command("ToggleAvBayUnderglow".into()),
    );
    let pause = Arc::new(AdmissionPause::default());
    *ADMISSION_PAUSE
        .get_or_init(Default::default)
        .lock()
        .unwrap() = Some(pause.clone());
    let copy = state.clone();
    let task = tokio::spawn(async move { execute_primary(copy, &work).await });
    pause.reached.notified().await;
    recovery::register(&primary.admission).unwrap();
    assert!(
        recovery::register(&recovery::Admission::new()).is_err(),
        "a second runtime cannot hide the original in-flight owner"
    );
    let barrier = begin_primary_recovery().unwrap().unwrap();
    assert!(barrier.is_quiescent());
    pause.resume.notify_one();
    assert_eq!(task.await.unwrap(), Outcome::Stale);
    assert!(rx.try_recv().is_err());
    *ADMISSION_PAUSE.get().unwrap().lock().unwrap() = None;
    barrier.reopen_after_verified_recovery().unwrap();
}

#[tokio::test]
async fn authorized_rrls_stop_retains_without_primary_capability_or_clock_but_rechecks_auth() {
    if !child(
        "command_proxy::handler_tests::authorized_rrls_stop_retains_without_primary_capability_or_clock_but_rechecks_auth",
        "rrls",
    ) {
        return;
    }
    let (root, _, _) = super::tests::fixtures();
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    user(&state.auth, true, false, false, &["Abort"]);
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token")).execute(&state.auth_db).await.unwrap();
    let principal = state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap();
    let admission = recovery::Admission::new();
    let oldboot = admission.boot();
    let barrier = admission.begin().unwrap();
    assert!(admission.admit(oldboot, false).is_err());
    assert!(!status().available);
    assert!(crate::rrls::settings_transport().is_none());
    let op = || Operation::Command("Abort".into());
    assert_eq!(
        submit(&state, &principal, Some("wrong-token"), op())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    user(&state.auth, false, false, false, &["Abort"]);
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), op())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    user(&state.auth, true, false, false, &["Nitrogen"]);
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), op())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    user(&state.auth, true, false, false, &["Abort"]);
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), op())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let first = state.manual_abort_intent.pending_epoch().unwrap();
    assert_eq!(
        submit(&state, &principal, Some("fixture-token"), op())
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    assert!(state.manual_abort_intent.pending_epoch().unwrap() > first);
    drop(barrier);
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    let last = status().last.unwrap();
    assert_eq!(last.phase, "local_stop_retained");
    assert!(!last.primary_accepted && !last.device_confirmed);
    assert!(
        broker().lock().unwrap().pending.is_none(),
        "Stop does not depend on the ordinary proxy queue"
    );
}

#[tokio::test]
async fn signed_plumbing_origin_preserves_actor_policy_and_rejects_old_peer_or_mode_cutoff() {
    crate::mode_suite!(Normal, TestFire, Testing);
    const NAME: &str = "command_proxy::handler_tests::signed_plumbing_origin_preserves_actor_policy_and_rejects_old_peer_or_mode_cutoff";
    if !child(NAME, "primary") {
        return;
    }
    let (_root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
    fixture.prime().await;
    assert_eq!(
        fixture
            .http(
                "POST",
                "/api/actuator/plumbing/settings",
                Some("operator"),
                fixture.body("auxiliary", true)
            )
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    fixture.pump();
    let state = fixture.state.clone();
    let path = crate::gse::armed_fixture_for_test(&state, &fixture.host);
    crate::gse::reset_plumbing_qd_for_test(&state);
    user(&state.auth, true, false, false, &["RetractPlumbing"]);
    let stale = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        171,
        Operation::Command("RetractPlumbing".into()),
    );
    assert_eq!(execute_primary(state.clone(), &stale).await, Outcome::Stale);
    assert!(fixture.cmd_rx.as_mut().unwrap().try_recv().is_err());
    let mut make = |id, stamp| {
        let bytes = rr
            .request_with_plumbing_origin(
                &r,
                rv,
                crate::station_mode::local_mode(),
                [id; 16],
                "operator".into(),
                Operation::Command("RetractPlumbing".into()),
                Some(stamp),
            )
            .unwrap();
        let Received::Execute(work) = primary
            .receive(&p, pv, crate::station_mode::local_mode(), &bytes)
            .unwrap()
        else {
            panic!("signed execution")
        };
        work
    };
    let stale = make(172, 1);
    assert_eq!(execute_primary(state.clone(), &stale).await, Outcome::Stale);
    assert!(fixture.cmd_rx.as_mut().unwrap().try_recv().is_err());
    let stamp = fixture.host.network_time_ms().unwrap();
    user(&state.auth, true, false, false, &["Abort"]);
    let denied = make(173, stamp);
    assert_eq!(
        execute_primary(state.clone(), &denied).await,
        Outcome::Denied
    );
    assert!(fixture.cmd_rx.as_mut().unwrap().try_recv().is_err());
    user(&state.auth, true, false, false, &["RetractPlumbing"]);
    let fresh = make(174, stamp);
    assert_eq!(
        execute_primary(state.clone(), &fresh).await,
        Outcome::Queued
    );
    let TelemetryCommand::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        launch_revision: None,
        plumbing_origin: Some(origin),
        generation,
        command,
    } = fixture.cmd_rx.as_mut().unwrap().try_recv().unwrap()
    else {
        panic!("original plumbing context")
    };
    assert!(matches!(*command, TelemetryCommand::RetractPlumbing));
    assert_eq!(origin.source_ms, Some(stamp));
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_some());
    crate::actuator_plumbing::validate_motion_origin(&state, Some(origin)).unwrap();
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn signed_plumbing_paused_handler_cannot_rebind_local_mode_revision() {
    crate::mode_suite!(Normal, TestFire, Testing);
    const NAME: &str = "command_proxy::handler_tests::signed_plumbing_paused_handler_cannot_rebind_local_mode_revision";
    if !child(NAME, "primary") {
        return;
    }
    let (_root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let mut fixture = crate::actuator_plumbing::http_tests::Fixture::new().await;
    fixture.prime().await;
    let state = fixture.state.clone();
    user(&state.auth, true, false, false, &["RetractPlumbing"]);
    // Within permitted clock skew, yet later than the ensuing SET cutoff. A
    // primary-side origin resample would incorrectly admit this old revision.
    let source = fixture.host.network_time_ms().unwrap() + 800;
    let bytes = rr
        .request_with_plumbing_origin(
            &r,
            rv,
            crate::station_mode::local_mode(),
            [181; 16],
            "operator".into(),
            Operation::Command("RetractPlumbing".into()),
            Some(source),
        )
        .unwrap();
    let Received::Execute(work) = primary
        .receive(&p, pv, crate::station_mode::local_mode(), &bytes)
        .unwrap()
    else {
        panic!("signed request")
    };
    struct Release(Arc<AdmissionPause>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.resume.notify_one();
            *ADMISSION_PAUSE.get().unwrap().lock().unwrap() = None;
        }
    }
    let pause = Arc::new(AdmissionPause::default());
    *ADMISSION_PAUSE
        .get_or_init(Default::default)
        .lock()
        .unwrap() = Some(pause.clone());
    let _release = Release(pause.clone());
    let copy = state.clone();
    let task = tokio::spawn(async move { execute_primary(copy, &work).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), pause.reached.notified())
        .await
        .unwrap();
    assert_eq!(
        fixture
            .http(
                "POST",
                "/api/actuator/plumbing/settings",
                Some("operator"),
                fixture.body("auxiliary", true)
            )
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    fixture.pump();
    let path = crate::gse::armed_fixture_for_test(&state, &fixture.host);
    crate::gse::reset_plumbing_qd_for_test(&state);
    pause.resume.notify_one();
    assert_eq!(task.await.unwrap(), Outcome::Stale);
    assert!(fixture.cmd_rx.as_mut().unwrap().try_recv().is_err());
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn accepted_fill_zero_keeps_claimed_proxy_lineage_after_envelope_age_expires() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "accepted_fill_zero_keeps_claimed_proxy_lineage_after_envelope_age_expires",
    ) {
        return;
    }
    use crate::fill_recording::tests::{Fixture, enable_owned_zero, feed_zero, settle_zero};
    let (_pairing_root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let mesh = mesh.lock().unwrap();
        mesh.command_proxy_transport(mesh.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let f = Fixture::new_phase(false, gse_sequence::Phase::Passed).await;
    user(&f.state.auth, true, false, false, &["StartFill"]);
    enable_owned_zero(&f);
    let work = request(
        &p,
        &r,
        &mut primary,
        &rr,
        pv,
        rv,
        41,
        Operation::Command("StartFill".into()),
    );
    let original_wire = wire::seal(&r, &p.public.station_id, &work.envelope).unwrap();
    assert_eq!(wire::contract_digest(&original_wire), work.digest);
    assert_eq!(
        execute_primary(f.state.clone(), &work).await,
        Outcome::Queued
    );
    primary.finish(&p, work.clone(), Outcome::Queued).unwrap();
    assert!(f.state.auto_zero.lock().unwrap().pending());
    f.pump();
    assert!(f.sent.lock().unwrap().is_empty());
    let elapsed = feed_zero(&f, std::time::Duration::from_millis(25), |_| {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.tick(now);
    })
    .await;
    assert!(
        elapsed >= std::time::Duration::from_secs(5) && elapsed < std::time::Duration::from_secs(7),
        "{elapsed:?}"
    );
    settle_zero(&f, true).await;
    let aged = {
        let mesh = mesh.lock().unwrap();
        mesh.command_proxy_transport(mesh.now()).unwrap()
    };
    assert!(
        !aged.accepts(&work.envelope, true),
        "the original admission envelope must actually have expired"
    );
    assert!(!f.state.auto_zero.lock().unwrap().pending());
    assert!(!f.sent.lock().unwrap().is_empty());
    assert_eq!(f.files().len(), 1);
    let delivered = f.sent.lock().unwrap().len();
    assert!(
        primary
            .receive(&p, aged, crate::station_mode::local_mode(), &original_wire)
            .is_err()
    );
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), delivered);
    assert_eq!(f.files().len(), 1);
    // A separate valid-looking request held past its original envelope window
    // cannot create a new recording or claim a new owner at execution time.
    let (mut second_primary, second_rr, second_rv) = clients(&p, &r, aged);
    let second = Fixture::new_phase(false, gse_sequence::Phase::Passed).await;
    user(&second.state.auth, true, false, false, &["StartFill"]);
    let expired = request(
        &p,
        &r,
        &mut second_primary,
        &second_rr,
        aged,
        second_rv,
        42,
        Operation::Command("StartFill".into()),
    );
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        for step in 1..=6 {
            mesh.tick(now + step * 500);
        }
    }
    assert_eq!(
        execute_primary(second.state.clone(), &expired).await,
        Outcome::Stale
    );
    assert!(second.files().is_empty());
    second.pump();
    assert!(second.sent.lock().unwrap().is_empty());
}
#[tokio::test]
async fn proxied_clear_gse_abort_runs_the_local_endpoint_checks_at_the_primary() {
    if !child(
        "command_proxy::handler_tests::proxied_clear_gse_abort_runs_the_local_endpoint_checks_at_the_primary",
        "primary",
    ) {
        return;
    }
    assert_eq!(permission_name("ClearGseAbort"), "ValveSelfTest");
    assert!(
        supported_commands_mask()
            & (1 << command_catalog()
                .iter()
                .position(|n| *n == "ClearGseAbort")
                .unwrap())
            != 0
    );
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    let clear = Operation::Command("ClearGseAbort".into());
    // Without the command the local endpoint checks, the primary refuses.
    user(&state.auth, true, false, false, &["Pilot"]);
    let denied = request(&p, &r, &mut primary, &rr, pv, rv, 1, clear.clone());
    assert_eq!(
        execute_primary(state.clone(), &denied).await,
        Outcome::Denied
    );
    // With it, the same "not aborted" refusal as the local endpoint.
    user(&state.auth, true, false, false, &["ValveSelfTest"]);
    let idle = request(&p, &r, &mut primary, &rr, pv, rv, 2, clear.clone());
    assert_eq!(execute_primary(state.clone(), &idle).await, Outcome::Stale);
    assert_eq!(
        crate::gse::clear_abort_for_proxy(
            &state,
            &state
                .auth
                .paired_proxy_actor("operator", Permission::SendCommands)
                .unwrap(),
            crate::gse::capture_operator_origin(&state).unwrap_or(0),
        )
        .await,
        axum::http::StatusCode::CONFLICT
    );
    state.request_shutdown();
}
/// A Launch relayed from the RRLS meets the same primary admission as a local
/// Launch: a board reporting Abort refuses both, and nothing is queued.
#[tokio::test]
async fn proxied_launch_is_refused_like_local_launch_while_a_board_reports_abort() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    state.action_policy.lock().unwrap().software_buttons_enabled = true;
    user(&state.auth, true, false, false, &["Launch"]);
    let principal = state
        .auth
        .paired_proxy_actor("operator", Permission::SendCommands)
        .unwrap();
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    state.board_abort.observe_abort(
        crate::types::Board::ValveBoard,
        std::time::Instant::now(),
        100,
    );
    assert!(crate::board_abort::blocked_message(&state).is_some());
    let proxied = crate::web::dispatch_proxied_command(
        state.clone(),
        principal.clone(),
        TelemetryCommand::Launch,
        revision,
    )
    .await;
    let local = crate::web::dispatch_authorized_command(
        state.clone(),
        principal,
        TelemetryCommand::Launch,
        0,
        None,
        revision,
    )
    .await;
    assert_eq!(proxied.0, axum::http::StatusCode::CONFLICT, "{}", proxied.1);
    assert_eq!(proxied, local);
    assert!(
        rx.try_recv().is_err(),
        "no Launch reaches the command queue"
    );
    state.request_shutdown();
}

#[tokio::test]
async fn rrls_operator_abort_is_forwarded_to_the_primary_at_once_and_replaces_a_pending_request() {
    if !child(
        "command_proxy::handler_tests::rrls_operator_abort_is_forwarded_to_the_primary_at_once_and_replaces_a_pending_request",
        "rrls",
    ) {
        return;
    }
    let (root, _, _) = super::tests::fixtures();
    let mesh = configure();
    let mut health = 7u32.to_le_bytes().to_vec();
    health.extend(20u32.to_le_bytes());
    health.push(1);
    let health = crate::rrls::encode(0, &health);
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.incoming(true, &health, now);
    }
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    user(
        &state.auth,
        true,
        false,
        false,
        &["ToggleAvBayUnderglow", "Abort"],
    );
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES (?,'operator','password',1,1,'[]',0,9223372036854775807)").bind(crate::auth::session_row_key("fixture-token"))
        .execute(&state.auth_db).await.unwrap();
    let principal = state
        .auth
        .authorize_token(
            &state.auth_db,
            Some("fixture-token"),
            Permission::SendCommands,
        )
        .await
        .unwrap();
    {
        let mut broker = broker().lock().unwrap();
        broker.status.available = true;
        // An older primary build that did not list Abort is still sent it: its
        // manual-stop admission is the one path that is never refused.
        broker.status.supported_commands = vec!["ToggleAvBayUnderglow".into()];
    }
    // An ordinary command is already waiting for the primary.
    assert_eq!(
        submit(
            &state,
            &principal,
            Some("fixture-token"),
            Operation::Command("ToggleAvBayUnderglow".into())
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    let ordinary = status().pending.unwrap().request_id;
    // The RRLS operator presses Abort: the local stop is retained AND the Abort
    // goes to the primary right away, ahead of (replacing) the ordinary request.
    assert_eq!(
        submit(
            &state,
            &principal,
            Some("fixture-token"),
            Operation::Command("Abort".into())
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    let now = status();
    let pending = now.pending.expect("the Abort is queued for the primary");
    assert_eq!(pending.operation, "Abort");
    assert_eq!(pending.phase, "pending_primary");
    assert_ne!(pending.request_id, ordinary);
    let last = now.last.unwrap();
    assert_eq!(last.request_id, ordinary);
    assert_eq!(last.phase, "superseded_by_abort");
    {
        let broker = broker().lock().unwrap();
        let queued = broker.pending.as_ref().unwrap();
        assert_eq!(queued.operation, Operation::Command("Abort".into()));
        assert_eq!(queued.attempts, 0, "nothing delays the first copy");
    }
    // A second press while the Abort is still pending keeps that one request.
    assert_eq!(
        submit(
            &state,
            &principal,
            Some("fixture-token"),
            Operation::Command("Abort".into())
        )
        .await
        .status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(status().pending.unwrap().request_id, pending.request_id);
    state.request_shutdown();
}

/// fullnet B-fix: a listening RRLS's operator Abort reached the primary 1.6 s
/// after a Reset all had renewed the primary's control boot, and the primary
/// refused it ("Wrong primary boot or mode"). RF and PB, which take an Abort
/// only from the primary's Aborted FLIGHT_STATE, never aborted. A signed,
/// fresh Abort from the paired RRLS is now admitted across a boot or mode
/// change (re-applying a stop is always safe); every other request still
/// needs the current boot.
#[tokio::test]
async fn a_paired_abort_is_admitted_after_the_primary_renewed_its_boot() {
    if !child(
        "command_proxy::handler_tests::a_paired_abort_is_admitted_after_the_primary_renewed_its_boot",
        "primary",
    ) {
        return;
    }
    let (root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (_old_primary, rr, rv) = clients(&p, &r, pv);
    // A Reset all renews the primary's control boot; the RRLS still holds the old one.
    let mut primary = Runtime::new(Role::Primary);
    primary.connect(Some(pv));
    assert_ne!(
        primary.boot,
        rr.capability.as_ref().unwrap().0,
        "the RRLS's capability names the old boot"
    );
    let seal = |id: u8, name: &str| {
        rr.request(
            &r,
            rv,
            crate::station_mode::local_mode(),
            [id; 16],
            "operator".into(),
            Operation::Command(name.into()),
        )
        .unwrap()
    };
    let toggle = primary.receive(
        &p,
        pv,
        crate::station_mode::local_mode(),
        &seal(1, "ToggleAvBayUnderglow"),
    );
    assert!(
        toggle.is_err(),
        "an ordinary request still needs the current boot"
    );
    let Ok(Received::Execute(abort)) =
        primary.receive(&p, pv, crate::station_mode::local_mode(), &seal(2, "Abort"))
    else {
        panic!("a paired Abort is admitted across the boot change")
    };
    let mut state = crate::recording_export::tests::export_state(&root.0, false).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    user(&state.auth, true, false, false, &["Abort"]);
    let before = state.manual_abort_intent.epoch();
    assert_eq!(
        execute_primary(state.clone(), &abort).await,
        Outcome::Queued
    );
    assert!(
        state.manual_abort_intent.pending_epoch().is_some()
            || state.manual_abort_intent.epoch() > before,
        "the primary retained the manual stop"
    );
}

/// Each copy of an RRLS request is sealed afresh with its current HEALTH
/// sequence (request_copy_sequence). The primary runs the request once: a
/// fresher copy of the same request returns the cached result, and the same
/// request ID with different contents is still refused.
#[test]
fn a_resealed_copy_is_the_same_request_and_runs_once() {
    if !child(
        "command_proxy::handler_tests::a_resealed_copy_is_the_same_request_and_runs_once",
        "primary",
    ) {
        return;
    }
    let (_root, p, r) = super::tests::fixtures();
    let mesh = configure();
    let pv = {
        let m = mesh.lock().unwrap();
        m.command_proxy_transport(m.now()).unwrap()
    };
    let (mut primary, rr, rv) = clients(&p, &r, pv);
    let seal = |sequence_back: u32, name: &str| {
        let view = Transport {
            sequence: rv.sequence.wrapping_sub(sequence_back),
            ..rv
        };
        rr.request(
            &r,
            view,
            crate::station_mode::local_mode(),
            [9; 16],
            "operator".into(),
            Operation::Command(name.into()),
        )
        .unwrap()
    };
    let mode = crate::station_mode::local_mode();
    assert!(matches!(
        primary.receive(&p, pv, mode, &seal(2, "ToggleAvBayUnderglow")),
        Ok(Received::Execute(_))
    ));
    assert!(
        matches!(
            primary.receive(&p, pv, mode, &seal(0, "ToggleAvBayUnderglow")),
            Ok(Received::Pending | Received::Reply(_))
        ),
        "a fresher copy of the same request is not executed again"
    );
    assert!(
        primary
            .receive(&p, pv, mode, &seal(0, "ToggleFlightBuzzer"))
            .is_err(),
        "the same request ID with different contents is refused"
    );
}
