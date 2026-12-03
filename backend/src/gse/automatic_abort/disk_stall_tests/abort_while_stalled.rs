// The disk-stall rig and Aborts while saves stall.

const WAIT: Duration = Duration::from_secs(15);
fn elsewhere(name: &str) -> bool {
    crate::operator_queue::isolated_native_case(module_path!(), name)
}
/// The station with every board seen, armed, and one transport.
struct Rig {
    state: Arc<AppState>,
    router: Arc<Router>,
    path: std::path::PathBuf,
    /// Every frame as the transport gets it.
    wire: Receiver<(String, Vec<u8>)>,
    /// Every controller command and ABORT, in the order the station sent them
    /// (its own audit copies; the transport gets a command only once the one
    /// before it is acknowledged).
    sent: Arc<Mutex<Vec<(String, u8)>>>,
}
impl Rig {
    async fn new() -> Self {
        let state = crate::state::tests::test_app_state().await;
        // Mid-session: these cases exercise the Abort paths, not pressure trust.
        state.gse.overpressure.lock().trust_for_test();
        let observed = state.clone();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let audit = |observe: Option<Arc<AppState>>| {
            let (sent, waits) = (sent.clone(), state.clone());
            move |packet: &sedsnet::packet::Packet| {
                let kind = packet.data_type().as_str().to_string();
                if kind == "BATTERY_VOLTAGE" {
                    // What many handlers of received packets do.
                    drop(waits.gse.lock());
                }
                // An ABORT comes to both endpoints.
                if (kind == "ABORT") == observe.is_some() {
                    sent.lock()
                        .unwrap()
                        .push((kind, packet.payload().first().copied().unwrap_or(0) & 0x7f));
                }
                if let Some(state) = &observe {
                    crate::deferred_abort::observe(state, packet, automatic_generation(state));
                }
                Ok(())
            }
        };
        let router = Arc::new(Router::new(
            RouterConfig::new([
                EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint("ABORT"),
                    audit(Some(observed)),
                ),
                EndpointHandler::new_packet_handler(
                    crate::telemetry_schema::endpoint("GROUND_STATION"),
                    audit(None),
                ),
            ])
            .with_sender("GS"),
        ));
        let (frames, wire) = channel();
        let side = router.add_side_packed_with_options(
            "wire",
            move |bytes| {
                if let Ok(packet) = sedsnet::wire_format::unpack_packet(bytes) {
                    let _ = frames.send((
                        packet.data_type().as_str().to_string(),
                        packet.payload().to_vec(),
                    ));
                }
                Ok(())
            },
            RouterSideOptions {
                reliable_enabled: false,
                ..Default::default()
            },
        );
        let announce = sedsnet::discovery::build_discovery_announce(
            "WIRE",
            123,
            &["ABORT", "VALVE_BOARD", "ACTUATOR_BOARD"].map(crate::telemetry_schema::endpoint),
        )
        .unwrap();
        router
            .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
            .unwrap();
        drain(&router);
        let path = armed_fixture_for_test(&state, &router);
        operational::persist_diagnostic::take_saved(&path);
        Self {
            state,
            router,
            path,
            wire,
            sent,
        }
    }
    /// Wait for the next ABORT at the transport.
    fn abort(&self) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            match self
                .wire
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok((kind, payload)) if kind == "ABORT" => {
                    assert!(
                        payload.starts_with(b"SEDS_AUTO_ABORT_V1:"),
                        "an automatic ABORT"
                    );
                    return Ok(());
                }
                Ok(_) => {}
                Err(_) => {
                    return Err(format!(
                        "no ABORT left while the disk was stalled; sent: {:?}",
                        self.sent.lock().unwrap()
                    ));
                }
            }
        }
    }
    /// Every automatic ABORT the station sent.
    fn aborts_so_far(&self) -> usize {
        drain(&self.router);
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, _)| kind == "ABORT")
            .count()
    }
    fn saved(&self) -> Vec<(bool, bool)> {
        operational::persist_diagnostic::take_saved(&self.path)
    }
    fn on_disk(&self) -> bool {
        operational::Saved::load(&self.path)
            .unwrap()
            .automatic_abort_claimed
    }
    fn offline(&self, board: crate::types::Board) {
        let now = crate::telemetry_task::get_current_timestamp_ms();
        let mut boards = self.state.board_status.lock().unwrap();
        for (other, status) in boards.iter_mut() {
            let age = if *other == board { 13_000 } else { 0 };
            status.last_seen_ms = Some(now - age);
            status.last_seen_model_ms = None;
            status.last_seen_instant = Instant::now().checked_sub(Duration::from_millis(age));
        }
    }
    /// Another thread saves the qualification, holding the dispatch gate and
    /// the GSE lock, and is stopped by the disk. Its snapshot is older than
    /// any later claim.
    fn saving_elsewhere(&self, stall: &Stall) -> std::thread::JoinHandle<()> {
        let state = self.state.clone();
        let saving = std::thread::spawn(move || {
            with_command_gate(|| state.gse.lock().unwrap().operational.persist().unwrap());
        });
        assert!(stall.entered(), "the other save is stopped by the disk");
        saving
    }
    fn fire(&self) -> std::thread::JoinHandle<Result<(), String>> {
        let state = self.state.clone();
        crate::runtime_mode::spawn_thread("fire", move || commit_fire_intent(&state).map(drop))
            .unwrap()
    }
    /// What the shared path of every producer answers now.
    fn claim(&self) -> Decision {
        decide_automatic_abort(&self.state, automatic_generation(&self.state))
    }
    /// One producer's whole dispatch: claim, send, drop.
    fn send(&self) {
        let Decision::Claimed(claim) = self.claim() else {
            panic!("eligible")
        };
        send_claimed(
            &self.state,
            &self.router,
            &claim,
            "test",
            crate::abort_retirement::AbortCause::Unknown("test".into()),
        )
        .unwrap();
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
// ---- Every producer, with the dispatch gate and the GSE lock held by a save ----

/// Sending runs no received packet's handler: those wait for the GSE lock.
#[tokio::test]
async fn sending_an_abort_runs_no_received_packet() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("sending_an_abort_runs_no_received_packet") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    rig.router
        .rx_queue_from_side(
            sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "PB",
                crate::telemetry_task::get_current_timestamp_ms(),
                Arc::from(&12.0_f32.to_le_bytes()[..]),
            )
            .unwrap(),
            0,
        )
        .unwrap();
    let (done, sent) = channel();
    let (state, router) = (rig.state.clone(), rig.router.clone());
    let sending = crate::runtime_mode::spawn_thread("send", move || {
        let Decision::Claimed(claim) = decide_automatic_abort(&state, automatic_generation(&state))
        else {
            panic!("eligible")
        };
        let cause = crate::abort_retirement::AbortCause::Unknown("test".into());
        send_claimed(&state, &router, &claim, "test", cause).unwrap();
        drop(claim);
        done.send(()).unwrap();
    })
    .unwrap();
    let left = rig.abort();
    let returned = sent.recv_timeout(WAIT).is_ok();
    let stalled = !saving.is_finished();
    drop(stall);
    saving.join().unwrap();
    sending.join().unwrap();
    left.unwrap();
    assert!(returned && stalled);
    rig.state.gse.abort.settle();
}
/// The safety task's disconnect abort.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_abort_leaves_while_another_save_is_stalled() {
    crate::mode_suite!(Normal, Testing);
    if elsewhere("a_disconnect_abort_leaves_while_another_save_is_stalled") {
        return;
    }
    let rig = Rig::new().await;
    rig.state.set_local_flight_state(FlightState::PreFill);
    rig.offline(crate::types::Board::ActuatorBoard);
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    let (_stop, shutdown) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(crate::safety_task::safety_task(
        rig.state.clone(),
        rig.router.clone(),
        shutdown,
    ));
    let sent = tokio::task::block_in_place(|| rig.abort());
    let stalled = !saving.is_finished();
    let claimed_again = matches!(rig.claim(), Decision::Claimed(_));
    let in_flight = rig.state.gse.abort.in_flight();
    let latched = rig.state.abort_indicator_latched();
    let launch_refused = rig.state.gse.abort.admit_launch(true).is_none();
    let recorded_early = rig.saved();
    drop(stall);
    saving.join().unwrap();
    sent.unwrap();
    assert!(stalled, "the ABORT left before the disk answered");
    assert!(
        latched && in_flight && launch_refused && !claimed_again,
        "latched in RAM, sent once"
    );
    assert!(
        recorded_early.is_empty(),
        "nothing is on disk yet: {recorded_early:?}"
    );
    tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    rig.state.gse.abort.settle();
    // The other save was older than the claim, and the claim's is last.
    assert_eq!(rig.saved(), [(false, false), (true, false)]);
    assert!(rig.on_disk());
    assert_eq!(rig.aborts_so_far(), 1, "one ABORT");
    assert_eq!(
        rig.state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault
    );
}
/// The same with the disk stopping the abort's own record, and the reporting
/// loop held up too (the log, the layout file, a policy refresh).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_abort_leaves_while_its_own_record_is_stalled() {
    crate::mode_suite!(Normal, Testing);
    if elsewhere("a_disconnect_abort_leaves_while_its_own_record_is_stalled") {
        return;
    }
    let rig = Rig::new().await;
    rig.offline(crate::types::Board::ActuatorBoard);
    let stall = Stall::begin(Site::Qualification);
    let (_stop, shutdown) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(crate::safety_task::safety_task(
        rig.state.clone(),
        rig.router.clone(),
        shutdown,
    ));
    let sent = tokio::task::block_in_place(|| rig.abort());
    let recording = tokio::task::block_in_place(|| stall.entered());
    let in_flight = rig.state.gse.abort.in_flight();
    // Fire is refused while the claim is only in RAM: it waits for the record
    // that holds the GSE lock, and then for nothing.
    let fire = rig.fire();
    drop(stall);
    sent.unwrap();
    assert!(recording && in_flight, "the record was still being written");
    assert!(fire.join().unwrap().is_err());
    tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    rig.state.gse.abort.settle();
    assert_eq!(rig.saved(), [(true, false)], "recorded, and no Fire was");
}
/// A safety loop whose reporting is stopped before the abort is selected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_abort_does_not_wait_for_the_safety_loops_reports() {
    crate::mode_suite!(Normal, Testing);
    if elsewhere("a_disconnect_abort_does_not_wait_for_the_safety_loops_reports") {
        return;
    }
    let rig = Rig::new().await;
    rig.offline(crate::types::Board::GroundStation);
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    let mut reports = rig.state.board_status_tx.subscribe();
    let (_stop, shutdown) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(crate::safety_task::safety_task(
        rig.state.clone(),
        rig.router.clone(),
        shutdown,
    ));
    // The first report waits for the dispatch gate. The watch goes on: a
    // board that drops off afterwards is found and aborted on.
    tokio::task::block_in_place(|| {
        let deadline = Instant::now() + WAIT;
        while rig.state.gse.abort_watch_cycles_for_test() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    rig.offline(crate::types::Board::ActuatorBoard);
    let sent = tokio::task::block_in_place(|| rig.abort());
    let reported = reports.try_recv().is_ok();
    drop(stall);
    saving.join().unwrap();
    sent.unwrap();
    assert!(!reported, "the reporting was still waiting");
    tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    rig.state.gse.abort.settle();
    assert!(rig.on_disk());
}
fn tank_pressure(psi: f32) -> sedsnet::packet::Packet {
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "VB",
        crate::telemetry_task::get_current_timestamp_ms(),
        Arc::from(psi.to_le_bytes().to_vec().into_boxed_slice()),
    )
    .unwrap()
}
/// Overpressure: detection, relief, the main-valve window and the Abort, from
/// readings the telemetry worker never gets to.
async fn overpressure_abort(site: Site) {
    let rig = Rig::new().await;
    rig.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .overpressure_pilot_ms = 500;
    overpressure::watch::spawn(rig.state.clone()).unwrap();
    let stall = Stall::begin(site);
    let saving = (site == Site::Qualification).then(|| rig.saving_elsewhere(&stall));
    let feeding = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let feeder = {
        let (state, feeding) = (rig.state.clone(), feeding.clone());
        std::thread::spawn(move || {
            while feeding.load(std::sync::atomic::Ordering::Acquire) {
                overpressure::watch::receive(&state, &tank_pressure(960.0));
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let sent = tokio::task::block_in_place(|| rig.abort());
    feeding.store(false, std::sync::atomic::Ordering::Release);
    feeder.join().unwrap();
    let stalled = saving.as_ref().is_none_or(|saving| !saving.is_finished());
    let latched = rig.state.abort_indicator_latched();
    let launch_refused = rig.state.gse.abort.admit_launch(true).is_none();
    drop(stall);
    if let Some(saving) = saving {
        saving.join().unwrap();
    }
    sent.unwrap();
    assert!(stalled && latched && launch_refused);
    let before = rig.sent.lock().unwrap().clone();
    let at = |kind: &str, byte: u8| {
        before
            .iter()
            .position(|sent| sent.0 == kind && sent.1 == byte)
    };
    let order = [
        at("ACTUATOR_COMMAND", 13), // Nitrous close
        at("ACTUATOR_COMMAND", 12), // Nitrogen close
        at("VALVE_COMMAND", 2),     // Dump open
        at("VALVE_COMMAND", 1),     // Vent open
        at("VALVE_COMMAND", 0),     // Pilot open
        at("VALVE_COMMAND", 3),     // Pilot close
        before.iter().position(|sent| sent.0 == "ABORT"),
    ];
    assert!(
        order.iter().all(Option::is_some) && order.is_sorted(),
        "{order:?} in {before:?}"
    );
    assert!(
        at("ACTUATOR_COMMAND", 16).is_some(),
        "Actuator Board abort: {before:?}"
    );
    rig.state.gse.abort.settle();
    assert!(rig.on_disk());
    assert_eq!(rig.aborts_so_far(), 1, "one ABORT");
    // The runtime is told afterwards.
    let deadline = Instant::now() + WAIT;
    while rig.state.gse.lock().unwrap().engine.status.phase != Phase::Fault
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        rig.state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault
    );
    rig.state.request_shutdown();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overpressure_abort_leaves_while_another_save_is_stalled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_overpressure_abort_leaves_while_another_save_is_stalled") {
        return;
    }
    overpressure_abort(Site::Qualification).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abort_leaves_while_its_own_record_is_stalled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("an_abort_leaves_while_its_own_record_is_stalled") {
        return;
    }
    let rig = Rig::new().await;
    let stall = Stall::begin(Site::Qualification);
    rig.send();
    let sent = rig.abort();
    let recording = stall.entered();
    drop(stall);
    sent.unwrap();
    assert!(recording);
    rig.state.gse.abort.settle();
    assert!(rig.on_disk());
}
/// HITL raises it too (and records none).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hitl_overpressure_abort_leaves_while_the_runtime_is_held() {
    crate::mode_suite!(Hitl);
    if elsewhere("a_hitl_overpressure_abort_leaves_while_the_runtime_is_held") {
        return;
    }
    let rig = Rig::new().await;
    rig.state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .overpressure_pilot_ms = 500;
    overpressure::watch::spawn(rig.state.clone()).unwrap();
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    let sent = tokio::task::block_in_place(|| {
        let deadline = Instant::now() + WAIT;
        loop {
            overpressure::watch::receive(&rig.state, &tank_pressure(960.0));
            match rig.wire.recv_timeout(Duration::from_millis(20)) {
                Ok((kind, _)) if kind == "ABORT" => break true,
                _ if Instant::now() > deadline => break false,
                _ => {}
            }
        }
    });
    let stalled = !saving.is_finished();
    drop(stall);
    saving.join().unwrap();
    assert!(sent && stalled);
    assert!(
        !rig.state
            .gse
            .lock()
            .unwrap()
            .operational
            .saved
            .automatic_abort_claimed
    );
    rig.state.request_shutdown();
}
/// An AutomaticAbort intent in the command queue (nothing sends one today).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_automatic_abort_leaves_while_another_save_is_stalled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_queued_automatic_abort_leaves_while_another_save_is_stalled") {
        return;
    }
    let mut rig = Rig::new().await;
    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    let (_db_tx, db_rx) = tokio::sync::mpsc::channel(8);
    commands
        .try_send(TelemetryCommand::AutomaticAbort {
            generation: automatic_generation(&rig.state),
        })
        .unwrap();
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        rig.state.clone(),
        rig.router.clone(),
        vec![],
        receiver,
        db_rx,
        rig.state.shutdown_subscribe(),
    ));
    let sent = tokio::task::block_in_place(|| rig.abort());
    let stalled = !saving.is_finished();
    drop(stall);
    saving.join().unwrap();
    rig.state.request_shutdown();
    tokio::time::timeout(WAIT, worker).await.unwrap().unwrap();
    sent.unwrap();
    assert!(stalled);
    rig.state.gse.abort.settle();
    assert_eq!(rig.saved().last(), Some(&(true, false)));
    rig.wire = channel().1;
}
/// A board's own automatic ABORT latches the station.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_boards_automatic_abort_latches_while_another_save_is_stalled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if elsewhere("a_boards_automatic_abort_latches_while_another_save_is_stalled") {
        return;
    }
    let rig = Rig::new().await;
    let (_observer, _drain) = crate::deferred_abort::spawn(rig.state.clone());
    let stall = Stall::begin(Site::Qualification);
    let saving = rig.saving_elsewhere(&stall);
    crate::deferred_abort::observe(
        &rig.state,
        &board_abort("VB"),
        automatic_generation(&rig.state),
    );
    let latched = until(|| rig.state.abort_indicator_latched()).await;
    let stalled = !saving.is_finished();
    drop(stall);
    saving.join().unwrap();
    assert!(latched && stalled);
}
fn board_abort(sender: &str) -> sedsnet::packet::Packet {
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("ABORT"),
        &[crate::telemetry_schema::endpoint("ABORT")],
        sender,
        crate::telemetry_task::get_current_timestamp_ms(),
        Arc::from(&b"SEDS_AUTO_ABORT_V1:board"[..]),
    )
    .unwrap()
}
async fn until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    true
}
