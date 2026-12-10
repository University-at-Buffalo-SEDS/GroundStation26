// The coordinator test fixture.

impl Fixture {
    async fn new() -> Self {
        Self::from_saved(None, None).await
    }
    async fn new_with_managed_peers() -> Self {
        Self::from_saved_with_clock_and_services(None, None, None, true).await
    }
    async fn from_saved(
        journal: Option<Vec<u8>>,
        retained: Option<Vec<(Board, Arc<Mutex<Model>>)>>,
    ) -> Self {
        Self::from_saved_with_clock(journal, retained, None).await
    }
    async fn from_saved_with_clock(
        journal: Option<Vec<u8>>,
        retained: Option<Vec<(Board, Arc<Mutex<Model>>)>>,
        clock: Option<Box<dyn sedsnet::router::Clock + Send + Sync>>,
    ) -> Self {
        Self::from_saved_with_clock_and_services(journal, retained, clock, false).await
    }
    async fn from_saved_with_clock_and_services(
        journal: Option<Vec<u8>>,
        retained: Option<Vec<(Board, Arc<Mutex<Model>>)>>,
        clock: Option<Box<dyn sedsnet::router::Clock + Send + Sync>>,
        managed_peers: bool,
    ) -> Self {
        Self::from_saved_with_services_profile_and_c_boards(
            journal,
            retained,
            clock,
            managed_peers,
            false,
            false,
            false,
        )
        .await
    }
    async fn new_with_active_startup_peer_services() -> Self {
        Self::from_saved_with_services_profile_and_c_boards(
            None, None, None, true, true, false, false,
        )
        .await
    }
    async fn from_saved_with_services_profile(
        journal: Option<Vec<u8>>,
        retained: Option<Vec<(Board, Arc<Mutex<Model>>)>>,
        clock: Option<Box<dyn sedsnet::router::Clock + Send + Sync>>,
        managed_peers: bool,
        active_startup_services: bool,
        ignition_peer_services: bool,
    ) -> Self {
        Self::from_saved_with_services_profile_and_c_boards(
            journal,
            retained,
            clock,
            managed_peers,
            active_startup_services,
            ignition_peer_services,
            false,
        )
        .await
    }
    async fn from_saved_with_services_profile_and_c_boards(
        journal: Option<Vec<u8>>,
        retained: Option<Vec<(Board, Arc<Mutex<Model>>)>>,
        clock: Option<Box<dyn sedsnet::router::Clock + Send + Sync>>,
        managed_peers: bool,
        active_startup_services: bool,
        ignition_peer_services: bool,
        actual_c_boards: bool,
    ) -> Self {
        let mut http = super::super::tests::http_fixture().await;
        let restarting = journal.is_some();
        if let Some(bytes) = journal {
            std::fs::write(http.directory.join("clock.json"), bytes).unwrap();
        }
        let (tx, commands) = mpsc::channel(8);
        Arc::get_mut(&mut http.state).unwrap().cmd_tx = tx;
        // Bind the real recording owner and the producer to the same channel,
        // matching production main rather than the old metadata-only fixture.
        let (db, db_rx) = mpsc::channel(64);
        Arc::get_mut(&mut http.state).unwrap().db_queue_tx = db.clone();
        let state = http.state.clone();
        let native_probe = if crate::runtime_mode::is_test_fire() {
            crate::recovery_pending_probe::take_next()
        } else {
            None
        };
        if let Some(p) = &native_probe {
            p.bind(&state);
        }
        *state.launch_history.lock().unwrap() = crate::launch_history::Store::open(
            http.directory.join("clock.json"),
            false,
            None,
            10000,
            0,
        )
        .unwrap();
        let (owner, generation) = state
            .launch_history
            .lock()
            .unwrap()
            .restored_recovery_barrier();
        state
            .operator_admission_barrier
            .store(owner, Ordering::Release);
        state
            .automatic_generation
            .store(generation, Ordering::Release);
        let initial_utc = state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .map_or(1_793_000_000_000, |marker| marker.origin_utc_ms + 100);
        crate::gse::initialize(&state);
        let raw_state_receipts = Arc::new(Mutex::new(Vec::<Packet>::new()));
        let received_raw = raw_state_receipts.clone();
        let controller_receipts = Arc::new(Mutex::new(Vec::<Packet>::new()));
        let received_controls = controller_receipts.clone();
        let native_enabled = native_probe.is_some();
        let weak = Arc::downgrade(&state);
        let config = RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                let ingress = weak.upgrade().map(|state| {
                    let generation = crate::gse::automatic_generation(&state);
                    (state, generation)
                });
                if ["FLIGHT_COMMAND", "VALVE_COMMAND", "ACTUATOR_COMMAND"]
                    .iter()
                    .any(|name| packet.data_type() == crate::telemetry_schema::data_type(name))
                {
                    received_controls.lock().unwrap().push(packet.clone());
                }
                if let Some((state, ingress_generation)) = ingress {
                    // Private test ingress mirrors production ABORT endpoint observation.
                    if packet.data_type() == crate::telemetry_schema::data_type("ABORT")
                        && postmission_native_ingress_enabled(&state)
                    {
                        crate::deferred_abort::observe(
                            &state,
                            packet,
                            crate::gse::automatic_generation(&state),
                        );
                    }
                    crate::board_abort::observe_raw(&state, packet);
                    // Production ingress records actual board contact
                    // before applying a correlated readback. Mirror that
                    // receipt here; never seed synthetic board liveness.
                    if packet.data_type() == crate::telemetry_schema::data_type(STATUS_TYPE)
                        && Readback::decode(packet.payload()).is_some()
                        && let Some(board) = state.board_from_network_sender(packet.sender())
                    {
                        state.mark_board_seen(
                            board.sender_id(),
                            crate::telemetry_task::get_current_timestamp_ms(),
                        );
                    }
                    receive_status(&state, packet);
                    if crate::runtime_mode::is_test_fire() {
                        pending_epoch_note_ingress(&state, packet);
                    }
                    if crate::runtime_mode::is_test_fire()
                        && native_enabled
                        && packet.data_type() == crate::telemetry_schema::data_type("HEARTBEAT")
                    {
                        state.ring_buffer.lock().unwrap().push(
                            crate::ring_buffer::ReceivedPacket::Telemetry {
                                packet: packet.clone(),
                                ingress_generation,
                            },
                        );
                    }
                    if packet.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE") {
                        received_raw.lock().unwrap().push(packet.clone());
                        if crate::telemetry_task::queued_phase_probe::observe_sdk_ingress(
                            &state,
                            packet,
                            ingress_generation,
                        ) {
                            // Exact production main flight-state ingress behavior:
                            // the dedicated status path above remains independent.
                            state.ring_buffer.lock().unwrap().push(
                                crate::ring_buffer::ReceivedPacket::Telemetry {
                                    packet: packet.clone(),
                                    ingress_generation,
                                },
                            );
                        }
                    }
                }
                Ok(())
            },
        )])
        .with_sender("GS")
        // Identical host resource policy to actual main, not peer policy.
        .with_memory_config(crate::network_memory_config())
        .unwrap();
        let host = Arc::new(match clock {
            Some(clock) => Router::new_with_clock(config, clock),
            None => Router::new(config),
        });
        let actual_memory: Value = serde_json::from_str(&host.export_memory_layout_json()).unwrap();
        let configured_memory = crate::network_memory_config();
        assert_eq!(
            actual_memory["shared_queue_bytes_allocated"],
            configured_memory.max_queue_budget
        );
        eprintln!(
            "actual GS fixture host memory: {actual_memory}; config starting={}, recent={}, growth={}",
            configured_memory.starting_queue_size,
            configured_memory.max_recent_rx_ids,
            configured_memory.queue_grow_step
        );
        host.try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            initial_utc,
        ))
        .unwrap();
        host.enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        assert!(state.topology_router.set(host.clone()).is_ok());
        if restarting {
            crate::network_variables::initialize_for_state(&state, &host).unwrap();
        }
        let mut links = Vec::new();
        let mut models = Vec::new();
        let mut native_peers = Vec::new();
        let incoming_startup = Arc::new(Mutex::new(Vec::<(Board, Packet)>::new()));
        let managed_state_receipts = Arc::new(Mutex::new(Vec::<(Board, Packet)>::new()));
        for board in BOARDS {
            let requests = Arc::new(Mutex::new(Vec::<Packet>::new()));
            let capture = requests.clone();
            let dedicated = crate::telemetry_schema::endpoint(endpoint(board));
            let state_receipts = incoming_startup.clone();
            let mut peer_handlers = vec![
                EndpointHandler::new_packet_handler(dedicated, move |packet| {
                    capture.lock().unwrap().push(packet.clone());
                    Ok(())
                }),
                EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint("FLIGHT_STATE"),
                    move |packet| {
                        state_receipts.lock().unwrap().push((board, packet.clone()));
                        Ok(())
                    },
                ),
            ];
            if active_startup_services && board == Board::GatewayBoard {
                // Native SDK delivery without an application valve ACK:
                // the real startup owner must wait, not invent completion.
                peer_handlers.push(EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint("VALVE_BOARD"),
                    |_| Ok(()),
                ));
                peer_handlers.push(EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
                    |_| Ok(()),
                ));
            }
            if ignition_peer_services || actual_c_boards {
                let name = match board {
                    Board::ActuatorBoard => Some("ACTUATOR_BOARD"),
                    Board::ValveBoard => Some("VALVE_BOARD"),
                    Board::FlightComputer => Some("FLIGHT_CONTROLLER"),
                    _ => None,
                };
                if let Some(name) = name {
                    // Actual peer-owned command endpoint: discover via SDK,
                    // not an injected host route or a synthetic proof mask.
                    peer_handlers.push(EndpointHandler::new_packet_handler(
                        crate::telemetry_schema::endpoint(name),
                        {
                            let capture = requests.clone();
                            move |packet| {
                                if actual_c_boards
                                    && matches!(board, Board::ActuatorBoard | Board::ValveBoard)
                                    && ["ACTUATOR_COMMAND", "VALVE_COMMAND"].iter().any(|name| {
                                        packet.data_type()
                                            == crate::telemetry_schema::data_type(name)
                                    })
                                {
                                    capture.lock().unwrap().push(packet.clone());
                                }
                                Ok(())
                            }
                        },
                    ));
                }
            }
            let peer_config = RouterConfig::new(peer_handlers).with_sender(board.sender_id());
            let router = Arc::new(if !crate::runtime_mode::is_test_fire() {
                Router::new(peer_config)
            } else if let Some(clock) = native_probe.as_ref().and_then(|p| p.clock.clone()) {
                Router::new_with_clock(
                    peer_config,
                    Box::new(crate::recovery_pending_probe::ClockSource(clock)),
                )
            } else {
                Router::new(peer_config)
            });
            if managed_peers {
                // Match all seven actual flight_state_cache_init owners:
                // seds_router_enable_network_variable(FSTATE,true,false).
                let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
                router
                    .enable_network_variable(
                        ty,
                        sedsnet::router::NetworkVariablePermissions::READ_ONLY,
                    )
                    .unwrap();
                let managed_receipts = managed_state_receipts.clone();
                let probe = native_probe.clone();
                let weak_peer = Arc::downgrade(&router);
                router
                    .on_network_variable_update(ty, move |packet| {
                        managed_receipts
                            .lock()
                            .unwrap()
                            .push((board, packet.clone()));
                        if let Some(p) = &probe {
                            p.observe(board, packet);
                            if board == Board::GatewayBoard && p.reject_gb.load(Ordering::Acquire) {
                                weak_peer
                                    .upgrade()
                                    .unwrap()
                                    .invalidate_network_variable_cache(ty);
                                return Err(sedsnet::TelemetryError::HandlerError(
                                    "native GB strict-readiness refusal model",
                                ));
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
            }
            let outgoing = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let output = outgoing.clone();
            let outgoing_wire_probe = native_probe.clone();
            let hs = host.add_side_packed_with_options(
                format!("wire-{}", board.sender_id()),
                move |wire| {
                    if let Some(p) = &outgoing_wire_probe {
                        p.observe_wire("host_emit", board, wire);
                    }
                    output.lock().unwrap().push(wire.to_vec());
                    Ok(())
                },
                RouterSideOptions {
                    reliable_enabled: if crate::runtime_mode::is_test_fire() {
                        native_probe.is_none()
                    } else {
                        true
                    },
                    ..Default::default()
                },
            );
            let incoming = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let output = incoming.clone();
            let incoming_wire_probe = native_probe.clone();
            let bs = router.add_side_packed_with_options(
                "wire",
                move |wire| {
                    if let Some(p) = &incoming_wire_probe {
                        p.observe_wire("peer_emit", board, wire);
                    }
                    output.lock().unwrap().push(wire.to_vec());
                    Ok(())
                },
                RouterSideOptions {
                    reliable_enabled: if crate::runtime_mode::is_test_fire() {
                        native_probe.is_none()
                    } else {
                        true
                    },
                    ..Default::default()
                },
            );
            host.rx_from_side(
                &sedsnet::discovery::build_discovery_announce(
                    board.sender_id(),
                    1,
                    &[dedicated, crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                )
                .unwrap(),
                hs,
            )
            .unwrap();
            router
                .rx_from_side(
                    &sedsnet::discovery::build_discovery_announce(
                        "GS",
                        1,
                        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    )
                    .unwrap(),
                    bs,
                )
                .unwrap();
            let model = retained
                .as_ref()
                .and_then(|models| models.iter().find(|(id, _)| *id == board))
                .map(|(_, model)| model.clone())
                .unwrap_or_else(|| {
                    Arc::new(Mutex::new(Model {
                        hardened: true,
                        manual_v1: false,
                        boot: 42,
                        epoch: 8,
                        state: 15,
                        result: 0,
                        applied: 0,
                        requests: Vec::new(),
                        seen: HashMap::new(),
                        pending_only: false,
                        latched_progress: false,
                        abort_after_apply: false,
                        fail_result: None,
                        output_override: None,
                        fail_first_readback: false,
                        retained_first: None,
                        resync: false,
                        recover_delay: Duration::ZERO,
                        first_receipt: HashMap::new(),
                        lose_proof_replies: 0,
                        silent_queries: false,
                        offline: false,
                        query_delay: Duration::ZERO,
                        lose_alternate_queries: false,
                        queries_seen: 0,
                        reset_any: false,
                        pulse_active: false,
                    }))
                });
            models.push((board, model.clone()));
            native_peers.push((board, router.clone()));
            links.push(Link {
                board,
                router,
                host_side: hs,
                board_side: bs,
                outgoing,
                incoming,
                requests,
                model,
                pending_rx: VecDeque::new(),
                held: Vec::new(),
                c_bridge: (actual_c_boards
                    && matches!(board, Board::ActuatorBoard | Board::ValveBoard))
                .then(|| super::c_board_ordering_tests::Bridge::start(board)),
            });
        }
        let ignition_wire_hold = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let pump_hold = ignition_wire_hold.clone();
        let rediscover = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pump_rediscover = rediscover.clone();
        let pump_host = host.clone();
        let pump = tokio::spawn(async move {
            loop {
                if pump_hold.load(Ordering::Acquire) != 0 {
                    pump_hold.store(2, Ordering::Release);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                    continue;
                }
                if pump_rediscover.load(Ordering::Acquire) {
                    for link in &links {
                        let announce = sedsnet::discovery::build_discovery_announce(
                            link.board.sender_id(),
                            crate::telemetry_task::get_current_timestamp_ms(),
                            &[
                                crate::telemetry_schema::endpoint(endpoint(link.board)),
                                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
                            ],
                        )
                        .unwrap();
                        let _ = pump_host.rx_from_side(&announce, link.host_side);
                    }
                    pump_rediscover.store(false, Ordering::Release);
                }
                // The actual telemetry task is the sole host queue owner.
                for link in &mut links {
                    if link.model.lock().unwrap().offline {
                        // Off the network: nothing reaches it and it sends nothing.
                        link.outgoing.lock().unwrap().clear();
                        continue;
                    }
                    if link.board == Board::GatewayBoard
                        && native_probe.as_ref().is_some_and(|p| p.get_due())
                    {
                        link.router
                            .request_managed_variable(crate::telemetry_schema::data_type(
                                "FLIGHT_STATE",
                            ))
                            .unwrap();
                    }
                    for wire in std::mem::take(&mut *link.outgoing.lock().unwrap()) {
                        let result = link.router.rx_packed_from_side(&wire, link.board_side);
                        if result.is_ok()
                            && let Some(p) = &native_probe
                        {
                            p.observe_wire("peer_ingress_accepted", link.board, &wire);
                        }
                        if crate::runtime_mode::is_test_fire() {
                            crate::recovery_pending_probe::peer_result(
                                native_probe.as_ref(),
                                result,
                            );
                        } else {
                            result.unwrap();
                        }
                    }
                    let result = link.router.process_all_queues_with_timeout(0);
                    if crate::runtime_mode::is_test_fire() {
                        crate::recovery_pending_probe::peer_result(native_probe.as_ref(), result);
                    } else {
                        result.unwrap();
                    }
                    for packet in std::mem::take(&mut *link.requests.lock().unwrap()) {
                        if let Some(bridge) = &mut link.c_bridge {
                            let response = bridge.packet(&packet);
                            link.model.lock().unwrap().requests.push(packet.clone());
                            if packet.data_type() != crate::telemetry_schema::data_type(QUERY_TYPE)
                            {
                                assert_eq!(response[0], 0, "actual C ordinary command admission");
                                continue;
                            }
                            let reply = Packet::new(
                                crate::telemetry_schema::data_type(STATUS_TYPE),
                                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                                &link.router.sender(),
                                packet.timestamp(),
                                Arc::from(response),
                            )
                            .unwrap();
                            link.router.tx_queue(reply).unwrap();
                            continue;
                        }
                        let wire = packet.payload();
                        assert_eq!(wire.len(), 32);
                        let nonce = u64::from_le_bytes(wire[4..12].try_into().unwrap());
                        let mut m = link.model.lock().unwrap();
                        m.requests.push(packet.clone());
                        let mut response = vec![0u8; 40];
                        response[0] = 1;
                        response[4..12].copy_from_slice(&wire[4..12]);
                        response[32..40].copy_from_slice(&wire[24..32]);
                        let physical = matches!(
                            link.board,
                            Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
                        );
                        if wire[1] == 0 && m.applied > 0 && m.abort_after_apply {
                            m.abort_after_apply = false;
                            m.state = 15;
                            m.epoch += 1;
                        }
                        if wire[1] == 1 && m.latched_progress && !m.seen.contains_key(&nonce) {
                            let mut progress = response.clone();
                            progress[1] = 1;
                            progress[2] = m.state;
                            progress[3] = 0x2d | if physical { 0x12 } else { 0 };
                            progress[12..20].copy_from_slice(&m.boot.to_le_bytes());
                            progress[20..24].copy_from_slice(&m.epoch.to_le_bytes());
                            progress[28..32].copy_from_slice(
                                &safe_output_mask(link.board).unwrap_or(0).to_le_bytes(),
                            );
                            let progress = Packet::new(
                                crate::telemetry_schema::data_type(STATUS_TYPE),
                                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                                &link.router.sender(),
                                packet.timestamp(),
                                Arc::from(progress),
                            )
                            .unwrap();
                            link.router.tx_queue(progress).unwrap();
                        }
                        let mut result = m.result;
                        let mut identity_rejected = false;
                        if wire[1] == 3
                            && m.reset_any
                            && m.pulse_active
                            && !m.seen.contains_key(&nonce)
                        {
                            result = 5; // BOARD_RECOVERY_RESULT_UNSAFE: nothing changes.
                            identity_rejected = true;
                        } else if wire[1] == 1
                            || (wire[1] == 2 && m.resync)
                            || (wire[1] == 3 && m.reset_any)
                        {
                            if let Some(old) = m.seen.get(&nonce) {
                                response = old.clone();
                            } else {
                                let expected_boot =
                                    u64::from_le_bytes(wire[12..20].try_into().unwrap());
                                let live_boot = if m.boot == 0 && m.retained_first.is_some() {
                                    u64::MAX
                                } else {
                                    m.boot
                                };
                                let expected_epoch =
                                    u32::from_le_bytes(wire[20..24].try_into().unwrap());
                                // Actual AB/VB V1 storage admission rejects stale boot/epoch
                                // with result4, then transport reports CURRENT state/identity.
                                // This fixture must not panic or rewrite the frozen request.
                                if expected_boot != live_boot || expected_epoch != m.epoch {
                                    result = 4; // BOARD_RECOVERY_RESULT_STALE
                                    identity_rejected = true;
                                } else if let Some(failure) = m.fail_result {
                                    result = failure;
                                } else if m.pending_only {
                                    result = 1;
                                } else if m.boot == u64::MAX {
                                    m.retained_first = Some((wire.to_vec(), packet.timestamp()));
                                    if m.fail_first_readback {
                                        m.boot = 0;
                                        m.result = 7;
                                        m.retained_first =
                                            Some((wire.to_vec(), packet.timestamp()));
                                    } else {
                                        m.boot = 1;
                                        m.result = 0;
                                    }
                                    result = 7;
                                } else if m.boot == 0 && m.retained_first.is_some() {
                                    let (failed, failed_time) = m.retained_first.as_ref().unwrap();
                                    assert!(packet.timestamp() > *failed_time);
                                    assert_ne!(&wire[4..12], &failed[4..12]);
                                    m.boot = 1;
                                    m.result = 0;
                                    result = 7;
                                } else if wire[1] == 2 && m.output_override.is_some() {
                                    result = 4; // Firmware refuses; nothing is driven.
                                    identity_rejected = true;
                                } else {
                                    m.epoch += 1;
                                    m.state = wire[2];
                                    m.result = 0;
                                    result = 0;
                                    m.applied += 1;
                                }
                            }
                        }
                        let due = (wire[1] != 0 && !m.recover_delay.is_zero())
                            .then(|| {
                                let delay = m.recover_delay;
                                *m.first_receipt
                                    .entry(nonce)
                                    .or_insert_with(WallInstant::now)
                                    + delay
                            })
                            .or_else(|| {
                                (wire[1] == 0 && !m.query_delay.is_zero())
                                    .then(|| WallInstant::now() + m.query_delay)
                            });
                        if !m.seen.contains_key(&nonce) || wire[1] == 0 {
                            response[1] = result;
                            response[2] = m.state;
                            response[3] = 0x04
                                | if m.hardened { 0x20 } else { 0 }
                                | if physical && m.manual_v1 { 0x40 } else { 0 }
                                | if m.state != 255 { 8 } else { 0 }
                                | if physical {
                                    if m.pulse_active { 0x10 } else { 0x12 }
                                } else {
                                    0
                                }
                                | if m.resync && resync_board(link.board) {
                                    0x80
                                } else {
                                    0
                                }
                                | if m.reset_any && link.board == Board::FlightComputer {
                                    0x80
                                } else {
                                    0
                                }
                                | if m.state == 15 || m.retained_first.is_some() && m.applied == 0 {
                                    1
                                } else {
                                    0
                                };
                            response[12..20].copy_from_slice(&m.boot.to_le_bytes());
                            response[20..24].copy_from_slice(&m.epoch.to_le_bytes());
                            response[28..32].copy_from_slice(
                                &m.output_override
                                    .or(m.pulse_active.then_some(1))
                                    .unwrap_or_else(|| safe_output_mask(link.board).unwrap_or(0))
                                    .to_le_bytes(),
                            );
                            if wire[1] != 0 && result != 1 && !identity_rejected {
                                m.seen.insert(nonce, response.clone());
                            }
                        }
                        if m.offline || wire[1] == 0 && m.silent_queries {
                            continue;
                        }
                        if wire[1] == 0 && m.lose_alternate_queries {
                            m.queries_seen += 1;
                            if m.queries_seen % 2 == 1 {
                                continue;
                            }
                        }
                        if wire[1] == 0 && m.applied > 0 && m.lose_proof_replies > 0 {
                            m.lose_proof_replies -= 1;
                            continue;
                        }
                        drop(m);
                        let reply = Packet::new(
                            crate::telemetry_schema::data_type(STATUS_TYPE),
                            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                            &link.router.sender(),
                            packet.timestamp(),
                            Arc::from(response),
                        )
                        .unwrap();
                        match due {
                            Some(due) if due > WallInstant::now() => link.held.push((due, reply)),
                            _ => link.router.tx_queue(reply).unwrap(),
                        }
                    }
                    let now = WallInstant::now();
                    for (_, reply) in link.held.extract_if(.., |(due, _)| *due <= now) {
                        link.router.tx_queue(reply).unwrap();
                    }
                    let result = link.router.process_all_queues_with_timeout(0);
                    if crate::runtime_mode::is_test_fire() {
                        crate::recovery_pending_probe::peer_result(native_probe.as_ref(), result);
                    } else {
                        result.unwrap();
                    }
                    link.pending_rx
                        .extend(std::mem::take(&mut *link.incoming.lock().unwrap()));
                    assert!(
                        link.pending_rx.len() <= 1024,
                        "bounded test wire retains backpressure"
                    );
                    while let Some(wire) = link.pending_rx.front() {
                        if native_probe
                            .as_ref()
                            .is_some_and(|p| p.should_hold_get(link.board, wire))
                        {
                            break;
                        }
                        match pump_host.rx_packed_from_side(wire, link.host_side) {
                            Ok(()) => {
                                if let Some(p) = &native_probe {
                                    p.observe_wire("host_ingress_accepted", link.board, wire);
                                }
                                link.pending_rx.pop_front();
                            }
                            Err(sedsnet::TelemetryError::Io("rx queue busy")) => break,
                            Err(error) => {
                                panic!("test wire admission failed without losing frame: {error:?}")
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let receiver = tokio::spawn(crate::telemetry_task::telemetry_task(
            state.clone(),
            host,
            vec![],
            commands,
            db_rx,
            state.shutdown_subscribe(),
        ));
        let fixture = Self {
            http,
            pump,
            receiver,
            models,
            raw_state_receipts,
            incoming_startup,
            managed_state_receipts,
            controller_receipts,
            ignition_wire_hold,
            rediscover,
            _db: db,
            native_peers,
        };
        if managed_peers {
            // Observe REAL SDK service discovery, never inject owner IDs or
            // rewrite routes to force multicast. No application request yet.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let topology = fixture
                        .http
                        .state
                        .topology_router
                        .get()
                        .unwrap()
                        .export_topology();
                    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
                    let ready = BOARDS.iter().all(|board| {
                        topology.routes.iter().any(|route| {
                            route.announcers.iter().any(|announcer| {
                                announcer.sender_id == board.sender_id()
                                    && announcer.reachable_network_variables.contains(&ty)
                            })
                        })
                    });
                    if ready {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("actual READ_ONLY peer services must be discovered before reset intent");
        }
        if ignition_peer_services {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if crate::ignition_pair::require_routes(&fixture.state()).is_ok() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("actual command peer endpoints must be SDK-discovered");
        }
        fixture
    }
    fn state(&self) -> Arc<AppState> {
        self.http.state.clone()
    }
    async fn inject_state(&self, packet: Packet) {
        let router = self.http.state.topology_router.get().unwrap();
        let id = packet.packet_id();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match router.rx_queue(packet.clone()) {
                    Ok(()) => break,
                    Err(sedsnet::TelemetryError::Io("rx queue busy")) => {
                        tokio::time::sleep(Duration::from_millis(2)).await
                    }
                    Err(error) => panic!("actual ingress refused fixture packet: {error:?}"),
                }
            }
            while !self
                .raw_state_receipts
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.packet_id() == id)
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("actual receiver-owned state callback must finish");
    }
    async fn query(&self, board: Board) {
        let state = self.state();
        let origin = Token::capture(&state, 0);
        // Fixture warm-up precedes the operation under test. Like production
        // Prepare, retry ONLY marked never-owned read-only CoreBusy offers.
        // HTTP 200 stops immediately; generic failures and owner 409 do not retry.
        admit_prepare_query(
            || origin_current(&state, origin)
                .then_some(())
                .ok_or("Fixture Query origin changed during warm-up"),
            || super::super::tests::http(
                state.clone(),
                "POST",
                "/api/board-recovery/query",
                Some("operator"),
                json!({"board":board.sender_id()}),
            ),
        ).await.expect("Fixture read-only Query warm-up must acquire actual SDK ownership before the operation under test");
        let nonce = self.http.state.board_recovery.inner.lock().unwrap().queries
            [index(board).unwrap()]
        .as_ref()
        .unwrap()
        .nonce;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let fresh = self.http.state.board_recovery.inner.lock().unwrap().values
                    [index(board).unwrap()]
                .as_ref()
                .is_some_and(|row| row.value.nonce == nonce && row.fresh(Stamp::now()));
                if fresh {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn rediscover(&self) {
        self.rediscover.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), async {
            while self.rediscover.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn prepare(&self, action: &str, board: Option<&str>) -> Value {
        let state = self.state();
        let response = super::super::tests::http(state.clone(), "POST", "/api/board-recovery/prepare", Some("operator"), json!({"action":action,"boards":if action=="reset_startup" {BOARDS.iter().map(|b|b.sender_id()).collect::<Vec<_>>()}else{vec![]},"board":board,"mode":null,"backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
        let status = response.status();
        let value = body(response).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        value
    }
    async fn confirm(&self, ticket: &Value) -> Response {
        super::super::tests::http(self.state(), "POST", "/api/board-recovery/confirm", Some("operator"), json!({"ticket":ticket["ticket"],"backend_instance":ticket["backend_instance"],"principal_context":ticket["principal_context"],"reset_epoch":ticket["reset_epoch"],"confirmation":ticket["confirmation"]})).await
    }
    async fn terminal(&self) -> Value {
        let terminal = tokio::time::timeout(QUERY_TTL + Duration::from_secs(8), async {
            loop {
                assert!(
                    !self.pump.is_finished() && !self.receiver.is_finished(),
                    "actual wire/receiver must be alive"
                );
                if let Some(op) = self.http.state.board_recovery.coordinator.operation()
                    && op["completed"] == true
                {
                    return op;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        if terminal.is_err() {
            // Failure-only RAM observation after the ORIGINAL deadline.
            // No SDK, clock provider, QUERY, retry or authority mutation.
            let control = match self.http.state.board_recovery.coordinator.0.try_lock() {
                Ok(control) => json!({
                    "operation":control.operation.as_ref().map(|operation|json!({
                        "phase":operation.get("phase"),
                        "completed":operation.get("completed"),
                        "success":operation.get("success"),
                        "selected_proof_count":operation.get("selected_proof_count"),
                        "reset_applied_state":operation.get("reset_applied_state"),
                    })),
                    "expected":BOARDS.iter().zip(control.expected).filter_map(|(board,nonce)|nonce.map(|nonce|json!({"board":board.sender_id(),"nonce":nonce}))).collect::<Vec<_>>(),
                    "task_finished":control.task.as_ref().map(JoinHandle::is_finished),
                    "inbox_len":control.inbox.iter().map(VecDeque::len).sum::<usize>(),
                    "shutdown_closed":control.shutdown_closed,
                    "shutdown_failure":control.shutdown_failure,
                }),
                Err(_) => json!({"snapshot_unavailable":"owner busy or poisoned"}),
            };
            let readbacks = match self.http.state.board_recovery.inner.try_lock() {
                Ok(inner) => json!({
                    "rejected_statuses":inner.rejected_statuses,
                    "last_rejection":inner.last_rejection,
                    "boards":BOARDS.iter().enumerate().map(|(i,board)|json!({
                        "board":board.sender_id(),
                        "readback":inner.values[i].as_ref().map(|v|format!("{:?}",v.value)),
                        "query_nonce":inner.queries[i].as_ref().map(|q|q.nonce),
                        "query_received":inner.queries[i].as_ref().map(|q|q.received),
                    })).collect::<Vec<_>>(),
                }),
                Err(_) => json!({"snapshot_unavailable":"owner busy or poisoned"}),
            };
            eprintln!(
                "ORIGINAL_TERMINAL_DEADLINE_FAILURE {}",
                json!({
                    "control":control,"readbacks":readbacks,
                    "pump_finished":self.pump.is_finished(),
                    "receiver_finished":self.receiver.is_finished(),
                })
            );
        }
        terminal.unwrap()
    }
}
