use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};

#[test]
fn every_advertised_button_command_has_a_matching_request_variant() {
    for name in crate::sequences::all_command_names() {
        let cmd: TelemetryCommand =
            serde_json::from_value(serde_json::json!(name)).unwrap_or_else(|error| {
                panic!("advertised command {name} has no request variant: {error}")
            });
        assert_eq!(command_name(&cmd), name);
    }
    let layout = if crate::runtime_mode::is_hitl() {
        include_str!("../../layout/layout_hitl.json")
    } else if crate::runtime_mode::is_test_fire() {
        include_str!("../../layout/layout_test_fire.json")
    } else {
        include_str!("../../layout/layout.json")
    };
    fn check(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(fields) => {
                let mut count = 0;
                if let Some(serde_json::Value::String(name)) = fields.get("cmd") {
                    let cmd: TelemetryCommand = serde_json::from_value(serde_json::json!(name))
                        .unwrap_or_else(|error| {
                            panic!("configured UI command {name} is invalid: {error}")
                        });
                    assert_eq!(command_name(&cmd), name);
                    count += 1;
                }
                count + fields.values().map(check).sum::<usize>()
            }
            serde_json::Value::Array(values) => values.iter().map(check).sum(),
            _ => 0,
        }
    }
    assert!(
        check(&serde_json::from_str(layout).unwrap()) > 0,
        "the shipped layout must advertise controls"
    );
}

/// A Launch press that the launch journal blocks (a real earlier attempt
/// or an unfinished board recovery) is refused with the action policy's
/// reason, never answered "ok" and dropped at send time.
#[tokio::test]
async fn launch_press_is_refused_with_the_launch_journal_reason() {
    let state = crate::state::tests::test_app_state().await;
    assert_eq!(launch_press_block(&state, &TelemetryCommand::Launch), None);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    assert_eq!(
        launch_press_block(&state, &TelemetryCommand::Launch),
        Some(crate::gse::LAUNCH_LOCKED_MESSAGE)
    );
    assert_eq!(
        launch_press_block(&state, &TelemetryCommand::Abort),
        None,
        "Abort is never refused by it"
    );
}

#[tokio::test]
async fn http_command_reports_closed_worker_instead_of_acknowledging_a_lost_request() {
    let root = TestDirectory::new();
    let mut state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[{
            "username":"operator", "roles":[], "password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"send_commands":true}
        }]})
        .to_string(),
    )
    .unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("command-test"))
        .execute(&state.auth_db).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        "Bearer command-test".parse().unwrap(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    let result = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Postinit),
    )
    .await;
    assert_eq!(result.0, StatusCode::OK);
    let queued = rx.try_recv().unwrap();
    assert!(
        matches!(queued, TelemetryCommand::QueuedOperator { generation, command , .. }
        if generation == crate::gse::automatic_generation(&state)
            && matches!(*command, TelemetryCommand::Postinit))
    );
    // Full ordinary capacity cannot delay authenticated emergency retention.
    for _ in 0..4 {
        state.cmd_tx.try_send(TelemetryCommand::Postinit).unwrap();
    }
    let principal = authorize_headers(&state, &headers, Permission::SendCommands)
        .await
        .unwrap();
    use futures::FutureExt;
    let retained = dispatch_authorized_command(
        state.clone(),
        principal,
        TelemetryCommand::Abort,
        crate::gse::automatic_generation(&state),
        None,
        None,
    )
    .now_or_never()
    .expect("manual intent retention must not await ordinary capacity");
    assert_eq!(retained.0, StatusCode::ACCEPTED);
    let epoch = state.manual_abort_intent.epoch();
    assert!(epoch > 0);
    drop(rx);
    state.last_command_ms.lock().unwrap().clear();
    let lost = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Postinit),
    )
    .await;
    assert_eq!(lost.0, StatusCode::SERVICE_UNAVAILABLE);
    // Abort owns an independent retained lane even when the ordinary worker
    // has closed. Acceptance means retained intent, not board confirmation.
    let result = send_command(State(state.clone()), headers, Json(TelemetryCommand::Abort)).await;
    assert_eq!(result.0, StatusCode::ACCEPTED);
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
// Receipt notification is test-only and scoped to one real socket state.
type ScopedCommandReceipt = std::sync::Mutex<Option<(usize, Arc<tokio::sync::Notify>)>>;
static WS_COMMAND_RECEIVED: std::sync::OnceLock<ScopedCommandReceipt> = std::sync::OnceLock::new();
/// The receipt slot holds one test's socket state: tests that use it run
/// one at a time, or a concurrent one replaces the other's slot and its
/// receipt wait times out.
static WS_COMMAND_RECEIPT_USER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn notify_ws_command_received(state: &Arc<AppState>) {
    let guard = WS_COMMAND_RECEIVED
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    if let Some((owner, notify)) = guard.as_ref()
        && *owner == Arc::as_ptr(state) as usize
    {
        notify.notify_one();
    }
}

#[tokio::test]
async fn shutdown_late_firmware_body_cannot_start_background_transfer() {
    use futures::FutureExt;
    let (_directory, state, _commands, mut headers) = preauth_fixture().await;
    headers.insert("x-firmware-filename", "mock.seds".parse().unwrap());
    let (sender, mut receiver) =
        tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(1);
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = entered.clone();
    let body = Body::from_stream(futures::stream::poll_fn(move |context| {
        observed.store(true, std::sync::atomic::Ordering::Release);
        receiver.poll_recv(context)
    }));
    let request = start_firmware_update(
        State(state.clone()),
        headers,
        Path(crate::types::Board::DaqBoard.sender_id().into()),
        body,
    );
    tokio::pin!(request);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !entered.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                request.as_mut().now_or_never().is_none(),
                "upload returned before held body was polled"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    state.request_shutdown();
    sender
        .send(Ok(axum::body::Bytes::from_static(
            b"mock-not-a-firmware-image",
        )))
        .await
        .unwrap();
    drop(sender);
    let response = request.await.into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let reason = to_bytes(response.into_body(), 512).await.unwrap();
    assert_eq!(
        &reason[..],
        b"ground station is shutting down",
        "router absence must not hide a missing post-body shutdown guard"
    );
    // Rejection precedes artifact decoding/router access; no board command
    // or real firmware transfer is used by this regression.
}

pub(crate) async fn preauth_fixture() -> (
    TestDirectory,
    Arc<AppState>,
    tokio::sync::mpsc::Receiver<TelemetryCommand>,
    HeaderMap,
) {
    let root = TestDirectory::new();
    let mut state = export_state(&root.0, false).await;
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::ensure_auth_sessions_table(&db).await.unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("preauth-test"))
        .execute(&db).await.unwrap();
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[{
            "username":"operator", "roles":[], "password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"send_commands":true}
        }]})
        .to_string(),
    )
    .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let inner = Arc::get_mut(&mut state).unwrap();
    inner.auth_db = db;
    inner.cmd_tx = tx;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        "Bearer preauth-test".parse().unwrap(),
    );
    (root, state, rx, headers)
}

#[tokio::test]
async fn actual_http_blocked_sender_retains_old_origin_after_receiver_drain_and_reopen() {
    let (_directory, state, mut commands, headers) = preauth_fixture().await;
    for _ in 0..4 {
        state.cmd_tx.try_send(TelemetryCommand::Postinit).unwrap();
    }
    let generation = crate::gse::automatic_generation(&state);
    let request = send_command(
        State(state.clone()),
        headers,
        Json(TelemetryCommand::Postinit),
    );
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), request.as_mut())
            .await
            .is_err()
    );
    assert!(
        state
            .last_command_ms
            .lock()
            .unwrap()
            .contains_key("dedup:Postinit"),
        "actual auth/policy/dedup reached before full-channel await"
    );
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    let token = crate::operator_queue::Token::capture(&state, 77);
    let mut admin = state.operator_queue.take_receiver().unwrap();
    let receipt = state.operator_queue.request(token).unwrap();
    crate::operator_queue::serve(&state, &mut commands, admin.recv().await.unwrap());
    assert_eq!(receipt.await.unwrap(), Ok(4));
    // Model only the verified epoch/reopen boundary, never a reset API.
    state
        .automatic_generation
        .store(generation + 1, std::sync::atomic::Ordering::Release);
    state
        .operator_admission_barrier
        .store(0, std::sync::atomic::Ordering::Release);
    assert_eq!(request.await.0, StatusCode::OK);
    let late = commands.recv().await.unwrap();
    assert_origin_rejected(&state, late, generation);
    assert!(commands.try_recv().is_err());
}

fn assert_origin_rejected(state: &AppState, queued: TelemetryCommand, origin: u64) {
    let TelemetryCommand::QueuedOperator {
        generation,
        command,
        ..
    } = queued
    else {
        panic!("expected existing operator envelope");
    };
    assert!(matches!(*command, TelemetryCommand::Postinit));
    assert!(
        crate::gse::claim_operator_dispatch(state, generation).is_none(),
        "pre-reset origin must never acquire dispatch after recovery"
    );
    assert_eq!(
        generation, origin,
        "authentication must not refresh a request's generation"
    );
}

#[tokio::test]
async fn preauth_http_request_retains_origin_across_sqlite_wait() {
    use futures::FutureExt;
    let (_root, state, mut rx, headers) = preauth_fixture().await;
    let held = state.auth_db.acquire().await.unwrap();
    assert_eq!(state.auth_db.size(), 1);
    assert_eq!(state.auth_db.num_idle(), 0);
    let origin = crate::gse::automatic_generation(&state);
    let request = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Postinit),
    );
    tokio::pin!(request);
    assert!(
        request.as_mut().now_or_never().is_none(),
        "actual SQLite authorization must block"
    );
    state
        .automatic_generation
        .store(origin + 1, std::sync::atomic::Ordering::Release);
    drop(held);
    let stale = request.await;
    if let Ok(queued) = rx.try_recv() {
        // Predecessor runtime preserves the old envelope but still records
        // dedup: exercise its actual owner rejection before the next check.
        assert_origin_rejected(&state, queued, origin);
    }
    let fresh = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Postinit),
    )
    .await;
    let queued = rx
        .try_recv()
        .expect("stale authorization must not suppress the identical fresh command");
    let TelemetryCommand::QueuedOperator { generation, .. } = queued else {
        panic!("missing positive envelope");
    };
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_some());
    // Check stale response only after the causal owner/dedup controls.
    assert_eq!(stale.0, StatusCode::CONFLICT);
    assert_eq!(fresh.0, StatusCode::OK);
    assert!(rx.try_recv().is_err());
    assert_eq!(
        send_command(
            State(state.clone()),
            headers,
            Json(TelemetryCommand::Postinit)
        )
        .await
        .1,
        "duplicate ignored"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn preauth_http_revocation_and_manual_stop_keep_authentication() {
    use futures::FutureExt;
    let (_root, state, mut rx, headers) = preauth_fixture().await;
    let mut held = state.auth_db.acquire().await.unwrap();
    let origin = crate::gse::automatic_generation(&state);
    let request = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Abort),
    );
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    state
        .automatic_generation
        .store(origin + 1, std::sync::atomic::Ordering::Release);
    sqlx::query("DELETE FROM auth_sessions")
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held);
    assert_eq!(request.await.0, StatusCode::UNAUTHORIZED);
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert!(rx.try_recv().is_err());
    assert_eq!(
        send_command(
            State(state.clone()),
            HeaderMap::new(),
            Json(TelemetryCommand::Abort)
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("preauth-test"))
        .execute(&state.auth_db).await.unwrap();
    let held = state.auth_db.acquire().await.unwrap();
    let stop = send_command(State(state.clone()), headers, Json(TelemetryCommand::Abort));
    tokio::pin!(stop);
    assert!(stop.as_mut().now_or_never().is_none());
    state
        .automatic_generation
        .store(origin + 2, std::sync::atomic::Ordering::Release);
    drop(held);
    assert_eq!(stop.await.0, StatusCode::ACCEPTED);
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    assert!(rx.try_recv().is_err());
}

/// The socket's first frame is the pushed-resource snapshot (capability
/// and bodies), and a later change reaches the client by push alone.
#[tokio::test]
async fn ws_starts_with_resource_snapshot_and_pushes_changes() {
    use futures::StreamExt;
    use std::sync::atomic::Ordering;
    let (_root, mut state, _commands, _headers) = preauth_fixture().await;
    Arc::get_mut(&mut state).unwrap().resource_push = Arc::new(crate::resource_push::Hub::new(
        crate::resource_push::tests::TEST_RESOURCES,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(ws_handler))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    let mut next = async || -> serde_json::Value {
        loop {
            let message = tokio::time::timeout(StdDuration::from_secs(5), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                return serde_json::from_str(&text).unwrap();
            }
        }
    };
    let first = next().await;
    assert_eq!(first["ty"], "ResourceSnapshot");
    // The operator may send commands, so every test path is listed.
    assert_eq!(
        first["data"]["paths"],
        serde_json::json!(["/test/counter", "/test/commands", "/test/whoami"])
    );
    assert_eq!(first["data"]["resources"][2]["body"]["user"], "operator");
    let changed = Instant::now();
    crate::resource_push::tests::VALUE.store(7_777, Ordering::Relaxed);
    loop {
        let frame = next().await;
        if frame["ty"] == "Resource" && frame["data"]["body"]["value"] == 7_777 {
            break;
        }
    }
    // Sampled every 50 ms: end-to-end well inside the UI's former poll.
    let latency = changed.elapsed();
    assert!(
        latency < StdDuration::from_millis(500),
        "push latency {latency:?}"
    );
    server.abort();
}

#[tokio::test]
async fn shutdown_ingress_idle_ws_closes_clean_and_late_frames_cannot_retain_stop() {
    let (_root, state, _commands, _headers) = preauth_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(ws_handler))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    state.request_shutdown();
    assert!(
        state
            .control_ingress
            .wait_terminal(StdDuration::from_secs(2))
            .await,
        "healthy idle UI connection prevented a proven terminal receipt"
    );
    let _ = socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Abort"}"#.into(),
        ))
        .await;
    tokio::task::yield_now().await;
    assert_eq!(state.manual_abort_intent.epoch(), 0);
    let response = send_command(
        State(state.clone()),
        HeaderMap::new(),
        Json(TelemetryCommand::Abort),
    )
    .await;
    assert_eq!(response.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(state.manual_abort_intent.epoch(), 0);
    server.abort();
}
#[tokio::test]
async fn shutdown_ingress_held_ws_auth_finishes_existing_manual_stop_but_drops_late_frame() {
    let _receipt_slot = WS_COMMAND_RECEIPT_USER.lock().await;
    let (_root, state, mut commands, _headers) = preauth_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(ws_handler))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    let received = Arc::new(tokio::sync::Notify::new());
    *WS_COMMAND_RECEIVED
        .get_or_init(Default::default)
        .lock()
        .unwrap() = Some((Arc::as_ptr(&state) as usize, received.clone()));
    let held = state.auth_db.acquire().await.unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Abort"}"#.into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(StdDuration::from_secs(2), received.notified())
        .await
        .unwrap();
    state.request_shutdown();
    assert!(
        !state
            .control_ingress
            .wait_terminal(StdDuration::from_millis(5))
            .await
    );
    assert_eq!(
        state.manual_abort_intent.epoch(),
        0,
        "authentication wait was bypassed"
    );
    let _ = socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Abort"}"#.into(),
        ))
        .await;
    drop(held);
    assert!(
        !state
            .control_ingress
            .wait_terminal(StdDuration::from_secs(2))
            .await,
        "in-flight-at-seal control was falsely labeled safe before SDK drain"
    );
    assert_eq!(
        state.manual_abort_intent.epoch(),
        1,
        "existing authorized Stop was cancelled or a post-seal frame was accepted"
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    assert!(
        commands.try_recv().is_err(),
        "manual Stop entered the ordinary queue"
    );
    server.abort();
}
#[tokio::test]
async fn shutdown_ingress_held_http_stop_finishes_without_reopening_new_requests() {
    use futures::FutureExt;
    let (_root, state, mut commands, headers) = preauth_fixture().await;
    let held = state.auth_db.acquire().await.unwrap();
    let request = send_command(
        State(state.clone()),
        headers.clone(),
        Json(TelemetryCommand::Abort),
    );
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    state.request_shutdown();
    drop(held);
    assert_eq!(request.await.0, StatusCode::ACCEPTED);
    assert_eq!(state.manual_abort_intent.epoch(), 1);
    assert!(
        !state
            .control_ingress
            .wait_terminal(StdDuration::from_millis(5))
            .await
    );
    assert_eq!(
        send_command(State(state.clone()), headers, Json(TelemetryCommand::Abort))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(state.manual_abort_intent.epoch(), 1);
    assert!(commands.try_recv().is_err());
}

#[tokio::test]
async fn preauth_websocket_frame_retains_origin_and_stop_is_independent() {
    let _receipt_slot = WS_COMMAND_RECEIPT_USER.lock().await;
    use futures::SinkExt;
    let (_root, state, mut rx, _headers) = preauth_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(ws_handler))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/ws?token=preauth-test"))
            .await
            .unwrap();
    let received = Arc::new(tokio::sync::Notify::new());
    *WS_COMMAND_RECEIVED
        .get_or_init(Default::default)
        .lock()
        .unwrap() = Some((Arc::as_ptr(&state) as usize, received.clone()));
    let origin = crate::gse::automatic_generation(&state);
    let mut stale_notifications = state.notifications_tx.subscribe();
    let held = state.auth_db.acquire().await.unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Postinit"}"#.into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(StdDuration::from_secs(3), received.notified())
        .await
        .unwrap();
    // Current-thread runtime: receiver runs through its notification into the
    // actual SQLite wait before this test can resume; the sole DB owner is held.
    state
        .automatic_generation
        .store(origin + 1, std::sync::atomic::Ordering::Release);
    drop(held);
    tokio::select! {
        queued = rx.recv() => {
            // Predecessor runtime still writes dedup despite this correct
            // old-envelope owner rejection. The identical fresh frame below
            // must be admitted without clearing that map in the test.
            assert_origin_rejected(&state, queued.unwrap(), origin);
        }
        notices = stale_notifications.recv() => {
            assert!(notices.unwrap().iter().any(|notice| notice.message == crate::operator_queue::manual_origin::Rejection::ResetChanged.message()));
        }
        _ = tokio::time::sleep(StdDuration::from_secs(3)) => panic!("stale frame did not reach ordinary admission"),
    }
    assert!(rx.try_recv().is_err());
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Postinit"}"#.into(),
        ))
        .await
        .unwrap();
    let TelemetryCommand::QueuedOperator { generation, .. } =
        tokio::time::timeout(StdDuration::from_secs(3), rx.recv())
            .await
            .expect("stale authorization must not suppress the identical fresh frame")
            .unwrap()
    else {
        panic!("missing positive envelope");
    };
    assert!(crate::gse::claim_operator_dispatch(&state, generation).is_some());
    received.notified().await;
    let held = state.auth_db.acquire().await.unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Abort"}"#.into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(StdDuration::from_secs(3), received.notified())
        .await
        .unwrap();
    state
        .automatic_generation
        .store(origin + 2, std::sync::atomic::Ordering::Release);
    let mut notifications = state.notifications_tx.subscribe();
    // Revoke while authentication is genuinely held: even emergency
    // retention requires a currently authorized session.
    let mut held = held;
    sqlx::query("DELETE FROM auth_sessions")
        .execute(&mut *held)
        .await
        .unwrap();
    drop(held);
    tokio::time::timeout(StdDuration::from_secs(3), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert!(rx.try_recv().is_err());
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("preauth-test"))
        .execute(&state.auth_db).await.unwrap();
    let held = state.auth_db.acquire().await.unwrap();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Abort"}"#.into(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(StdDuration::from_secs(3), received.notified())
        .await
        .unwrap();
    state
        .automatic_generation
        .store(origin + 3, std::sync::atomic::Ordering::Release);
    drop(held);
    // Sending a following ordinary command gives a receiver-order completion
    // barrier after Abort retention without timing sleeps.
    state.last_command_ms.lock().unwrap().clear();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"cmd":"Postinit"}"#.into(),
        ))
        .await
        .unwrap();
    let _ = tokio::time::timeout(StdDuration::from_secs(3), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    *WS_COMMAND_RECEIVED.get().unwrap().lock().unwrap() = None;
    socket.close(None).await.unwrap();
    server.abort();
}

/// A manual Nitrogen or Nitrous open during a seeded FC post-launch hold
/// needs the operator's confirmation: the plain press is refused with the
/// reason, the confirmed one passes that gate, a close is never gated, and
/// the action policy serves the dialog with the control.
#[tokio::test]
async fn a_supply_open_during_a_seeded_fc_hold_needs_the_confirmation() {
    // Test fire has no Flight Computer and no seeded hold.
    crate::mode_suite!(Normal, Testing, Hitl);
    let root = TestDirectory::new();
    let state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[{
            "username":"operator", "roles":[], "password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"send_commands":true}
        }]})
        .to_string(),
    )
    .unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("supply-test"))
        .execute(&state.auth_db).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer supply-test".parse().unwrap());
    let refusal = |cmd: &TelemetryCommand, confirmed: Option<&str>| {
        crate::gse::overpressure::supply_open_refusal(&state, cmd, confirmed)
    };
    assert_eq!(refusal(&TelemetryCommand::Nitrogen, None), None, "no hold");
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    for cmd in [TelemetryCommand::Nitrogen, TelemetryCommand::Nitrous] {
        assert!(refusal(&cmd, None).is_some(), "{cmd:?}");
        assert_eq!(
            refusal(&cmd, Some(crate::gse::overpressure::SUPPLY_OPEN_CONFIRM_ID)),
            None
        );
        assert!(refusal(&cmd, Some("another")).is_some());
    }
    for cmd in [
        TelemetryCommand::NitrogenClose,
        TelemetryCommand::NitrousClose,
    ] {
        assert_eq!(refusal(&cmd, None), None, "{cmd:?} is never gated");
    }
    let post = |value: serde_json::Value| {
        let state = state.clone();
        let headers = headers.clone();
        async move {
            let response = send_command_entry(State(state), headers, Json(value)).await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    let (status, body) = post(serde_json::json!("Nitrogen")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("confirmation required"), "{body}");
    let (status, body) = post(serde_json::json!({
        "command": "Nitrogen",
        "confirm": crate::gse::overpressure::SUPPLY_OPEN_CONFIRM_ID,
    }))
    .await;
    assert!(!body.contains("confirmation required"), "{status} {body}");
    // The WebSocket path: the plain open is refused with a warning, the
    // confirmed one passes that gate.
    let refused = |state: &Arc<AppState>| {
        state
            .notifications_snapshot()
            .iter()
            .filter(|n| {
                n.message
                    .contains("Nitrous not sent: confirmation required")
            })
            .count()
    };
    for (text, refusals) in [
        (r#"{"cmd":"Nitrous"}"#.to_string(), 1),
        (
            format!(
                r#"{{"cmd":"Nitrous","confirm":"{}"}}"#,
                crate::gse::overpressure::SUPPLY_OPEN_CONFIRM_ID
            ),
            1,
        ),
    ] {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        handle_ws_control_text_with_source(
            state.clone(),
            Some("supply-test".into()),
            tx,
            text,
            Arc::new(|| true),
        )
        .await;
        assert_eq!(refused(&state), refusals);
    }
    // The policy serves the dialog with the open controls only.
    let mut policy = state.action_policy_snapshot();
    for cmd in ["Nitrogen", "NitrogenClose"] {
        if !policy.controls.iter().any(|c| c.cmd == cmd) {
            policy.controls.push(crate::sequences::ActionControl {
                disabled_reason: None,
                attempt_message: None,
                confirm: None,
                cmd: cmd.into(),
                enabled: true,
                blink: crate::sequences::BlinkMode::None,
                actuated: None,
                requested: None,
                network_note: None,
                progress: None,
            });
        }
    }
    crate::gse::decorate_policy(&state, &mut policy);
    let confirm = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == cmd)
            .and_then(|c| c.confirm.clone())
    };
    assert_eq!(
        confirm("Nitrogen").map(|c| c.message),
        Some(crate::gse::overpressure::SUPPLY_OPEN_CONFIRM_MESSAGE.to_string())
    );
    assert_eq!(confirm("NitrogenClose"), None);
}

/// The supply-open gate decides open or close as dispatch does (a pending
/// target, else the confirmed state, else closed), never by the last valve
/// report the GSE runtime admitted; dispatch itself sends an open during a
/// seeded hold only with a confirmed open admitted for it.
#[tokio::test]
async fn the_supply_open_gate_follows_the_dispatch_direction() {
    crate::mode_suite!(Normal, Testing, Hitl);
    use crate::gse::overpressure::{SUPPLY_OPEN_CONFIRM_ID, supply_open_dispatch_refusal};
    let state = crate::state::tests::test_app_state().await;
    let gated = |state: &AppState, cmd: &TelemetryCommand| {
        crate::gse::overpressure::supply_open_refusal(state, cmd, None).is_some()
    };
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    // An open pending: the toggle closes it, never gated.
    state.set_pending_umbilical_valve_state(9, true);
    assert!(!gated(&state, &TelemetryCommand::Nitrogen));
    // Open confirmed: the toggle closes it.
    state.set_umbilical_valve_state(10, true);
    assert!(!gated(&state, &TelemetryCommand::Nitrous));
    // The GSE runtime's last report says open, dispatch would open: gated.
    let fresh = crate::state::tests::test_app_state().await;
    fresh
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&fresh));
    {
        let mut rt = fresh.gse.lock().unwrap();
        rt.observe_valve(9, true);
        rt.observe_valve(10, true);
    }
    assert!(gated(&fresh, &TelemetryCommand::Nitrogen));
    assert!(gated(&fresh, &TelemetryCommand::Nitrous));
    // Dispatch: no open without an admitted confirmation, one per confirmation,
    // taken as the press leaves the queue.
    let dequeued =
        |cmd: TelemetryCommand| crate::gse::overpressure::take_dequeued_supply_permit(&fresh, &cmd);
    assert!(supply_open_dispatch_refusal(&fresh, dequeued(TelemetryCommand::Nitrogen)).is_some());
    assert_eq!(
        crate::gse::overpressure::supply_open_refusal(
            &fresh,
            &TelemetryCommand::Nitrogen,
            Some(SUPPLY_OPEN_CONFIRM_ID)
        ),
        None
    );
    // Admission alone grants nothing: the permit comes after the last gate.
    assert!(!dequeued(TelemetryCommand::Nitrogen));
    crate::gse::overpressure::permit_confirmed_supply_open(
        &fresh,
        &TelemetryCommand::Nitrogen,
        Some(SUPPLY_OPEN_CONFIRM_ID),
    );
    assert!(
        !dequeued(TelemetryCommand::Nitrous),
        "Nitrous not confirmed"
    );
    assert_eq!(
        supply_open_dispatch_refusal(&fresh, dequeued(TelemetryCommand::Nitrogen)),
        None
    );
    assert!(!dequeued(TelemetryCommand::Nitrogen), "used once");
    // Without a seeded hold, dispatch never refuses.
    let free = crate::state::tests::test_app_state().await;
    assert_eq!(supply_open_dispatch_refusal(&free, false), None);
}

/// A supply open proxied from an RRLS carries no confirmation: the primary
/// refuses it with the reason during a seeded hold; a close goes through.
#[tokio::test]
async fn a_proxied_supply_open_during_a_seeded_fc_hold_is_refused() {
    crate::mode_suite!(Normal, Testing, Hitl);
    let root = TestDirectory::new();
    let state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"users":[{
            "username":"operator", "roles":[], "password":{"salt_b64":"","hash_b64":""},
            "permissions":{"view_data":true,"send_commands":true}
        }]})
        .to_string(),
    )
    .unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'operator','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("proxy-test"))
        .execute(&state.auth_db).await.unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, "Bearer proxy-test".parse().unwrap());
    let operator = authorize_headers(&state, &headers, crate::auth::Permission::SendCommands)
        .await
        .unwrap();
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&state));
    let (status, body) = dispatch_proxied_command(
        state.clone(),
        operator.clone(),
        TelemetryCommand::Nitrous,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("confirmation required"), "{body}");
    let (_, body) = dispatch_proxied_command(
        state.clone(),
        operator,
        TelemetryCommand::NitrousClose,
        None,
    )
    .await;
    assert!(!body.contains("confirmation required"), "{body}");
}
