// Fresh MCU receipts, mode resets and HTTP C-board recovery.

fn tf_fresh_receipt_probe() -> Arc<crate::recovery_pending_probe::Probe> {
    // Match the existing native fixture's explicit desired-cache load.
    let _ = crate::network_variables::flight_state();
    let probe = crate::recovery_pending_probe::Probe::new(None);
    probe.reject_gb.store(false, Ordering::Release);
    probe.install();
    probe
}
async fn assert_tf_idle_from_fresh_mcu_receipts(fixture: &Fixture) {
    let state = fixture.state();
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cached_before = state
        .topology_router
        .get()
        .unwrap()
        .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .map(|packet| {
            (
                packet.packet_id(),
                packet.timestamp(),
                packet.payload().to_vec(),
            )
        });
    crate::sequences::refresh_action_policy_now(&state);
    assert_eq!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup,
        "TF policy projection cannot remint readiness from cached contacts"
    );
    assert!(crate::network_variables::automatic_idle_test_snapshot().durable_unchanged(&before));
    assert_eq!(
        state
            .topology_router
            .get()
            .unwrap()
            .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .map(|packet| (
                packet.packet_id(),
                packet.timestamp(),
                packet.payload().to_vec()
            )),
        cached_before
    );
    let required: Vec<_> = Board::ALL
        .iter()
        .copied()
        .filter(|board| state.board_required_for_progression(*board))
        .collect();
    assert!(!required.is_empty());
    let send_fresh = || {
        for board in &required {
            let peer = &fixture
                .native_peers
                .iter()
                .find(|(seen, _)| seen == board)
                .unwrap()
                .1;
            assert_eq!(peer.sender().as_ref(), board.sender_id());
            let utc = state
                .topology_router
                .get()
                .unwrap()
                .network_time_ms()
                .unwrap();
            let packet = Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                board.sender_id(),
                utc,
                Arc::<[u8]>::from([]),
            )
            .unwrap();
            peer.tx_queue(packet).unwrap();
        }
    };
    // Each fresh packet gets ONE nonwaiting readiness attempt, which the
    // SDK refuses (CoreBusy/Busy) while the router worker holds its core.
    // Real MCUs keep sending heartbeats, so the next fresh packet
    // qualifies on its own; send them on a cadence as the boards do,
    // instead of betting the whole wait on a single packet.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            send_fresh();
            let next = tokio::time::Instant::now() + Duration::from_millis(100);
            while tokio::time::Instant::now() < next {
                if state.local_flight_state_snapshot() == crate::types::FlightState::Idle {
                    return;
                }
                assert!(!fixture.pump.is_finished() && !fixture.receiver.is_finished());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    })
    .await
    .expect("fresh real MCU packet must drive TF readiness through actual telemetry worker");
    assert_eq!(
        crate::network_variables::flight_state(),
        0,
        "automatic Idle remains live-only after explicit Startup"
    );
    assert!(crate::network_variables::automatic_idle_test_snapshot().durable_unchanged(&before));
    let cached = state
        .topology_router
        .get()
        .unwrap()
        .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .expect("actual public SDK must retain the new Idle");
    assert_eq!(cached.sender(), "GS");
    assert_eq!(cached.payload(), &[1]);
    assert!(cached.timestamp() > 0);
    assert_ne!(
        cached_before.as_ref().map(|p| p.0),
        Some(cached.packet_id())
    );
}
fn isolated(name: &str) -> bool {
    crate::operator_queue::isolated_case(module_path!(), name)
}
/// Normal Startup->Idle is published by a nonwaiting SDK admission that
/// refuses with CoreBusy while the router worker holds the core. In
/// production the 200 ms sequence tick simply proposes it again; these
/// fixtures run no sequence task, so stand in for that tick (the same
/// Observation/drive_observed_prelaunch_state path) until `done`.
async fn normal_sequence_ticks_until(
    state: &Arc<AppState>,
    done: impl Fn() -> bool,
) -> Result<(), tokio::time::error::Elapsed> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tick.tick().await;
            let next = tokio::time::Instant::now() + Duration::from_millis(200);
            while tokio::time::Instant::now() < next {
                if done() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            crate::sequences::refresh_action_policy_now(state);
        }
    })
    .await
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_mode_reset_preserves_global_broadcast_but_verifies_only_frozen_policy() {
    if isolated("actual_mode_reset_preserves_global_broadcast_but_verifies_only_frozen_policy") {
        return;
    }
    let _tf_probe = crate::runtime_mode::is_test_fire().then(tf_fresh_receipt_probe);
    let fixture = Fixture::new_with_managed_peers().await;
    let state = fixture.state();
    let request = json!({"action":"reset_startup","board":null,"mode":null,
        "backend_instance":hex(&state.board_recovery.identity.unwrap()),
        "reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))});
    // Prepare freezes the reset selection from board presence at that
    // moment, and presence arrives asynchronously from the peers' traffic.
    // Settle it BEFORE Prepare and take the expected mask from that same
    // snapshot; re-reading presence afterwards races boards first heard
    // while Prepare was running. TF peers send nothing the host counts as
    // presence until the fresh MCU receipts below.
    let scope = super::super::scope::mode_scope(crate::station_mode::local_mode());
    let expected = if crate::runtime_mode::is_test_fire() {
        0
    } else {
        scope
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        while crate::board_abort::present_mask(&state) & scope != expected {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("every managed peer's presence must settle before the reset selection");
    let mask = expected;
    let first = super::super::tests::http(
        state.clone(),
        "POST",
        "/api/board-recovery/prepare",
        Some("operator"),
        request.clone(),
    )
    .await;
    let first_status = first.status();
    let first_body = body(first).await;
    let ticket = if mask != 0 {
        // Actual QUERY discovered seeded Abort episodes AFTER the original
        // selection. That intent must die; never auto retry/restamp it.
        assert_eq!(first_status, StatusCode::CONFLICT, "{first_body}");
        assert_eq!(first_body["error"], "recovery_unavailable");
        assert!(
            first_body["message"]
                .as_str()
                .unwrap()
                .contains("Abort episode changed")
        );
        assert!(
            state
                .launch_history
                .lock()
                .unwrap()
                .recovery_pending()
                .is_none()
        );
        assert!(
            state
                .board_recovery
                .coordinator
                .0
                .lock()
                .unwrap()
                .ticket
                .is_none()
        );
        for (_, model) in &fixture.models {
            assert_eq!(model.lock().unwrap().applied, 0);
        }
        // A SECOND explicit request is a new operator intent. The runtime
        // contains no retry loop and the retired first request is not used.
        let second = super::super::tests::http(
            state.clone(),
            "POST",
            "/api/board-recovery/prepare",
            Some("operator"),
            request,
        )
        .await;
        let status = second.status();
        let value = body(second).await;
        assert_eq!(status, StatusCode::OK, "new explicit prepare: {value}");
        value
    } else {
        assert_eq!(first_status, StatusCode::OK, "empty HITL: {first_body}");
        assert_eq!(first_body["confirmation"], "RESET ALL STARTUP; VERIFY NONE");
        for (_, model) in &fixture.models {
            assert!(model.lock().unwrap().requests.is_empty());
        }
        first_body
    };
    assert_eq!(
        ticket["targets"].as_array().unwrap().len(),
        mask.count_ones() as usize
    );
    assert_eq!(ticket["global_startup_best_effort"], true);
    assert_eq!(
        ticket["unselected_board_verification"],
        "unverified_best_effort"
    );
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let result = fixture.terminal().await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["global_startup_best_effort"], true);
    assert_eq!(result["selected_proof_count"], mask.count_ones());
    assert_eq!(
        result["unselected_board_verification"],
        "unverified_best_effort"
    );
    if mask == 0 {
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("no board terminal completion or fresh board proof is claimed")
        );
    } else {
        assert!(
            result["message"]
                .as_str()
                .unwrap()
                .contains("listed proof targets")
        );
    }
    {
        let history = state.launch_history.lock().unwrap();
        let marker = history.recovery_pending().unwrap();
        assert!(marker.verified && marker.published);
        assert_eq!(marker.reset_policy.as_ref().unwrap().verified_mask, mask);
        assert_eq!(marker.targets.len(), mask.count_ones() as usize);
        assert!(!history.automatic_actions_inhibited());
        if mask != 0x7f {
            assert!(
                history.manual_utc_key().is_none(),
                "subset reset cannot fabricate all-seven Manual UTC cohort"
            );
        }
    }
    for (i, board) in BOARDS.iter().enumerate() {
        let model = fixture
            .models
            .iter()
            .find(|(b, _)| b == board)
            .unwrap()
            .1
            .lock()
            .unwrap();
        assert_eq!(model.applied, usize::from(mask & (1 << i) != 0));
    }
    // This fixture explicitly installs each existing peer's FLIGHT_STATE
    // discovery announcement before requests; assert that availability,
    // then observe ACTUAL peer endpoint receipts without adding routes.
    let router = state.topology_router.get().unwrap();
    let topology = router.export_topology();
    assert!(
        BOARDS
            .iter()
            .all(|board| endpoint_verified(&state, *board, &topology))
    );
    let delivered = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let all = {
                let received = fixture.managed_state_receipts.lock().unwrap();
                BOARDS.iter().all(|board| {
                    received.iter().any(|(seen, packet)| {
                        seen == board && packet.sender() == "GS" && packet.payload() == [0]
                    })
                })
            };
            if all {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    let cached = {
        let received = fixture.managed_state_receipts.lock().unwrap();
        let facts=received.iter().take(32).map(|(board,packet)|json!({"board":board.sender_id(),"sender":packet.sender(),"packet_id":packet.packet_id(),"source_utc":packet.timestamp(),"payload":packet.payload(),"type":packet.data_type().as_u32()})).collect::<Vec<_>>();
        let endpoint_count = fixture.incoming_startup.lock().unwrap().len();
        let cached=router.cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .map(|packet|json!({"sender":packet.sender(),"packet_id":packet.packet_id(),"source_utc":packet.timestamp(),"payload":packet.payload()}));
        assert!(
            delivered.is_ok(),
            "all seven available disposable peers must receive global Startup; actual managed callback count={}, endpoint_count={endpoint_count}, first32={facts:?}, host_cache={cached:?}",
            received.len()
        );
        let original = &received
            .iter()
            .find(|(_, packet)| packet.sender() == "GS" && packet.payload() == [0])
            .unwrap()
            .1;
        assert!(original.timestamp() > 0);
        for (_, packet) in received
            .iter()
            .filter(|(_, packet)| packet.sender() == "GS" && packet.payload() == [0])
        {
            assert_eq!(packet.sender(), "GS");
            assert_eq!(
                packet.data_type(),
                crate::telemetry_schema::data_type("FLIGHT_STATE")
            );
            assert_eq!(packet.payload(), [0]);
            assert_eq!(packet.packet_id(), original.packet_id());
            assert_eq!(packet.timestamp(), original.timestamp());
        }
        cached
    };
    // Normal may publish Idle after Startup. TF requires a NEW actual MCU
    // packet; the READ_ONLY peer callbacks never grant that authority.
    if !crate::runtime_mode::is_hitl() {
        assert_eq!(cached.as_ref().unwrap()["sender"], "GS");
        if crate::runtime_mode::is_test_fire() {
            assert_eq!(
                state.local_flight_state_snapshot(),
                crate::types::FlightState::Startup
            );
            assert_eq!(cached.as_ref().unwrap()["payload"], json!([0]));
            assert_tf_idle_from_fresh_mcu_receipts(&fixture).await;
        } else {
            // Startup delivery and the owner's next Idle publication are
            // asynchronous. Observe both real completion signals instead
            // of assuming that receiving Startup already completed Idle.
            normal_sequence_ticks_until(&state, || {
                let idle = state.local_flight_state_snapshot() == crate::types::FlightState::Idle;
                let cached_idle = router
                    .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
                    .is_some_and(|packet| packet.sender() == "GS" && packet.payload() == [1]);
                idle && cached_idle
            })
            .await
            .expect(
                "actual normal owner must advance Startup to Idle and publish its own cached Idle",
            );
            assert_eq!(
                state.local_flight_state_snapshot(),
                crate::types::FlightState::Idle
            );
            let idle = router
                .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
                .unwrap();
            assert_eq!(idle.sender(), "GS");
            assert_eq!(idle.payload(), [1]);
        }
    }
    // Wire receipts do NOT certify unselected MCU application/physical state.
}
/// Entire HTTP/coordinator/SDK path; only GPIO/NVM/ThreadX are inert.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires prebuilt actual AB/VB C bridge fixtures"]
async fn actual_http_single_prepare_confirm_recovers_completed_c_boards_then_reset() {
    run_http_c_completed_recovery(false).await;
}
/// Separate explicit review-refresh experiment, never a single-Prepare proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires prebuilt actual AB/VB C bridge fixtures"]
async fn actual_http_c_recovery_with_explicit_review_refreshes() {
    run_http_c_completed_recovery(true).await;
}
async fn run_http_c_completed_recovery(explicit_review_refresh: bool) {
    let fixture = Fixture::from_saved_with_services_profile_and_c_boards(
        None, None, None, true, false, true, true,
    )
    .await;
    let state = fixture.state();
    // Unrelated metadata peers start normally; discovering a new Abort
    // during review must still invalidate a frozen scope (tested separately).
    for (board, model) in &fixture.models {
        if !matches!(board, Board::ActuatorBoard | Board::ValveBoard) {
            model.lock().unwrap().state = 0;
        }
    }
    let router = state.topology_router.get().unwrap().clone();
    // A live 100 Hz unrelated producer continues through every drain and
    // recovery. Keep physical telemetry owners outstanding as well.
    let mut held = Vec::new();
    for _ in 0..100 {
        let p = Packet::new(
            crate::telemetry_schema::data_type("KG50"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "DAQ",
            1,
            Arc::from(1f32.to_le_bytes()),
        )
        .unwrap();
        let bytes = sedsnet::wire_format::pack_packet(&p).to_vec();
        state
            .transport_tx_activity
            .try_enqueue_owned(false, bytes, |b| {
                held.push(b);
                Ok(())
            })
            .unwrap();
    }
    let producing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let producer_active = producing.clone();
    let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let producer_count = produced.clone();
    let traffic = tokio::spawn(async move {
        loop {
            if !producer_active.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(2)).await;
                continue;
            }
            let p = Packet::new(
                crate::telemetry_schema::data_type("KG50"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "DAQ",
                crate::system_clock::required_control_network_utc_ms(&router).unwrap(),
                Arc::from(1f32.to_le_bytes()),
            )
            .unwrap();
            if router.try_tx_queue(p).is_ok() {
                producer_count.fetch_add(1, Ordering::Relaxed);
            } // Busy telemetry retries on the next tick.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    struct StopTraffic(JoinHandle<()>);
    impl Drop for StopTraffic {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _traffic = StopTraffic(traffic);
    let mut initial_epochs = Vec::new();
    for board in [Board::ActuatorBoard, Board::ValveBoard] {
        // Human review is separate from the SDK receive callback completing.
        if explicit_review_refresh {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let response=super::super::tests::http(state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"recover_abort","board":board.sender_id(),"mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
        let status = response.status();
        let ticket = body(response).await;
        if status != StatusCode::OK {
            let diagnostic = super::super::tests::http(
                state.clone(),
                "POST",
                "/api/board-recovery/query",
                Some("operator"),
                json!({"board":board.sender_id()}),
            )
            .await;
            eprintln!(
                "Prepare {board:?}={ticket}; following QUERY {} {}",
                diagnostic.status(),
                body(diagnostic).await
            );
        }
        assert_eq!(status, StatusCode::OK, "{ticket}");
        let initial = state.board_recovery.inner.lock().unwrap().values[index(board).unwrap()]
            .as_ref()
            .unwrap()
            .value
            .clone();
        assert_eq!(
            initial.state,
            Some(7),
            "Prepare queried actual C completed Launch owner"
        );
        initial_epochs.push((board, initial.epoch));
        producing.store(true, Ordering::Release);
        let response = fixture.confirm(&ticket).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            body(response).await
        );
        let result = fixture.terminal().await;
        assert_eq!(result["success"], true, "{result}");
        producing.store(false, Ordering::Release);
        if explicit_review_refresh {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let row = state.board_recovery.inner.lock().unwrap().values[index(board).unwrap()]
            .as_ref()
            .unwrap()
            .value
            .clone();
        assert_eq!(row.state, Some(1));
        assert_eq!(row.epoch, initial.epoch + 1);
    }
    // Explicit separate HTTP review attempts, not a mutating retry or an
    // overwritten sealed intent. Keep admission failures observable.
    let mut review_attempts = 0;
    let ticket = loop {
        review_attempts += 1;
        let response=super::super::tests::http(state.clone(),"POST","/api/board-recovery/prepare",Some("operator"),json!({"action":"reset_startup","board":null,"boards":BOARDS.iter().map(|b|b.sender_id()).collect::<Vec<_>>(),"mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
        let status = response.status();
        let ticket = body(response).await;
        if status == StatusCode::OK {
            break ticket;
        }
        eprintln!("Explicit global review attempt {review_attempts}: {status} {ticket}");
        assert_eq!(ticket["error"], "fresh_query_required", "{ticket}");
        assert!(
            explicit_review_refresh && review_attempts < 20,
            "single Prepare must succeed; bounded explicit review experiment is separate"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    eprintln!(
        "Global HTTP review accepted on attempt {review_attempts}; explicit refresh allowed={explicit_review_refresh}"
    );
    producing.store(true, Ordering::Release);
    eprintln!("Global HTTP Confirm starting");
    let response = fixture.confirm(&ticket).await;
    eprintln!("Global HTTP Confirm returned");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        body(response).await
    );
    let result = fixture.terminal().await;
    assert_eq!(result["success"], true, "{result}");
    eprintln!("Global HTTP reset completed with verified C readbacks");
    producing.store(false, Ordering::Release);
    if explicit_review_refresh {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(result["reset_applied_state"], 0);
    for (board, epoch) in initial_epochs {
        let row = state.board_recovery.inner.lock().unwrap().values[index(board).unwrap()]
            .as_ref()
            .unwrap()
            .value
            .clone();
        assert_eq!(row.state, Some(0));
        assert_eq!(row.epoch, epoch + 2);
        let name = if board == Board::ActuatorBoard {
            "ACTUATOR_COMMAND"
        } else {
            "VALVE_COMMAND"
        };
        let destination = if board == Board::ActuatorBoard {
            "ACTUATOR_BOARD"
        } else {
            "VALVE_BOARD"
        };
        let router = state.topology_router.get().unwrap();
        let command = Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint(destination)],
            "GS",
            crate::system_clock::required_control_network_utc_ms(router).unwrap(),
            Arc::from([9u8]),
        )
        .unwrap();
        let id = command.packet_id();
        eprintln!("Ordinary {board:?} command admission starting");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match router.try_tx_queue(command.clone()) {
                    Ok(()) => break,
                    Err(sedsnet::TelemetryError::Io("router core busy")) => {
                        tokio::time::sleep(Duration::from_millis(2)).await
                    }
                    Err(reason) => panic!("ordinary fixture command rejected: {reason:?}"),
                }
            }
        })
        .await
        .expect("non-admitted ordinary fixture packet retained within deadline");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fixture
                .models
                .iter()
                .find(|(b, _)| *b == board)
                .unwrap()
                .1
                .lock()
                .unwrap()
                .requests
                .iter()
                .any(|p| p.packet_id() == id)
            {
                assert!(
                    !fixture.pump.is_finished(),
                    "C command admission must succeed"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }
    assert!(
        produced.load(Ordering::Acquire) > 0,
        "actual SDK accepted telemetry during recovery drains"
    );
    assert!(
        state.has_pending_transport_tx(),
        "continuous unrelated ownership survived recovery"
    );
    for bytes in &held {
        state.transport_tx_activity.complete_frame(bytes);
    }
}
