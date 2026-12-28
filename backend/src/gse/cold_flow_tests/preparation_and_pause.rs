// Preparation busy, manual handoff and pause/resume.

/// Same actual route, DB actor and public SDK. Only the three outside-owner
/// pauses are synthetic; no SDK admission/recording/physical result is faked.
#[tokio::test]
async fn actual_cold_flow_preparation_busy_retains_origin_and_all_revocations() {
    const NAME: &str = "gse::cold_flow::tests::actual_cold_flow_preparation_busy_retains_origin_and_all_revocations";
    const CHILD: &str = "GS_COLD_FLOW_PREPARATION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(45);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("bounded preparation fixture exceeded45s");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let result = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.status.success(), "{text}");
        assert!(text.contains("1 passed"));
        println!("{text}");
        return;
    }
    use crate::fill_recording::coldflow_test_hooks::{Guard, Stage};
    type Response = Option<(StatusCode, serde_json::Value)>;
    fn start_http(
        state: Arc<AppState>,
    ) -> (
        std::thread::JoinHandle<()>,
        tokio::task::AbortHandle,
        std::sync::mpsc::Receiver<Response>,
    ) {
        let (send, recv) = std::sync::mpsc::channel();
        let (abort_send, abort_recv) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let task = tokio::spawn(async move {
                        let request = HttpRequest::builder()
                            .method("POST")
                            .uri("/api/gse/cold-flow/start")
                            .header("content-type", "application/json")
                            .header("authorization", "Bearer cold-origin-token")
                            .body(Body::from("{}"))
                            .unwrap();
                        let response = crate::gse::routes()
                            .with_state(state)
                            .oneshot(request)
                            .await
                            .unwrap();
                        let status = response.status();
                        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                        (
                            status,
                            serde_json::from_slice(&bytes).unwrap_or_else(
                                |_| serde_json::json!({"text":String::from_utf8_lossy(&bytes)}),
                            ),
                        )
                    });
                    abort_send.send(task.abort_handle()).unwrap();
                    match task.await {
                        Ok(value) => Some(value),
                        Err(error) if error.is_cancelled() => None,
                        Err(error) => panic!("actual HTTP task failed: {error}"),
                    }
                });
            let _ = send.send(result);
        });
        (
            thread,
            abort_recv
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            recv,
        )
    }
    fn holder(state: &Arc<AppState>) -> std::thread::JoinHandle<sedsnet::TelemetryResult<()>> {
        let router = state.topology_router.get().unwrap().clone();
        let seed = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            100,
            Arc::from([0u8]),
        )
        .unwrap();
        std::thread::Builder::new()
            .name("production-sdk-core-holder".into())
            .spawn(move || router.seed_managed_variable(seed))
            .unwrap()
    }
    fn file_count(f: &Fixture) -> usize {
        std::fs::read_dir(f._root.0.join("recordings"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|p| {
                p.file_name()
                    .to_string_lossy()
                    .starts_with("groundstation_recording_")
                    && p.path().extension().is_some_and(|e| e == "db")
            })
            .count()
    }
    for stage in [Stage::Initial, Stage::OriginCurrent, Stage::Final] {
        let mut f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, stage);
        let (http, _abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let core = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
        let held = holder(&f.state);
        core.core_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        pause.release();
        let early = reply.recv_timeout(std::time::Duration::from_millis(200));
        assert!(
            f.state.gse.lock().unwrap().cold_flow.is_none(),
            "no controller/session mutation while CoreBusy"
        );
        assert!(f.packets.lock().unwrap().is_empty());
        core.release();
        assert!(held.join().unwrap().is_ok());
        drop(core);
        let early_response = early.is_ok();
        let response = early
            .unwrap_or_else(|_| {
                reply
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap()
            })
            .unwrap();
        http.join().unwrap();
        assert!(
            !early_response,
            "same original preparation must await transientCoreBusy {stage:?}: {response:?}"
        );
        assert_eq!(response.0, StatusCode::OK, "{response:?}");
        let key: RunKey = serde_json::from_value(response.1["key"].clone()).unwrap();
        let (count, keys) = pause.keys();
        assert_eq!(count, 1, "one original reporting identity");
        assert_eq!(keys, vec![key.clone()]);
        assert_eq!(
            f.state.gse.lock().unwrap().cold_flow.as_ref().unwrap().key,
            key
        );
        assert_eq!(file_count(&f), 1);
        f.pump();
        // Another SDK core owner (the route observer's snapshot) can hold the
        // core when the effects are applied: they are then retained, still
        // the originals, and the next tick applies them. Only a retained plan
        // may be waited for; nothing delivered and nothing retained fails.
        let until = Instant::now() + std::time::Duration::from_secs(5);
        while f.packets.lock().unwrap().is_empty() && Instant::now() < until {
            assert!(
                f.state
                    .gse
                    .lock()
                    .unwrap()
                    .cold_flow
                    .as_ref()
                    .is_some_and(|s| s.pending.is_some()),
                "initial close effects neither delivered nor retained"
            );
            tick(&f.state, true);
            f.pump();
        }
        let before: Vec<_> = f
            .packets
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.packet_id(),
                    p.nonce(),
                    p.timestamp(),
                    p.payload().to_vec(),
                )
            })
            .collect();
        assert!(!before.is_empty(), "actual initial close effects delivered");
        tick(&f.state, true);
        f.pump();
        let after: Vec<_> = f
            .packets
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.packet_id(),
                    p.nonce(),
                    p.timestamp(),
                    p.payload().to_vec(),
                )
            })
            .collect();
        assert_eq!(after, before, "original effects never replayed");
        println!(
            "COLD_FLOW_PREPARATION stage={stage:?} same_origin=true key_once=true file_once=true original_effects_once=true"
        );
    }
    for scenario in [
        "manual_stop",
        "permission",
        "session_revoke",
        "session_expired",
    ] {
        let f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, Stage::OriginCurrent);
        let (http, _abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        match scenario {
            "manual_stop" => {
                f.state.manual_abort_intent.request();
            }
            "permission" => write_users(&f.users, true),
            "session_revoke" => {
                sqlx::query("DELETE FROM auth_sessions WHERE token=?").bind(crate::auth::session_row_key("cold-origin-token"))
                    .execute(&f.state.auth_db)
                    .await
                    .unwrap();
            }
            "session_expired" => {
                sqlx::query(
                    "UPDATE auth_sessions SET expires_at_ms=1 WHERE token=?",
                ).bind(crate::auth::session_row_key("cold-origin-token"))
                .execute(&f.state.auth_db)
                .await
                .unwrap();
            }
            _ => unreachable!(),
        }
        pause.release();
        let response = reply
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        http.join().unwrap();
        assert!(
            matches!(
                response.0,
                StatusCode::CONFLICT | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "{scenario}: {response:?}"
        );
        assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
        assert!(f.packets.lock().unwrap().is_empty());
        assert_eq!(pause.keys().0, 0);
        println!("COLD_FLOW_PREPARATION revoked={scenario} refused=true no_outputs=true");
    }
    // A real Pause invalidates the already-ready receipt; no automatic reopen.
    {
        let f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, Stage::Final);
        let (http, _abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        // The existing actor deliberately deletes empty archives on Pause.
        // Commit an explicitly named fixture marker through its actual queue
        // before asserting preservation of a nonempty closed recording.
        f.state
            .db_queue_tx
            .send(crate::telemetry_db::DbQueueItem::Write(
                crate::telemetry_db::DbWrite::Telemetry {
                    timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
                    source_timestamp_ms: None,
                    data_type: "COLD_FLOW_FIXTURE_MARKER".into(),
                    sender_id: "fixture".into(),
                    values_json: Some("[1]".into()),
                    payload_json: "[]".into(),
                },
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let rows: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM telemetry WHERE data_type='COLD_FLOW_FIXTURE_MARKER'",
                )
                .fetch_one(&f.state.telemetry_db_pool())
                .await
                .unwrap();
                if rows == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        f.state
            .db_queue_tx
            .send(crate::telemetry_db::DbQueueItem::Control(
                crate::telemetry_db::RecordingCommand::Pause,
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !matches!(
                f.state.recording_status_snapshot().mode,
                crate::telemetry_db::RecordingModeWire::Paused
            ) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        pause.release();
        let response = reply
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        http.join().unwrap();
        assert_eq!(response.0, StatusCode::CONFLICT);
        assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
        assert!(f.packets.lock().unwrap().is_empty());
        assert_eq!(file_count(&f), 1);
        assert_eq!(pause.keys().0, 1);
        println!("COLD_FLOW_PREPARATION revoked=recording_pause refused=true no_reopen=true");
    }
    // A concurrent new start cannot replace the retained original run/key.
    {
        let f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, Stage::Final);
        let (http, _abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let second = f
            .call(
                "/api/gse/cold-flow/start",
                serde_json::json!({}),
                Some("cold-origin-token"),
            )
            .await;
        assert_eq!(second.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            second.1["reason"], "busy",
            "existing preparation Busy contract"
        );
        assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
        assert_eq!(pause.keys().0, 1);
        pause.release();
        let first = reply
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        http.join().unwrap();
        assert_eq!(first.0, StatusCode::OK);
        assert_eq!(pause.keys().0, 1);
        assert_eq!(file_count(&f), 1);
        println!("COLD_FLOW_PREPARATION concurrent_new_run=refused original_once=true");
    }
    // Genuine HTTP-task cancellation during a Busy wait retires its origin.
    {
        let mut f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, Stage::Final);
        let (http, abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let core = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
        let held = holder(&f.state);
        core.core_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        pause.release();
        assert!(
            reply
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err()
        );
        abort.abort();
        assert!(
            reply
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap()
                .is_none()
        );
        http.join().unwrap();
        core.release();
        assert!(held.join().unwrap().is_ok());
        drop(core);
        f.pump();
        assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
        assert!(f.packets.lock().unwrap().is_empty());
        println!("COLD_FLOW_PREPARATION disconnected=retired no_late_output=true");
    }
    // Use the REAL original five-second wall deadline. Consume500ms outside
    // owners first, so the existing5s SDK-holder fixture has margin to release.
    {
        let mut f = Fixture::configured(true).await;
        let pause = Guard::install(&f.state, Stage::Initial);
        let started = Instant::now();
        let (http, _abort, reply) = start_http(f.state.clone());
        pause
            .entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let core = super::super::nonwaiting_admission_tests::Pause::install(&f.state);
        let held = holder(&f.state);
        core.core_entered
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        pause.release();
        let response = reply
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        core.release();
        assert!(held.join().unwrap().is_ok());
        drop(core);
        http.join().unwrap();
        assert_eq!(response.0, StatusCode::CONFLICT, "{response:?}");
        assert_eq!(response.1["reason"], "stale");
        assert!(started.elapsed() >= std::time::Duration::from_secs(5));
        assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
        f.pump();
        assert!(f.packets.lock().unwrap().is_empty());
        assert_eq!(pause.keys().0, 0);
        println!("COLD_FLOW_PREPARATION original5s_timeout=refused no_renewal=true");
    }
}
#[tokio::test]
async fn manual_handoff_retires_cold_flow_without_emitting_automatic_outputs() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "manual_handoff_retires_cold_flow_without_emitting_automatic_outputs",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    f.start().await;
    f.hold();
    assert!(active(&f.state));
    // Unrelated operator controls must not be swallowed by valve automation.
    assert!(!handle_under_dispatch(
        &f.state,
        &TelemetryCommand::ToggleAvBayUnderglow
    ));
    assert!(active(&f.state));
    let before = f.sent.lock().unwrap().len();
    let actual = f.actual;
    assert_ne!(
        crate::gse::command_allowed(&f.state, &TelemetryCommand::Dump),
        Some(false)
    );
    assert!(!handle_under_dispatch(&f.state, &TelemetryCommand::Dump));
    assert!(!active(&f.state));
    assert_eq!(
        f.sent.lock().unwrap().len(),
        before,
        "manual handoff must not emit cancellation/vent/park effects"
    );
    assert_eq!(f.actual, actual);
    assert!(
        f.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .pending
            .is_none()
    );
    f.step(100.);
    assert_eq!(
        f.sent.lock().unwrap().len(),
        before,
        "retired scheduled effects must not overwrite manual control"
    );
}
#[tokio::test]
async fn actual_cold_flow_pause_resumes_only_after_command_retirement_and_cancel_relieves() {
    const NAME: &str = "gse::cold_flow::tests::actual_cold_flow_pause_resumes_only_after_command_retirement_and_cancel_relieves";
    const CHILD: &str = "GS_COLD_FLOW_PAUSE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"));
        return;
    }
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let body = serde_json::to_value(&key).unwrap();
    let controls = progress::controls(&f.state).unwrap();
    assert_eq!(controls.key, key);
    assert!(
        controls.pause.allowed && controls.cancel.allowed,
        "{controls:?}"
    );
    assert!(!controls.resume.allowed);
    assert!(matches!(
        f.call("/api/gse/sequences/pause", body.clone(), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    let (code, value) = f
        .call(
            "/api/gse/sequences/pause",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    assert_eq!(f.phase(), ColdPhase::PauseClosing);
    let pause_start = f.sent.lock().unwrap().len();
    f.until(ColdPhase::ParkedUnverified, 100.);
    assert_eq!(f.actual, CLOSED);
    let (code, _) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(
        code,
        StatusCode::CONFLICT,
        "no resume before the quiet window"
    );
    for _ in 0..300 {
        if f.phase() == ColdPhase::Paused {
            break;
        }
        f.step(100.);
    }
    assert_eq!(f.phase(), ColdPhase::Paused);
    progress::flush(&f.state);
    let envelope = progress::envelope(&f.state);
    assert_eq!(envelope["active"][0]["outcome"], "paused", "{envelope}");
    assert_eq!(
        envelope["controls"][0]["resume"]["allowed"], true,
        "{envelope}"
    );
    // Any valve command still owned by the SDK voids the barrier.
    crate::telemetry_task::queue_automatic_controller_command(
        f.state.topology_router.get().unwrap(),
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        CLOSE[3],
    )
    .unwrap();
    assert!(!super::commands_retired(&f.state));
    let (code, _) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(
        code,
        StatusCode::CONFLICT,
        "pending SDK command blocks resume"
    );
    crate::gse::tick(&f.state, true);
    assert_eq!(f.phase(), ColdPhase::ParkedUnverified);
    for _ in 0..300 {
        if f.phase() == ColdPhase::Paused {
            break;
        }
        f.step(100.);
    }
    assert_eq!(f.phase(), ColdPhase::Paused);
    let (code, value) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    assert_eq!(f.phase(), ColdPhase::ConfirmingHold);
    f.until(ColdPhase::AwaitingRelease, 100.);
    f.pump();
    assert!(
        !f.sent.lock().unwrap()[pause_start..].contains(&("VALVE_COMMAND".into(), vec![0x80])),
        "pause and resume never open PILOT/main"
    );
    // Cancel from a fresh pause relieves through dump and vent, never PILOT.
    let (code, _) = f
        .call(
            "/api/gse/sequences/pause",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK);
    f.until(ColdPhase::ParkedUnverified, 100.);
    let (code, value) = f
        .call(
            "/api/gse/sequences/cancel",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    for _ in 0..200 {
        if f.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .controller
            .observation()
            .phase
            == ColdPhase::Cancelled
        {
            break;
        }
        f.step(100.);
    }
    f.pump();
    assert_eq!(f.actual, RELIEVED);
    assert!(!f.sent.lock().unwrap()[pause_start..].contains(&("VALVE_COMMAND".into(), vec![0x80])));
    progress::flush(&f.state);
    assert!(progress::controls(&f.state).is_none());
}
