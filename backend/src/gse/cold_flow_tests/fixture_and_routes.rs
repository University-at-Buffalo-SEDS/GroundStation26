// The cold-flow fixture and its HTTP routes.

struct Fixture {
    _recording: crate::telemetry_task::recording_owner::TestOwner,
    _root: crate::recording_export::tests::TestDirectory,
    state: Arc<AppState>,
    sent: super::super::tests::TestCommands,
    peer: Arc<sedsnet::router::Router>,
    users: std::path::PathBuf,
    actual: [bool; 5],
    cursor: usize,
    packets: Arc<std::sync::Mutex<Vec<sedsnet::packet::Packet>>>,
}
impl Fixture {
    async fn new() -> Self {
        Self::configured(false).await
    }
    async fn configured(controlled_core: bool) -> Self {
        let root = crate::recording_export::tests::TestDirectory::new();
        unsafe {
            std::env::set_var("GS_NETWORK_VARIABLE_CACHE", root.0.join("vars.json"));
            std::env::set_var("GS_CHECKLISTS_FILE", root.0.join("checklists.json"));
            std::env::set_var("GS_GSE_CONFIG", root.0.join("gse.json"));
        }
        let (mut state, sent, mut peer) = super::super::tests::button_test_state().await;
        let packets = Arc::new(std::sync::Mutex::new(Vec::new()));
        if controlled_core {
            let owner = Arc::as_ptr(&state) as usize;
            let handlers = [
                ("VALVE_BOARD", "VALVE_COMMAND"),
                ("ACTUATOR_BOARD", "ACTUATOR_COMMAND"),
            ]
            .map(|(endpoint, kind)| {
                let sent = sent.clone();
                let packets = packets.clone();
                sedsnet::router::EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint(endpoint),
                    move |packet| {
                        if packet.data_type() != crate::telemetry_schema::data_type(kind) {
                            return Ok(());
                        }
                        sent.lock()
                            .unwrap()
                            .push((kind.into(), packet.payload().to_vec()));
                        packets.lock().unwrap().push(packet.clone());
                        Ok(())
                    },
                )
            });
            peer = Arc::new(sedsnet::router::Router::new(
                sedsnet::router::RouterConfig::new(handlers).with_sender("GSE_TEST"),
            ));
            let router = Arc::new(sedsnet::router::Router::new_with_clock(
                sedsnet::router::RouterConfig::new([]).with_sender("GS"),
                Box::new(move || {
                    super::super::nonwaiting_admission_tests::clock_pause(owner);
                    1000
                }),
            ));
            crate::telemetry_task::refresh_host_network_time(
                &router,
                crate::telemetry_task::get_current_timestamp_ms(),
            );
            let ingress = Arc::new(std::sync::OnceLock::new());
            let peer_ingress = ingress.clone();
            let weak = Arc::downgrade(&router);
            let options = sedsnet::router::RouterSideOptions {
                reliable_enabled: false,
                link_local_enabled: true,
                ..Default::default()
            }
            .with_small_packet_transport(128);
            let peer_side = peer.add_side_packed_with_options(
                "test_ground",
                move |bytes| {
                    weak.upgrade()
                        .unwrap()
                        .rx_packed_from_side(bytes, *peer_ingress.get().unwrap())
                },
                options.clone(),
            );
            let receiver = peer.clone();
            let side = router.add_side_packed_with_options(
                "test_fill",
                move |bytes| receiver.rx_packed_from_side(bytes, peer_side),
                options,
            );
            ingress.set(side).unwrap();
            peer.announce_discovery().unwrap();
            peer.process_all_queues_with_timeout(0).unwrap();
            let state_mut = Arc::get_mut(&mut state).unwrap();
            state_mut.topology_router = Arc::new(std::sync::OnceLock::new());
            assert!(state_mut.topology_router.set(router).is_ok());
        }
        let users = root.0.join("users.json");
        write_users(&users, false);
        Arc::get_mut(&mut state).unwrap().auth =
            Arc::new(crate::auth::AuthManager::new(users.clone()));
        crate::ensure_auth_sessions_table(&state.auth_db)
            .await
            .unwrap();
        for (user, token) in [
            ("cold-origin", "cold-origin-token"),
            ("cold-other", "cold-other-token"),
        ] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,0,9999999999999)").bind(crate::auth::session_row_key(&token)).bind(user).execute(&state.auth_db).await.unwrap();
        }
        let recording = crate::telemetry_task::recording_owner::TestOwner::start(
            &mut state,
            &root.0.join("recordings"),
        );
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        state.set_action_policy(policy);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(100);
            rt.engine.config.cold_flow_target_psi = Some(100.);
            rt.engine.config.nitrogen_target_psi = 120.0; // Preserve this low-pressure test fixture.
            rt.engine.config.pressure_ceiling_psi = Some(200.);
            rt.engine.config.maximum_zero_offset_psi = Some(8.);
            rt.observe_pressure(Some(0.));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            if !crate::runtime_mode::is_hitl() {
                rt.operational.startup_configured = true;
                rt.operational.topology_stable = true;
            }
        }
        Self {
            _recording: recording,
            _root: root,
            state,
            sent,
            peer,
            users,
            actual: CLOSED,
            cursor: 0,
            packets,
        }
    }
    async fn call(
        &self,
        path: &str,
        body: serde_json::Value,
        token: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let router = crate::gse::routes().with_state(self.state.clone());
        let mut request = HttpRequest::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = router
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let code = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            code,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| serde_json::json!({"detail":String::from_utf8_lossy(&bytes)})),
        )
    }
    async fn start(&self) -> RunKey {
        let (code, value) = self
            .call(
                "/api/gse/cold-flow/start",
                serde_json::json!({}),
                Some("cold-origin-token"),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "{value}");
        serde_json::from_value(value["key"].clone()).unwrap()
    }
    fn phase(&self) -> ColdPhase {
        self.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .controller
            .observation()
            .phase
    }
    fn pump(&mut self) {
        super::super::tests::pump_test_link(&self.state, &self.peer);
        let sent = self.sent.lock().unwrap();
        for (kind, bytes) in &sent[self.cursor..] {
            assert!(kind == "VALVE_COMMAND" || kind == "ACTUATOR_COMMAND");
            assert_eq!(bytes.len(), 1);
            assert_ne!(bytes[0] & 0x80, 0);
            let code = bytes[0] & 0x7f;
            let (index, on) = match (kind.as_str(), code) {
                ("VALVE_COMMAND", 0) => (0, true),
                ("VALVE_COMMAND", 1) => (1, true),
                ("VALVE_COMMAND", 2) => (2, true),
                ("VALVE_COMMAND", 3) => (0, false),
                ("VALVE_COMMAND", 4) => (1, false),
                ("VALVE_COMMAND", 5) => (2, false),
                ("ACTUATOR_COMMAND", 9) => (3, true),
                ("ACTUATOR_COMMAND", 10) => (4, true),
                ("ACTUATOR_COMMAND", 12) => (3, false),
                ("ACTUATOR_COMMAND", 13) => (4, false),
                _ => panic!("unexpected cold-flow packet {kind} {code}"),
            };
            self.actual[index] = on;
        }
        self.cursor = sent.len();
    }
    fn step(&mut self, pressure: f32) {
        self.pump();
        {
            let mut rt = self.state.gse.lock().unwrap();
            let now = rt.test_now_ms.unwrap() + 10;
            rt.test_now_ms = Some(now);
            rt.observe_pressure(Some(pressure));
            for (i, key) in KEYS.into_iter().enumerate() {
                rt.observe_valve(key, self.actual[i]);
            }
        }
        crate::gse::tick(&self.state, true);
    }
    fn until(&mut self, phase: ColdPhase, pressure: f32) {
        for _ in 0..100 {
            if self.phase() == phase
                && self
                    .state
                    .gse
                    .lock()
                    .unwrap()
                    .cold_flow
                    .as_ref()
                    .unwrap()
                    .controller
                    .observation()
                    .waiting
                    .is_none()
            {
                return;
            }
            self.step(pressure);
        }
        panic!("wanted {phase:?}, got {:?}", self.phase());
    }
    fn hold(&mut self) {
        self.until(ColdPhase::Pressurizing, 0.);
        self.step(100.);
        self.until(ColdPhase::AwaitingRelease, 100.);
    }
    async fn edge(&self, intent: PanelIntent) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        crate::gpio_panel::queue_cold_flow_panel_edge(&tx, intent).unwrap();
        let TelemetryCommand::ColdFlowPanelRelease {
            key,
            generation,
            awaiting_at_edge,
        } = rx.recv().await.unwrap()
        else {
            panic!("physical cold edge became a normal Launch")
        };
        dispatch_panel(
            &self.state,
            PanelIntent {
                key,
                generation,
                awaiting_at_edge,
            },
        )
        .await;
    }
}
fn write_users(path: &std::path::Path, disabled: bool) {
    std::fs::write(path,serde_json::json!({"version":1,"anonymous":{"view_data":true,"send_commands":false},"users":[{"username":"cold-origin","roles":["admin"],"disabled":disabled,"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}},{"username":"cold-other","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}}]}).to_string()).unwrap();
}
#[tokio::test]
async fn actual_cold_flow_routes_physical_edge_auth_cancel_and_no_launch_clock() {
    const NAME: &str = "gse::cold_flow::tests::actual_cold_flow_routes_physical_edge_auth_cancel_and_no_launch_clock";
    const CHILD: &str = "GS_COLD_FLOW_FIXTURE_CHILD";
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
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("owned cold-flow native fixture exceeded30s");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for line in text.lines() {
            if let Some(n) = line.find("COLD_FLOW_CONTROL ") {
                println!("{}", &line[n..]);
            }
        }
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"));
        return;
    }
    // Real SDK packet path: N2 pressurize, isolated operator hold, edge-bound PILOT.
    let mut f = Fixture::new().await;
    let sent_before = f.sent.lock().unwrap().len();
    let current = serde_json::to_value(status(&f.state)).unwrap();
    assert_eq!(current["start_available"], true);
    assert_eq!(current["valid_for_ms"], 2000);
    assert_eq!(
        current["backend_instance"],
        f.state.sequence_progress.backend_instance()
    );
    assert_eq!(
        current["reset_epoch"],
        format!("{:016x}", automatic_generation(&f.state))
    );
    f.state.gse.lock().unwrap().test_now_ms = Some(1600);
    assert_eq!(
        serde_json::to_value(status(&f.state)).unwrap()["valid_for_ms"],
        500,
        "status cannot renew the pressure producer receipt"
    );
    f.state.gse.lock().unwrap().test_now_ms = Some(2101);
    let expired = serde_json::to_value(status(&f.state)).unwrap();
    assert_eq!(expired["valid_for_ms"], 0);
    assert_eq!(expired["start_available"], false);
    assert_eq!(
        f.sent.lock().unwrap().len(),
        sent_before,
        "status/lease reads never emit valve effects"
    );
    f.state.gse.lock().unwrap().test_now_ms = Some(100);
    assert!(panel_edge(&f.state, automatic_generation(&f.state)).is_none());
    assert!(matches!(
        f.call("/api/gse/cold-flow/start", serde_json::json!({}), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    f.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .cold_flow_target_psi = None;
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/start",
            serde_json::json!({}),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    f.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .cold_flow_target_psi = Some(100.);
    let config = f.state.gse.lock().unwrap().engine.config.clone();
    let old_nitrogen = config.nitrogen_target_psi;
    assert_eq!(
        f.call(
            "/api/gse/config",
            serde_json::to_value(&config).unwrap(),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    let saved: Config =
        serde_json::from_slice(&std::fs::read(super::super::config_path()).unwrap()).unwrap();
    assert_eq!(saved.cold_flow_target_psi, Some(100.));
    assert_eq!(saved.nitrogen_target_psi, old_nitrogen);
    f.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .cold_flow_target_psi = None;
    crate::gse::initialize(&f.state);
    assert_eq!(
        f.state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .cold_flow_target_psi,
        Some(100.)
    );
    if !crate::runtime_mode::is_hitl() {
        let mut rt = f.state.gse.lock().unwrap();
        rt.operational.startup_configured = true;
        rt.operational.topology_stable = true;
    }
    // Actual save route: only the inert preference may retain current evidence.
    let base_config = f.state.gse.lock().unwrap().engine.config.clone();
    let install_evidence = || {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.config = base_config.clone();
        let cap = gse_sequence::turbocharge::Capture {
            value: 100.,
            at_ms: 10,
        };
        rt.turbo_evidence = Some(gse_sequence::turbocharge::Evidence {
            context: super::turbocharge::fixture_context(&f.state, &rt),
            nitrous_target_mass_kg: 1.,
            pressure_deadband_psi: 12.,
            pressure_target_psi: 100.,
            max_added_nitrogen_mass_kg: 0.5,
            before_mass: cap,
            before_pressure: cap,
            reached_pressure: cap,
            after_mass: cap,
            after_pressure: cap,
            added_mass_kg: 0.,
            completed_at_ms: 10,
            mass_samples: 10,
            closed_valves_at_ms: [10; 5],
        });
        assert!(rt.turbo_evidence.as_ref().unwrap().valid());
    };
    install_evidence();
    let mut inert = base_config.clone();
    inert.cold_flow_target_psi = Some(95.);
    assert_eq!(
        f.call(
            "/api/gse/config",
            serde_json::to_value(&inert).unwrap(),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(f.state.gse.lock().unwrap().turbo_evidence.is_some());
    type ConfigMutation = (&'static str, fn(&mut Config));
    let mutations: [ConfigMutation; 13] = [
        ("nitrogen_target", |c| c.nitrogen_target_psi += 1.),
        ("nitrogen_steps", |c| {
            c.nitrogen_steps = vec![gse_sequence::NitrogenStep {
                target_psi: 35.,
                settle_ms: 4000,
                hold_ms: 5000,
            }]
        }),
        ("fill_overfill", |c| c.fill_overfill_kg = 0.06),
        ("fill_tolerance", |c| c.fill_tolerance_kg = 0.06),
        ("fill_settle", |c| c.fill_settle_ms = 4000),
        ("launch_mass_min", |c| c.launch_mass_min_kg = 3.5),
        ("launch_mass_max", |c| c.launch_mass_max_kg = 9.5),
        ("turbo_mass", |c| {
            c.turbocharge_max_added_mass_kg = Some(0.3)
        }),
        ("pressure_step", |c| c.pressure_step_psi += 1.),
        ("pressure_ceiling", |c| c.pressure_ceiling_psi = Some(250.)),
        ("maximum_zero", |c| c.maximum_zero_offset_psi = Some(9.)),
        ("dry_consent", |c| c.dry_self_test_confirmed = false),
        ("grouped_panel", |c| c.grouped_panel = !c.grouped_panel),
    ];
    for (name, mutate) in mutations {
        install_evidence();
        // Exercise consent revocation, never grant through the bulk endpoint.
        if name == "dry_consent" {
            f.state
                .gse
                .lock()
                .unwrap()
                .engine
                .config
                .dry_self_test_confirmed = true;
        }
        let mut changed = f.state.gse.lock().unwrap().engine.config.clone();
        changed.cold_flow_target_psi = Some(95.);
        mutate(&mut changed);
        assert_eq!(
            f.call(
                "/api/gse/config",
                serde_json::to_value(&changed).unwrap(),
                Some("cold-origin-token")
            )
            .await
            .0,
            StatusCode::OK,
            "{name}"
        );
        assert!(
            f.state.gse.lock().unwrap().turbo_evidence.is_none(),
            "{name}"
        );
        println!("COLD_FLOW_CONTROL prior_config_field={name} evidence=CLEARED");
    }
    for (name, mutate) in [
        (
            "pressure_capture_epoch",
            (|rt: &mut Runtime| rt.valve_pressure_epoch += 1) as fn(&mut Runtime),
        ),
        ("mass_capture_epoch", |rt: &mut Runtime| {
            rt.mass_source_epoch += 1
        }),
    ] {
        install_evidence();
        mutate(&mut f.state.gse.lock().unwrap());
        assert_eq!(
            f.call(
                "/api/gse/config",
                serde_json::to_value(&inert).unwrap(),
                Some("cold-origin-token")
            )
            .await
            .0,
            StatusCode::OK
        );
        assert!(
            f.state.gse.lock().unwrap().turbo_evidence.is_none(),
            "{name}"
        );
        println!("COLD_FLOW_CONTROL changed_context={name} evidence=CLEARED");
    }
    for name in ["fill_targets", "thermal_calibration"] {
        install_evidence();
        if name == "fill_targets" {
            f.state.fill_targets.lock().unwrap().nitrous.target_mass_kg += 1.;
        } else {
            f.state.loadcell_calibration.lock().unwrap().thermal.insert(
                "KG50".into(),
                crate::loadcell::ThermalCalibration {
                    reference_c: 20.,
                    raw_per_c: 0.01,
                    points: vec![],
                    fitted_mcp_vref_v: None,
                },
            );
        }
        assert_eq!(
            f.call(
                "/api/gse/config",
                serde_json::to_value(&inert).unwrap(),
                Some("cold-origin-token")
            )
            .await
            .0,
            StatusCode::OK
        );
        assert!(
            f.state.gse.lock().unwrap().turbo_evidence.is_none(),
            "{name}"
        );
        println!("COLD_FLOW_CONTROL changed_context={name} evidence=CLEARED");
    }
    f.state.gse.lock().unwrap().engine.config = base_config.clone();
    let clock = f.state.launch_clock_snapshot();
    let flight = f.state.local_flight_state_snapshot();
    let key = f.start().await;
    let mut retarget = base_config;
    retarget.cold_flow_target_psi = Some(95.);
    assert_eq!(
        f.call(
            "/api/gse/config",
            serde_json::to_value(&retarget).unwrap(),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .cold_flow_target_psi,
        Some(100.)
    );
    assert!(!f.state.gse.lock().unwrap().calibration_import_allowed());
    assert_eq!(
        f.call(
            "/api/gse/qualification/reset",
            serde_json::json!({}),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let early = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    assert!(!early.awaiting_at_edge);
    f.hold();
    let envelope = f.state.sequence_progress.lock().unwrap().envelope(
        automatic_generation(&f.state),
        crate::sequence_progress_service::now_ms(),
    );
    let active = envelope
        .active
        .iter()
        .find(|s| s.key == key)
        .expect("authoritative current cold run");
    assert_eq!(active.kind, Kind::ColdFlow);
    assert!(active.cold_flow_release_allowed);
    assert!(active.cancel_allowed);
    assert!(
        active
            .steps
            .iter()
            .flat_map(|s| s.watch.iter())
            .any(|w| w.unit.as_deref() == Some("psi"))
    );
    f.edge(early).await;
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    assert_eq!(f.actual, CLOSED);
    assert!(!crate::gse::pilot_report_can_advance_launch_clock(&f.state));
    let mut blocked = vec![TelemetryCommand::Launch];
    if crate::runtime_mode::is_hitl_or_test_fire() {
        blocked.push(TelemetryCommand::GroundStationLaunch);
    }
    if crate::runtime_mode::is_hitl() {
        blocked.push(TelemetryCommand::IgniterSequence);
    }
    for cmd in blocked {
        assert_eq!(crate::gse::command_allowed(&f.state, &cmd), Some(false));
        assert!(crate::gse::handle_command(&f.state, &cmd));
    }
    let ticket = LaunchAdmission::capture(&f.state);
    // Isolate the existing dispatch-layer ColdFlow exclusion; mandatory
    // ignition-pair admission is exercised through actual SDK peers separately.
    assert_eq!(
        with_launch_admission(&f.state, ticket, false, || panic!(
            "rocket Launch admitted during cold flow"
        ))
        .unwrap_err(),
        "Rocket Launch is inhibited while cold flow owns the valves"
    );
    let ready = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    assert!(ready.awaiting_at_edge);
    f.edge(ready.clone()).await;
    f.until(ColdPhase::Flowing, 100.);
    let before = f.sent.lock().unwrap().len();
    f.edge(ready).await;
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), before);
    assert!(f.actual[0]);
    assert!(!f.actual[3] && !f.actual[4]);
    assert_eq!(f.state.launch_clock_snapshot(), clock);
    assert_eq!(f.state.local_flight_state_snapshot(), flight);
    // Actual source ingress must not turn either Sequence or PILOT reports into a clock.
    for (command, nonce) in [
        (ValveBoardCommands::Sequence as u8, 300),
        (ValveBoardCommands::PilotOpen as u8, 301),
    ] {
        let packet = sedsnet::packet::Packet::new_with_nonce(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "VB",
            crate::telemetry_task::get_current_timestamp_ms(),
            nonce,
            Arc::from([command, 1]),
        )
        .unwrap();
        crate::telemetry_task::apply_umbilical_status_at_ingress(&f.state, &packet);
        assert_eq!(f.state.launch_clock_snapshot(), clock);
        assert_eq!(f.state.local_flight_state_snapshot(), flight);
    }
    println!(
        "COLD_FLOW_CONTROL actual_sdk_flow=PASS physical_edge_current_run=PASS no_igniter_fc_launch_or_clock=PASS"
    );
    // Cancel by another authorized operator, with N2 report missing: all three
    // closes are issued, but no new dump/vent open or false completion.
    write_users(&f.users, true);
    let before = f.sent.lock().unwrap().len();
    assert_eq!(
        f.call(
            "/api/gse/sequences/cancel",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    f.pump();
    let tail = f.sent.lock().unwrap()[before..].to_vec();
    for (kind, code) in [
        ("ACTUATOR_COMMAND", 12),
        ("ACTUATOR_COMMAND", 13),
        ("VALVE_COMMAND", 3),
    ] {
        assert!(tail.iter().any(|(k, p)| k == kind && (p[0] & 0x7f) == code));
    }
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.test_now_ms = Some(rt.test_now_ms.unwrap() + 10);
        rt.valves[3] = None;
        rt.observe_valve(KEYS[4], false);
        rt.observe_valve(KEYS[0], false);
        rt.observe_pressure(Some(100.));
    }
    crate::gse::tick(&f.state, true);
    f.pump();
    assert_eq!(f.phase(), ColdPhase::CancelClosing);
    assert!(
        !f.sent.lock().unwrap()[before..]
            .iter()
            .any(|(k, p)| k == "VALVE_COMMAND" && matches!(p[0] & 0x7f, 1 | 2))
    );
    f.until(ColdPhase::Cancelled, 100.);
    let result = f
        .state
        .sequence_progress
        .lock()
        .unwrap()
        .result(&key)
        .unwrap();
    assert_eq!(result.outcome, crate::sequence_progress::Outcome::Cancelled);
    assert!(result.notification_id.is_some());
    assert_eq!(f.actual, RELIEVED);
    assert_eq!(f.state.local_flight_state_snapshot(), flight);
    println!(
        "COLD_FLOW_CONTROL revoked_origin_other_actor_cancel=PASS missing_n2_still_closes_other_outputs=PASS no_relief_until_fresh_proof=PASS"
    );
    // Revoke/expire origin AFTER physical edge capture: refusal has no normal Launch fallback.
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let edge = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    let before = f.sent.lock().unwrap().len();
    write_users(&f.users, true);
    f.edge(edge.clone()).await;
    f.pump();
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    assert_eq!(f.sent.lock().unwrap().len(), before);
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/release",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    f.until(ColdPhase::Flowing, 100.);
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/release",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/cancel",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    f.until(ColdPhase::Cancelled, 100.);
    f.state.clear_runtime_data_for_sim_reset();
    f.edge(edge).await;
    f.pump();
    assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
    println!(
        "COLD_FLOW_CONTROL revoked_edge_no_fallback=PASS current_modal_actor_release=PASS duplicate_release=REFUSED stale_reset_edge=REFUSED"
    );
    // Logout/expiry before the request's authorization refuses the captured edge.
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let edge = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    let before = f.sent.lock().unwrap().len();
    f.state
        .auth
        .logout(&f.state.auth_db, "cold-origin-token")
        .await
        .unwrap();
    f.edge(edge).await;
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), before);
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/cancel",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::OK
    );
    f.until(ColdPhase::Cancelled, 100.);
    let mut f = Fixture::new().await;
    f.start().await;
    f.hold();
    let edge = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    let before = f.sent.lock().unwrap().len();
    sqlx::query("UPDATE auth_sessions SET expires_at_ms=1 WHERE token=?").bind(crate::auth::session_row_key("cold-origin-token"))
        .execute(&f.state.auth_db)
        .await
        .unwrap();
    f.edge(edge).await;
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), before);
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    println!(
        "COLD_FLOW_CONTROL logout_or_expiry_before_authorization=REFUSED other_operator_safe_cancel=PASS persisted_independent_target=PASS"
    );

    // Pending Manual Stop has its original owner and never becomes Cold Flow or Launch.
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let edge = panel_edge(&f.state, automatic_generation(&f.state)).unwrap();
    let before = f.sent.lock().unwrap().len();
    f.state.manual_abort_intent.request_untimed();
    f.edge(edge).await;
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), before);
    assert!(f.state.manual_abort_intent.pending_epoch().is_some());
    assert_eq!(
        f.call(
            "/api/gse/cold-flow/release",
            serde_json::to_value(&key).unwrap(),
            Some("cold-other-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // Original epoch is captured BEFORE the actual authentication DB await.
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let before = f.sent.lock().unwrap().len();
    let mut held = Vec::new();
    while let Ok(Ok(c)) = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        f.state.auth_db.acquire(),
    )
    .await
    {
        held.push(c);
    }
    assert!(!held.is_empty());
    let router = crate::gse::routes().with_state(f.state.clone());
    let request = HttpRequest::builder()
        .method("POST")
        .uri("/api/gse/cold-flow/release")
        .header("content-type", "application/json")
        .header("authorization", "Bearer cold-origin-token")
        .body(Body::from(serde_json::to_vec(&key).unwrap()))
        .unwrap();
    let mut waiting = Box::pin(router.oneshot(request));
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let original = automatic_generation(&f.state);
    super::super::reset_generation::invalidate_capture_epoch(&f.state, original).unwrap();
    drop(held);
    assert_eq!(waiting.await.unwrap().status(), StatusCode::CONFLICT);
    f.pump();
    assert_eq!(f.sent.lock().unwrap().len(), before);
    println!(
        "COLD_FLOW_CONTROL retained_manual_stop=PASS original_epoch_across_real_auth_await=REFUSED no_new_sdk_owner=PASS"
    );

    // Dedicated policy: unexpected nitrous parks/closes; pressure ceiling
    // requests cancellation without inventing an automatic Abort.
    let mut f = Fixture::new().await;
    f.start().await;
    f.until(ColdPhase::Pressurizing, 0.);
    f.actual[4] = true;
    {
        let mut rt = f.state.gse.lock().unwrap();
        let now = rt.test_now_ms.unwrap() + 1;
        rt.test_now_ms = Some(now);
        rt.observe_valve(KEYS[4], true);
    }
    crate::gse::report_safety(&f.state);
    assert_ne!(
        f.state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault
    );
    f.step(0.);
    assert_eq!(f.phase(), ColdPhase::PauseClosing);
    assert_eq!(
        f.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .controller
            .observation()
            .issue,
        Some(gse_sequence::cold_flow::Issue::UnexpectedNitrous)
    );
    assert!(
        !f.state
            .gse
            .lock()
            .unwrap()
            .cold_flow
            .as_ref()
            .unwrap()
            .controller
            .paused_ready()
    );
    assert_eq!(f.state.manual_abort_intent.epoch(), 0);
    let mut f = Fixture::new().await;
    f.start().await;
    f.until(ColdPhase::Pressurizing, 0.);
    f.step(200.);
    assert_eq!(f.phase(), ColdPhase::CancelClosing);
    f.until(ColdPhase::Cancelled, 200.);
    assert_eq!(f.state.manual_abort_intent.epoch(), 0);
    assert_eq!(f.state.local_flight_state_snapshot(), FlightState::Idle);
    println!(
        "COLD_FLOW_CONTROL unexpected_nitrous=ParkedUnverified pressure_ceiling=safe_cancel no_new_auto_abort=PASS"
    );
}
