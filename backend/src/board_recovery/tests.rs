use super::*;
pub(super) struct HttpFixture {
    pub(super) state: Arc<AppState>,
    pub(super) directory: std::path::PathBuf,
}
impl Drop for HttpFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
pub(super) async fn http_fixture() -> HttpFixture {
    // Random, not the clock: two fixtures made at the same instant on
    // parallel test threads got the same name and the second failed.
    let directory = std::env::temp_dir().join(format!(
        "board-query-http-{}-{:032x}",
        std::process::id(),
        rand::random::<u128>()
    ));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("auth.json");
    std::fs::write(&path, json!({"users":[
        {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":false}},
        {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}},
        {"username":"administrator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}}
    ]}).to_string()).unwrap();
    let mut state = crate::state::tests::test_app_state().await;
    Arc::get_mut(&mut state).unwrap().auth = Arc::new(crate::auth::AuthManager::new(path));
    Arc::get_mut(&mut state).unwrap().auth_db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    crate::ensure_auth_sessions_table(&state.auth_db)
        .await
        .unwrap();
    for (user, commands) in [("viewer", 0), ("operator", 1), ("administrator", 1)] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,?,0,9999999999999)")
            .bind(user).bind(user).bind(commands).execute(&state.auth_db).await.unwrap();
    }
    HttpFixture { state, directory }
}
pub(super) async fn http(
    state: Arc<AppState>,
    method: &str,
    path: &str,
    token: Option<&str>,
    value: Value,
) -> Response {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    routes()
        .route(
            "/api/board_abort",
            axum::routing::get(crate::board_abort::get_status),
        )
        .route(
            "/api/board_abort/refresh",
            axum::routing::post(crate::board_abort::refresh_status),
        )
        .with_state(state)
        .oneshot(
            request
                .body(axum::body::Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}
#[tokio::test]
async fn actual_http_routes_require_auth_and_healthy_durable_context() {
    let fixture = http_fixture().await;
    let state = fixture.state.clone();
    assert_eq!(
        http(
            state.clone(),
            "GET",
            "/api/board-recovery/status",
            None,
            Value::Null
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = http(
        state.clone(),
        "GET",
        "/api/board-recovery/status",
        Some("viewer"),
        Value::Null,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["permissions"]["reset_startup"], false);
    assert!(
        state
            .board_recovery
            .inner
            .lock()
            .unwrap()
            .queries
            .iter()
            .all(Option::is_none)
    );
    assert!(
        state.topology_router.get().is_none(),
        "GET is local cache only"
    );
    for path in ["/api/board-recovery/prepare", "/api/board-recovery/confirm"] {
        assert_eq!(
            http(state.clone(), "POST", path, Some("viewer"), json!({}))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            http(state.clone(), "POST", path, Some("operator"), json!({}))
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }
    assert!(
        state
            .board_recovery
            .inner
            .lock()
            .unwrap()
            .queries
            .iter()
            .all(Option::is_none)
    );
}
#[tokio::test]
async fn actual_http_query_never_probes_legacy_endpoints_or_rrls_authority() {
    let fixture = http_fixture().await;
    let state = fixture.state.clone();
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    router.set_sender("GS");
    assert!(state.topology_router.set(router.clone()).is_ok());
    assert_eq!(
        http(
            state.clone(),
            "POST",
            "/api/board-recovery/query",
            Some("viewer"),
            json!({"board":"AB"})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert!(
        state
            .board_recovery
            .inner
            .lock()
            .unwrap()
            .queries
            .iter()
            .all(Option::is_none)
    );
    assert!(!router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(QUERY_TYPE)));
    router.set_sender("RRLS");
    let response = http(
        state.clone(),
        "POST",
        "/api/board-recovery/query",
        Some("operator"),
        json!({"board":"AB"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "primary_required");
    assert!(!router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(QUERY_TYPE)));
}
#[tokio::test]
async fn actual_http_query_reaches_only_dedicated_sdk_owner_and_correlates_readback() {
    dedicated_sdk_query(false).await;
}
#[tokio::test]
async fn automatic_unknown_healthy_query_reaches_only_dedicated_owner_without_recover() {
    dedicated_sdk_query(true).await;
}
async fn dedicated_sdk_query(automatic: bool) {
    use sedsnet::router::{EndpointHandler, Router, RouterConfig, RouterSideOptions};
    use std::sync::atomic::{AtomicU64, Ordering};
    let fixture = http_fixture().await;
    let state = fixture.state.clone();
    let clock = Arc::new(AtomicU64::new(0));
    let weak = Arc::downgrade(&state);
    let tick = clock.clone();
    let host = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                receive_status(&weak.upgrade().unwrap(), packet);
                Ok(())
            },
        )])
        .with_sender("GS"),
        Box::new(move || tick.load(Ordering::Relaxed)),
    ));
    assert!(state.topology_router.set(host.clone()).is_ok());
    let requests = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let captured = requests.clone();
    let tick = clock.clone();
    let dedicated = crate::telemetry_schema::endpoint("BOARD_RECOVERY_AB");
    let board = Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            dedicated,
            move |packet| {
                captured.lock().unwrap().push(packet.clone());
                Ok(())
            },
        )])
        .with_sender("AB"),
        Box::new(move || tick.load(Ordering::Relaxed)),
    );
    let outgoing = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let output = outgoing.clone();
    let host_side = host.add_side_packed_with_options(
        "wire",
        move |wire| {
            output.lock().unwrap().push(wire.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    let incoming = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let output = incoming.clone();
    let board_side = board.add_side_packed_with_options(
        "wire",
        move |wire| {
            output.lock().unwrap().push(wire.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    host.rx_from_side(
        &sedsnet::discovery::build_discovery_announce("AB", 1, &[dedicated]).unwrap(),
        host_side,
    )
    .unwrap();
    board
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "GS",
                1,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            )
            .unwrap(),
            board_side,
        )
        .unwrap();
    assert!(endpoint_verified(
        &state,
        Board::ActuatorBoard,
        &host.export_topology()
    ));
    let mut refresh = ReadonlyQueryRefresh::default();
    if automatic {
        // A verified board that network health does not (yet) mark
        // healthy is still asked, at the slower cadence, instead of never;
        // unverified boards are not probed at all.
        assert_eq!(refresh.poll(&state), Some(Board::ActuatorBoard));
        assert_eq!(refresh.poll(&state), None); // Pending request / shared cooldown.
    } else {
        let response = http(
            state.clone(),
            "POST",
            "/api/board-recovery/query",
            Some("viewer"),
            json!({"board":"AB"}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    // This SDK-only receiver fixture checks application wire/correlation;
    // firmware output/NVM behavior is qualified separately in board C tests.
    let mut responded = false;
    for now in 0..100 {
        clock.store(now, Ordering::Relaxed);
        host.process_all_queues_with_timeout(0).unwrap();
        for packet in std::mem::take(&mut *outgoing.lock().unwrap()) {
            board.rx_packed_from_side(&packet, board_side).unwrap();
        }
        board.process_all_queues_with_timeout(0).unwrap();
        if !responded {
            let captured = requests.lock().unwrap();
            if let Some(packet) = captured.first() {
                assert_eq!(packet.sender(), "GS");
                assert_eq!(packet.endpoints(), [dedicated]);
                assert_eq!(
                    packet.data_type(),
                    crate::telemetry_schema::data_type(QUERY_TYPE)
                );
                let payload = packet.payload();
                assert_eq!(payload.len(), 32);
                assert_eq!(&payload[..4], &[1, 0, 0, 0]);
                assert!(payload[12..24].iter().all(|&byte| byte == 0));
                let nonce = u64::from_le_bytes(payload[4..12].try_into().unwrap());
                assert_ne!(nonce, 0);
                assert_eq!(
                    &payload[24..32],
                    &issuer(&state.board_recovery.identity.unwrap()).to_le_bytes()
                );
                board
                    .tx_queue(status_packet("AB", status_wire(&state, nonce)))
                    .unwrap();
                responded = true;
            }
        }
        for packet in std::mem::take(&mut *incoming.lock().unwrap()) {
            host.rx_packed_from_side(&packet, host_side).unwrap();
        }
    }
    assert!(responded);
    assert_eq!(requests.lock().unwrap().len(), 1);
    if automatic {
        assert_eq!(refresh.poll(&state), None);
        assert!(state.board_recovery.coordinator.operation().is_none());
        assert!(
            state
                .launch_history
                .lock()
                .unwrap()
                .recovery_pending()
                .is_none()
        );
        // Closed/pending operation owners exclude the same background poll.
        let _ = seal_shutdown_and_take_owner(&state);
        assert_eq!(refresh.poll(&state), None);
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
    assert!(!host.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(QUERY_TYPE)));
    let inner = state.board_recovery.inner.lock().unwrap();
    let at = index(Board::ActuatorBoard).unwrap();
    let readback = inner.values[at].as_ref().unwrap();
    assert_eq!(readback.value.boot, 2);
    assert_eq!(readback.value.epoch, 3);
    assert!(inner.queries[at].as_ref().unwrap().received);
}
fn status_wire(state: &AppState, nonce: u64) -> [u8; 40] {
    let mut wire = [0; 40];
    wire[0] = 1;
    wire[2] = 0;
    wire[3] = STATE_VALID | 4 | OUTPUTS_VALID | 2;
    wire[4..12].copy_from_slice(&nonce.to_le_bytes());
    wire[12..20].copy_from_slice(&2u64.to_le_bytes());
    wire[20..24].copy_from_slice(&3u32.to_le_bytes());
    wire[24..28].copy_from_slice(&99u32.to_le_bytes());
    wire[32..40].copy_from_slice(&issuer(&state.board_recovery.identity.unwrap()).to_le_bytes());
    wire
}
fn status_packet(sender: &str, wire: [u8; 40]) -> Packet {
    Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        sender,
        123,
        Arc::from(wire),
    )
    .unwrap()
}
#[tokio::test]
async fn hardened_transport_bit_is_readonly_and_resync_bit_is_ab_vb_only() {
    let fixture = http_fixture().await;
    let state = fixture.state.clone();
    let host = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let side = host.add_side_packed("wire", |_| Ok(()));
    let dedicated = crate::telemetry_schema::endpoint("BOARD_RECOVERY_AB");
    host.rx_from_side(
        &sedsnet::discovery::build_discovery_announce("AB", 1, &[dedicated]).unwrap(),
        side,
    )
    .unwrap();
    state.topology_router.set(host).unwrap();
    let at = index(Board::ActuatorBoard).unwrap();
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 7,
        sent: Stamp::now() - Duration::from_millis(100),
        received: false,
    });
    let mut wire = status_wire(&state, 7);
    wire[3] |= 0x20;
    assert!(Readback::decode(&wire).is_some());
    // Bit 7 advertises Resync. It decodes, but only an AB/VB may claim it.
    let mut resync = wire;
    resync[3] |= RESYNC_IMPLEMENTATION;
    assert!(Readback::decode(&resync).is_some());
    wire[3] |= 0x40;
    let mut metadata = wire;
    metadata[2] = 255;
    metadata[3] = 0x64;
    assert_eq!(
        observe(&state, &status_packet("DAQ", metadata)),
        Err("Metadata node advertised physical manual Stop capability")
    );
    metadata[3] = 0x24 | RESYNC_IMPLEMENTATION;
    assert_eq!(
        observe(&state, &status_packet("DAQ", metadata)),
        Err("Board advertised Resync without a resync owner")
    );
    observe(&state, &status_packet("AB", wire)).unwrap();
    let response = http(
        state.clone(),
        "GET",
        "/api/board-recovery/status",
        Some("viewer"),
        Value::Null,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let board = body["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    let remaining = board["readback_valid_for_ms"].as_u64().unwrap();
    assert!(
        remaining > 0 && remaining <= READBACK_TTL.as_millis() as u64 - 100,
        "query age, not fresh receipt, spends the server lease"
    );
    assert!(
        body["boards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "RF")
            .unwrap()["readback_valid_for_ms"]
            .is_null()
    );
    assert_eq!(board["capabilities"]["hardened_transport"], true);
    assert_eq!(board["capabilities"]["known_utc_manual_stop"], true);
    for capability in ["recover", "resync", "reset_startup"] {
        assert_eq!(board["capabilities"][capability], false);
    }
    state.board_recovery.inner.lock().unwrap().values[at]
        .as_mut()
        .unwrap()
        .observed_after = Stamp::now() - READBACK_TTL - Duration::from_secs(1);
    let response = http(
        state.clone(),
        "GET",
        "/api/board-recovery/status",
        Some("viewer"),
        Value::Null,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let stale: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let board = stale["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert_eq!(board["readback_valid_for_ms"], 0);
    assert_eq!(board["capabilities"]["hardened_transport"], false);
    // Old transports stay readable and never gain the new implementation
    // capability merely because a fresh dedicated endpoint exists.
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 8,
        sent: Stamp::now(),
        received: false,
    });
    observe(&state, &status_packet("AB", status_wire(&state, 8))).unwrap();
    let response = http(
        state.clone(),
        "GET",
        "/api/board-recovery/status",
        Some("viewer"),
        Value::Null,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let legacy: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let board = legacy["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "AB")
        .unwrap();
    assert!(board["age_ms"].as_u64().unwrap() <= 2000);
    assert_eq!(board["capabilities"]["hardened_transport"], false);
}
#[tokio::test]
async fn strict_status_shape_flags_and_identity_never_invent_zero_context() {
    let state = crate::state::tests::test_app_state().await;
    let wire = status_wire(&state, 1);
    let decoded = Readback::decode(&wire).unwrap();
    assert_eq!(
        (decoded.boot, decoded.epoch, decoded.uptime, decoded.state),
        (2, 3, 99, Some(0))
    );
    for length in 0..40 {
        assert!(Readback::decode(&wire[..length]).is_none());
    }
    for (at, bad) in [(0, 2), (1, 8), (2, 254), (3, 64), (3, 2)] {
        let mut badwire = wire;
        badwire[at] = bad;
        assert!(Readback::decode(&badwire).is_none());
    }
    for at in [4, 32] {
        let mut bad = wire;
        bad[at..at + 8].fill(0);
        assert!(Readback::decode(&bad).is_none());
    }
    let mut unknown = wire;
    unknown[12..24].fill(0);
    unknown[2] = 255;
    unknown[3] = 0;
    let decoded = Readback::decode(&unknown).unwrap();
    assert_eq!((decoded.boot, decoded.epoch, decoded.state), (0, 0, None));
}
#[tokio::test]
async fn readback_requires_actual_sender_pending_nonce_issuer_and_fixed_age() {
    let state = crate::state::tests::test_app_state().await;
    let at = index(Board::ActuatorBoard).unwrap();
    let packet = status_packet("AB", status_wire(&state, 7));
    assert!(observe(&state, &packet).is_err());
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 7,
        sent: Stamp::now(),
        received: false,
    });
    assert!(observe(&state, &status_packet("VB", status_wire(&state, 7))).is_err());
    assert!(observe(&state, &status_packet("AB", status_wire(&state, 8))).is_err());
    let mut wrong = status_wire(&state, 7);
    wrong[32] ^= 1;
    assert!(observe(&state, &status_packet("AB", wrong)).is_err());
    assert!(state.board_recovery.inner.lock().unwrap().values[at].is_none());
    let mut pending = status_wire(&state, 7);
    pending[1] = 1;
    observe(&state, &status_packet("AB", pending)).unwrap();
    {
        let inner = state.board_recovery.inner.lock().unwrap();
        assert!(
            !inner.queries[at].as_ref().unwrap().received,
            "Interim PENDING cannot finish QUERY"
        );
        assert!(
            inner.values[at].is_none(),
            "PENDING is not a confirmed state"
        );
    }
    observe(&state, &packet).unwrap();
    let first = state.board_recovery.inner.lock().unwrap().values[at]
        .as_ref()
        .unwrap()
        .received;
    observe(&state, &status_packet("AB", status_wire(&state, 7))).unwrap();
    assert_eq!(
        state.board_recovery.inner.lock().unwrap().values[at]
            .as_ref()
            .unwrap()
            .received,
        first,
        "Duplicate status must not slide freshness"
    );
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 8,
        sent: Stamp::now(),
        received: false,
    });
    let mut pending = status_wire(&state, 8);
    pending[1] = 1;
    observe(&state, &status_packet("AB", pending)).unwrap();
    {
        let inner = state.board_recovery.inner.lock().unwrap();
        assert_eq!(
            inner.values[at].as_ref().unwrap().received,
            first,
            "PENDING neither erases nor refreshes prior confirmed proof"
        );
        assert!(!inner.queries[at].as_ref().unwrap().received);
    }
    observe(&state, &status_packet("AB", status_wire(&state, 8))).unwrap();
    assert!(
        state.board_recovery.inner.lock().unwrap().queries[at]
            .as_ref()
            .unwrap()
            .received
    );
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 9,
        sent: Stamp::now() - QUERY_TTL - Duration::from_millis(1),
        received: false,
    });
    assert!(observe(&state, &status_packet("AB", status_wire(&state, 9))).is_err());
}
#[tokio::test]
async fn connected_board_display_never_renews_mutating_proof_or_accepts_pending_identity() {
    let state = crate::state::tests::test_app_state().await;
    let at = index(Board::ActuatorBoard).unwrap();
    state
        .network_health
        .lock()
        .unwrap()
        .observe("AB", WallInstant::now(), 100);
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 71,
        sent: Stamp::now(),
        received: false,
    });
    observe(&state, &status_packet("AB", status_wire(&state, 71))).unwrap();
    {
        let mut inner = state.board_recovery.inner.lock().unwrap();
        let row = inner.values[at].as_mut().unwrap();
        row.observed_after = Stamp::now() - Duration::from_secs(30);
        assert!(!row.fresh(Stamp::now()));
    }
    let display = sequence_board_display(&state);
    assert!(display["AB"].connected && display["AB"].known);
    assert_eq!(display["AB"].outputs, Some(0));
    assert!(
        display["AB"].outputs_age_ms.is_some_and(|age| age >= 30000),
        "display retains the ORIGINAL QUERY stamp instead of making old registers look new"
    );
    assert!(!display["VB"].known);
    let json = serde_json::to_value(display).unwrap();
    assert_eq!(json["AB"]["boot"], "0000000000000002");
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 72,
        sent: Stamp::now(),
        received: false,
    });
    let mut pending = status_wire(&state, 72);
    pending[1] = 1;
    pending[12..20].copy_from_slice(&4u64.to_le_bytes());
    observe(&state, &status_packet("AB", pending)).unwrap();
    assert!(
        !sequence_board_display(&state)["AB"].known,
        "new boot invalidates retained presentation immediately"
    );
    assert!(state.board_recovery.inner.lock().unwrap().values[at].is_none());
}
#[tokio::test]
async fn honest_io_readback_keeps_actual_identity_for_manual_repair_without_claiming_success() {
    let state = crate::state::tests::test_app_state().await;
    let at = index(Board::ActuatorBoard).unwrap();
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 1,
        sent: Stamp::now(),
        received: false,
    });
    let mut wire = status_wire(&state, 1);
    wire[1] = 7;
    wire[2] = 15;
    wire[3] |= 1;
    observe(&state, &status_packet("AB", wire)).unwrap();
    let inner = state.board_recovery.inner.lock().unwrap();
    let row = &inner.values[at].as_ref().unwrap().value;
    assert_eq!(
        (row.result, row.boot, row.epoch, row.state),
        (7, 2, 3, Some(15))
    );
}
#[tokio::test]
async fn late_status_is_acked_without_mutation_and_does_not_block_next_valid_reply() {
    use sedsnet::router::{EndpointHandler, Router, RouterConfig, RouterSideOptions};
    use std::sync::atomic::{AtomicU64, Ordering};
    let state = crate::state::tests::test_app_state().await;
    let clock = Arc::new(AtomicU64::new(0));
    let receiving = state.clone();
    let tick = clock.clone();
    let host = Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                receive_status(&receiving, packet);
                Ok(())
            },
        )])
        .with_sender("GS"),
        Box::new(move || tick.load(Ordering::Relaxed)),
    );
    let tick = clock.clone();
    let board = Router::new_with_clock(
        RouterConfig::new([]).with_sender("AB"),
        Box::new(move || tick.load(Ordering::Relaxed)),
    );
    let outbound = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let output = outbound.clone();
    let board_side = board.add_side_packed_with_options(
        "wire",
        move |wire| {
            output.lock().unwrap().push(wire.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    let replies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let output = replies.clone();
    let host_side = host.add_side_packed_with_options(
        "wire",
        move |wire| {
            output.lock().unwrap().push(wire.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    board
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "GS",
                1,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            )
            .unwrap(),
            board_side,
        )
        .unwrap();
    host.rx_from_side(
        &sedsnet::discovery::build_discovery_announce("AB", 1, &[]).unwrap(),
        host_side,
    )
    .unwrap();
    let status_type = crate::telemetry_schema::data_type(STATUS_TYPE);
    for (round, nonce) in [8, 9].into_iter().enumerate() {
        if round == 1 {
            state.board_recovery.inner.lock().unwrap().queries
                [index(Board::ActuatorBoard).unwrap()] = Some(Query {
                abort_revision: 0,
                nonce,
                sent: Stamp::now(),
                received: false,
            });
        }
        board
            .tx_queue(status_packet("AB", status_wire(&state, nonce)))
            .unwrap();
        for tick in 0..100 {
            clock.store((round as u64) * 100 + tick, Ordering::Relaxed);
            board.process_all_queues_with_timeout(0).unwrap();
            for packet in std::mem::take(&mut *outbound.lock().unwrap()) {
                host.rx_packed_from_side(&packet, host_side).unwrap();
            }
            host.process_all_queues_with_timeout(0).unwrap();
            for packet in std::mem::take(&mut *replies.lock().unwrap()) {
                board.rx_packed_from_side(&packet, board_side).unwrap();
            }
        }
        assert!(
            !board.has_pending_reliable_tx_type(status_type),
            "Even a semantically obsolete DATA status must retire its transport owner"
        );
        let inner = state.board_recovery.inner.lock().unwrap();
        assert_eq!(
            inner.values[index(Board::ActuatorBoard).unwrap()]
                .as_ref()
                .map(|row| row.value.nonce),
            if round == 0 { None } else { Some(9) }
        );
    }
    let inner = state.board_recovery.inner.lock().unwrap();
    assert!(inner.rejected_statuses >= 1);
    assert!(inner.last_rejection.is_some());
}
#[tokio::test]
async fn proactive_readonly_refresh_preserves_five_second_proof_and_pending_nonce() {
    let state = crate::state::tests::test_app_state().await;
    let start = Stamp::now();
    let row = Observation {
        value: Readback::decode(&status_wire(&state, 44)).unwrap(),
        received: start,
        observed_after: start,
    };
    let answered = Query {
        abort_revision: 0,
        nonce: 44,
        sent: start,
        received: true,
    };
    let pending = Query {
        received: false,
        ..answered.clone()
    };
    let at = start + Duration::from_secs(2);
    assert!(row.fresh(at));
    assert!(readonly_query_candidate(
        true,
        true,
        Some(&row),
        Some(&answered),
        at
    ));
    assert!(!readonly_query_candidate(
        true,
        true,
        Some(&row),
        Some(&pending),
        at
    ));
    assert!(!readonly_query_candidate(
        false,
        true,
        Some(&row),
        Some(&answered),
        at
    ));
    assert!(!readonly_query_candidate(
        true,
        false,
        Some(&row),
        Some(&answered),
        at
    ));
    assert!(!readonly_query_candidate(
        true,
        true,
        Some(&row),
        Some(&answered),
        start + Duration::from_millis(1_999)
    ));
    assert!(!readonly_query_due(
        Some(start),
        start + Duration::from_millis(1_999)
    ));
    assert!(readonly_query_due(Some(start), at));
    assert!(row.fresh(start + Duration::from_secs(15)));
    assert!(!row.fresh(start + Duration::from_millis(15_001)));
    assert_eq!(row.observed_after, start);
}

#[tokio::test]
async fn delayed_reply_cannot_become_fresh_merely_by_arriving_now() {
    let state = crate::state::tests::test_app_state().await;
    let at = index(Board::ActuatorBoard).unwrap();
    let sent = Stamp::now() - READBACK_TTL - Duration::from_millis(10);
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 44,
        sent,
        received: false,
    });
    assert!(observe(&state, &status_packet("AB", status_wire(&state, 44))).is_err());
    let inner = state.board_recovery.inner.lock().unwrap();
    assert!(inner.values[at].is_none());
}
#[tokio::test]
async fn regressed_monotonic_context_cannot_admit_a_fresh_status() {
    let state = crate::state::tests::test_app_state().await;
    let at = index(Board::ActuatorBoard).unwrap();
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 45,
        sent: Stamp::now() + Duration::from_secs(1),
        received: false,
    });
    receive_status(&state, &status_packet("AB", status_wire(&state, 45)));
    let inner = state.board_recovery.inner.lock().unwrap();
    assert!(inner.values[at].is_none());
    assert_eq!(inner.rejected_statuses, 1);
}
#[test]
fn explicit_model_clock_ignores_wall_speed_but_rejects_rollback_or_domain_change() {
    let wall = WallInstant::now();
    let start = Stamp {
        wall,
        model_ms: Some(100),
    };
    let slow_wall = Stamp {
        wall: wall + Duration::from_secs(20),
        model_ms: Some(600),
    };
    assert_eq!(
        slow_wall.checked_duration_since(start),
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        Stamp {
            wall,
            model_ms: Some(99)
        }
        .checked_duration_since(start),
        None
    );
    assert_eq!(
        Stamp {
            wall,
            model_ms: None
        }
        .checked_duration_since(start),
        None
    );
    let real = Stamp {
        wall,
        model_ms: None,
    };
    assert_eq!(
        Stamp {
            wall: wall + Duration::from_millis(500),
            model_ms: None
        }
        .checked_duration_since(real),
        Some(Duration::from_millis(500))
    );
}
