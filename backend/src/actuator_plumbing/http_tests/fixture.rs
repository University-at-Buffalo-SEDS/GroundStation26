// Test hooks, held SDK cores and the HTTP fixture.

struct Hook {
    path: PathBuf,
    after: bool,
    pause: bool,
    entered: bool,
    release: bool,
    fail: bool,
}
static HOOK: OnceLock<(Mutex<Option<Hook>>, Condvar)> = OnceLock::new();
pub(super) static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
pub(super) fn save_hook(path: &Path, after: bool) -> Result<(), String> {
    let (lock, cv) = HOOK.get_or_init(|| (Mutex::new(None), Condvar::new()));
    let mut hook = lock.lock().unwrap();
    if !hook
        .as_ref()
        .is_some_and(|h| h.path == path && h.after == after)
    {
        return Ok(());
    }
    hook.as_mut().unwrap().entered = true;
    cv.notify_all();
    while hook.as_ref().is_some_and(|h| h.pause && !h.release) {
        let (next, timeout) = cv
            .wait_timeout(hook, std::time::Duration::from_secs(5))
            .unwrap();
        hook = next;
        if timeout.timed_out() {
            return Err("Test pause timed out safely".into());
        }
    }
    if hook.as_ref().unwrap().fail {
        Err("Injected persistence boundary failure".into())
    } else {
        Ok(())
    }
}
static MOTION_CUT: OnceLock<Mutex<Option<(PathBuf, u8)>>> = OnceLock::new();
pub(super) fn motion_fault_cut(path: &Path, stage: u8) -> Result<(), String> {
    if MOTION_CUT
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|(expected, at)| expected == path && *at == stage)
    {
        return Err(format!("Injected motion history prefix cut{stage}"));
    }
    Ok(())
}
struct Pause;
impl Pause {
    fn install(path: &Path, after: bool, pause: bool, fail: bool) -> Self {
        let (lock, _) = HOOK.get_or_init(|| (Mutex::new(None), Condvar::new()));
        *lock.lock().unwrap() = Some(Hook {
            path: path.into(),
            after,
            pause,
            entered: false,
            release: false,
            fail,
        });
        Self
    }
    async fn entered(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if HOOK
                    .get()
                    .unwrap()
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .entered
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("actual worker reached persistence hook");
    }
    fn release(&self) {
        let (lock, cv) = HOOK.get().unwrap();
        if let Some(h) = lock.lock().unwrap().as_mut() {
            h.release = true;
        }
        cv.notify_all();
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        self.release();
    }
}
/// One-shot pause right before a drive SET's SDK offer, for the held-core test.
struct DriveOfferGate {
    owner: usize,
    reached: std::sync::mpsc::Sender<()>,
    proceed: std::sync::mpsc::Receiver<()>,
}
static DRIVE_OFFER_GATE: Mutex<Option<DriveOfferGate>> = Mutex::new(None);
pub(super) fn before_drive_set_offer(state: &AppState) {
    let gate = {
        let mut slot = DRIVE_OFFER_GATE.lock().unwrap();
        if slot
            .as_ref()
            .is_none_or(|gate| gate.owner != state as *const AppState as usize)
        {
            return;
        }
        slot.take().unwrap()
    };
    gate.reached.send(()).unwrap();
    gate.proceed
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
}
/// Holds the fixture host's real SDK core on a named holder thread (through
/// the host clock's existing pause hook) until released.
pub(crate) struct HeldCore {
    pause: crate::gse::nonwaiting_admission_tests::Pause,
    holder: Option<std::thread::JoinHandle<sedsnet::TelemetryResult<()>>>,
}
pub(crate) fn hold_host_core(fixture: &Fixture) -> HeldCore {
    hold_core(&fixture.state, &fixture.host)
}
/// As [`hold_host_core`], from the station state and host router alone (so a
/// plain thread can take the hold).
fn hold_core(state: &Arc<AppState>, host: &Arc<Router>) -> HeldCore {
    let pause = crate::gse::nonwaiting_admission_tests::Pause::install(state);
    // A managed value nothing else in these fixtures publishes, so the seed
    // always reaches the SDK core (and its clock) instead of being dropped as stale.
    let seed = Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        100,
        Arc::from([0u8]),
    )
    .unwrap();
    let host_for_holder = host.clone();
    let holder = std::thread::Builder::new()
        .name("production-sdk-core-holder".into())
        .spawn(move || host_for_holder.seed_managed_variable(seed))
        .unwrap();
    pause
        .core_entered
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert!(
        matches!(
            host.try_has_pending_reliable_tx_type(crate::telemetry_schema::types::ABORT),
            Err(sedsnet::router::TryPendingTypeError::CoreBusy)
        ),
        "the real SDK core must be held"
    );
    HeldCore {
        pause,
        holder: Some(holder),
    }
}
impl HeldCore {
    /// Ends the hold from another thread after `delay`, as a router pass ends.
    pub(crate) fn release_after(self, delay: std::time::Duration) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            drop(self);
        })
    }
}
impl Drop for HeldCore {
    fn drop(&mut self) {
        self.pause.release_core();
        if let Some(holder) = self.holder.take() {
            let _ = holder.join();
        }
    }
}
pub(crate) struct Fixture {
    pub(crate) state: Arc<AppState>,
    root: PathBuf,
    pub(crate) host: Arc<Router>,
    board: Router,
    pub(crate) cmd_rx: Option<tokio::sync::mpsc::Receiver<crate::types::TelemetryCommand>>,
    db_rx: Option<tokio::sync::mpsc::Receiver<crate::DbQueueItem>>,
    clock: Arc<AtomicU64>,
    host_side: usize,
    board_side: usize,
    outgoing: Arc<Mutex<Vec<Vec<u8>>>>,
    incoming: Arc<Mutex<Vec<Vec<u8>>>>,
    requests: Arc<Mutex<Vec<Packet>>>,
    handled: usize,
    host_worker_running: bool,
    worker_wall: Arc<Mutex<Option<std::time::Instant>>>,
    pub(crate) mode: u8,
    pub(crate) result: u8,
    pub(crate) outputs: u32,
    board_state: FlightState,
    pub(crate) board_boot: u64,
    motion: Option<Vec<u8>>,
    /// The fake actuator's saved-selection identity (0: factory default).
    pub(crate) drive_id: u16,
    /// SETs the fake actuator applied.
    pub(crate) sets: u32,
    /// Frames from the station to the actuator are lost (no receipt).
    pub(crate) link_down: bool,
    /// Drive replies the fake actuator drops (handled, never sent back).
    pub(crate) drop_drive_replies: u32,
    /// Drive SETs the fake actuator receives but handles only on
    /// `release_held_sets`, as a late copy.
    pub(crate) hold_sets: bool,
    held_sets: Vec<Packet>,
    /// The fake actuator refuses a SET stamped at or before its saved
    /// selection's request time as stale (result 4), as the firmware does.
    drive_source: u64,
    /// Serve the station with its production router worker pass (which
    /// reports a retired Ordered stream) instead of a bare queue pass.
    pub(crate) worker: Option<crate::telemetry_task::RouterServiceForTest>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.request_shutdown();
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Fixture {
    pub(crate) async fn new() -> Self {
        Self::new_with_history(None).await
    }
    async fn new_with_history(raw: Option<&[u8]>) -> Self {
        let root =
            std::env::temp_dir().join(format!("plumbing-http-{:016x}", rand::random::<u64>()));
        fs::create_dir(&root).unwrap();
        if let Some(raw) = raw {
            let history = root.join("motion.json");
            fs::write(&history, raw).unwrap();
            fs::File::open(&history).unwrap().sync_all().unwrap();
            fs::File::open(&root).unwrap().sync_all().unwrap();
        }
        let auth = root.join("auth.json");
        fs::write(&auth,json!({"users":[
          {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":false}},
          {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}},
          {"username":"limited","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true},"command_access":{"allowed_commands":["Abort"]}}
        ]}).to_string()).unwrap();
        let mut state = crate::state::tests::test_app_state().await;
        // The held-authorization regression must own every pool connection;
        // normal SqlitePool defaults may grow during broad parallel tests.
        let auth_db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(16);
        let (db_tx, _db_rx) = tokio::sync::mpsc::channel(32);
        {
            let s = Arc::get_mut(&mut state).unwrap();
            s.cmd_tx = cmd_tx;
            s.db_queue_tx = db_tx;
            s.auth_db = auth_db;
            s.auth = Arc::new(crate::auth::AuthManager::new(auth));
            let plumbing = Arc::get_mut(&mut s.plumbing_drive).unwrap();
            plumbing.path = root.join("drive.json");
            plumbing.motion_journal = motion_journal::Journal::new(root.join("motion.json"));
        }
        state.set_local_flight_state(FlightState::Idle);
        crate::ensure_auth_sessions_table(&state.auth_db)
            .await
            .unwrap();
        for (user, commands) in [("viewer", 0), ("operator", 1), ("limited", 1)] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,?,0,9999999999999)").bind(user).bind(user).bind(commands).execute(&state.auth_db).await.unwrap();
        }
        let clock = Arc::new(AtomicU64::new(0));
        let worker_wall: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
        let host_wall = worker_wall.clone();
        let tick = clock.clone();
        let weak = Arc::downgrade(&state);
        let owner = Arc::as_ptr(&state) as usize;
        let host = Arc::new(Router::new_with_clock(
            RouterConfig::new([crate::ignition_pair::fixture::handler(
                &state,
                move |packet| {
                    let state = weak.upgrade().unwrap();
                    receive_status(&state, packet);
                    receive_motion_status(&state, packet);
                    crate::board_recovery::receive_status(&state, packet);
                    if packet.data_type() == crate::telemetry_schema::data_type("UMBILICAL_STATUS")
                    {
                        crate::telemetry_task::apply_umbilical_status_at_ingress(&state, packet);
                    }
                    Ok(())
                },
            )])
            .with_sender("GS"),
            Box::new(move || {
                crate::gse::nonwaiting_admission_tests::clock_pause(owner);
                let wall = host_wall.lock().unwrap();
                tick.load(Ordering::Relaxed).saturating_add(
                    wall.as_ref()
                        .map_or(0, |start| start.elapsed().as_millis() as u64),
                )
            }),
        ));
        host.try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_793_563_200_000,
        ))
        .unwrap();
        assert!(state.topology_router.set(host.clone()).is_ok());
        // A new router has published nothing, even at a freed router's address.
        crate::board_config_sync::forget_router_for_test(&host);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let tick = clock.clone();
        let board_wall = worker_wall.clone();
        let handlers = ["BOARD_RECOVERY_AB", "ACTUATOR_BOARD"].map(|name| {
            let captured = requests.clone();
            EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint(name),
                move |packet| {
                    captured.lock().unwrap().push(packet.clone());
                    Ok(())
                },
            )
        });
        let board = Router::new_with_clock(
            RouterConfig::new(handlers).with_sender("AB"),
            Box::new(move || {
                let wall = board_wall.lock().unwrap();
                tick.load(Ordering::Relaxed).saturating_add(
                    wall.as_ref()
                        .map_or(0, |start| start.elapsed().as_millis() as u64),
                )
            }),
        );
        let outgoing = Arc::new(Mutex::new(Vec::new()));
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
        let incoming = Arc::new(Mutex::new(Vec::new()));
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
            &sedsnet::discovery::build_discovery_announce(
                "AB",
                1,
                &[
                    crate::telemetry_schema::endpoint("BOARD_RECOVERY_AB"),
                    crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
                ],
            )
            .unwrap(),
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
        Self {
            state,
            root,
            host,
            board,
            cmd_rx: Some(_cmd_rx),
            db_rx: Some(_db_rx),
            clock,
            host_side,
            board_side,
            outgoing,
            incoming,
            requests,
            handled: 0,
            host_worker_running: false,
            worker_wall,
            mode: 0,
            result: 0,
            outputs: 16,
            board_state: FlightState::Idle,
            board_boot: 42,
            motion: None,
            drive_id: 0,
            sets: 0,
            link_down: false,
            drop_drive_replies: 0,
            hold_sets: false,
            held_sets: Vec::new(),
            drive_source: 0,
            worker: None,
        }
    }
    async fn request(
        state: Arc<AppState>,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> Response {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        crate::web::router(state, String::new())
            .oneshot(
                request
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }
    pub(crate) async fn http(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> Response {
        Self::request(self.state.clone(), method, path, token, body).await
    }
    fn set_host_worker_running(&mut self, running: bool) {
        let mut wall = self.worker_wall.lock().unwrap();
        if let Some(start) = wall.take() {
            self.clock
                .fetch_add(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        if running {
            *wall = Some(std::time::Instant::now());
        }
        self.host_worker_running = running;
    }
    /// The Actuator Board's periodic UMBILICAL_STATUS for the plumbing
    /// retraction (firmware publishes every board state once per second).
    fn report_plumbing_status(&mut self, retracted: bool) {
        let stamp = self.host.network_time_ms().unwrap_or(1);
        self.board
            .tx_queue(
                Packet::new(
                    crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "AB",
                    stamp,
                    Arc::from([
                        crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8,
                        u8::from(retracted),
                    ]),
                )
                .unwrap(),
            )
            .unwrap();
        self.pump();
        assert_eq!(
            self.state.get_umbilical_valve_state(
                crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8
            ),
            Some(retracted),
            "the board's plumbing status reached the station"
        );
    }
    pub(crate) fn pump(&mut self) {
        for _ in 0..80 {
            // The real owner uses the shared elapsed-wall clock. Polling
            // advances virtual time only when no real SDK worker owns it.
            if !self.host_worker_running {
                self.clock.fetch_add(1, Ordering::Relaxed);
            }
            if !self.host_worker_running {
                match self.worker.as_mut() {
                    Some(worker) => worker.pump(&self.host),
                    None => self.host.process_all_queues_with_timeout(0).unwrap(),
                }
            }
            for bytes in std::mem::take(&mut *self.outgoing.lock().unwrap()) {
                if self.link_down {
                    continue;
                }
                self.board
                    .rx_packed_from_side(&bytes, self.board_side)
                    .unwrap();
            }
            self.board.process_all_queues_with_timeout(0).unwrap();
            let mut captured = self.requests.lock().unwrap()[self.handled..].to_vec();
            self.handled += captured.len();
            if self.hold_sets {
                let (held, rest): (Vec<Packet>, Vec<Packet>) =
                    captured.into_iter().partition(|packet| {
                        packet.data_type() == crate::telemetry_schema::data_type(REQUEST_TYPE)
                            && packet.payload()[0] == 1
                            && packet.payload()[1] == 1
                    });
                self.held_sets.extend(held);
                captured = rest;
            }
            self.answer(&captured);
            for bytes in std::mem::take(&mut *self.incoming.lock().unwrap()) {
                self.host
                    .rx_packed_from_side(&bytes, self.host_side)
                    .unwrap();
            }
        }
    }
    /// The fake actuator handles the SETs it held back, late.
    pub(crate) fn release_held_sets(&mut self) {
        let held = std::mem::take(&mut self.held_sets);
        self.answer(&held);
        self.pump();
    }
    /// Move both routers' clocks (the SDK's retry timers) forward.
    pub(crate) fn advance_ms(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::Relaxed);
    }
    /// Drive requests the fake actuator received: (queries, SETs).
    pub(crate) fn drive_requests(&self) -> (usize, usize) {
        let requests = self.requests.lock().unwrap();
        let drive = requests.iter().filter(|p| {
            p.data_type() == crate::telemetry_schema::data_type(REQUEST_TYPE) && p.payload()[0] == 1
        });
        let sets = drive.clone().filter(|p| p.payload()[1] == 1).count();
        (drive.count() - sets, sets)
    }
    fn answer(&mut self, captured: &[Packet]) {
        {
            for packet in captured {
                let p = packet.payload();
                let recovery = packet.data_type()
                    == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST");
                if !recovery
                    && packet.data_type() != crate::telemetry_schema::data_type(REQUEST_TYPE)
                {
                    continue;
                }
                assert_eq!(p.len(), 32);
                if !recovery && p[0] == 2 {
                    assert_eq!(&p[..4], &[2, 0, 0, 0]);
                    if let Some(mut proof) = self.motion.clone() {
                        proof[4..12].copy_from_slice(&p[4..12]);
                        proof[24..32].copy_from_slice(&p[24..32]);
                        // Actual public SDK typed Static56 route, not only a
                        // hand-constructed Packet/decoder unit control.
                        self.board
                            .log_queue_ts(
                                crate::telemetry_schema::data_type(motion_wire::TYPE),
                                packet.timestamp(),
                                &proof,
                            )
                            .unwrap();
                    }
                    continue;
                }
                let mut bytes = [0u8; 40];
                bytes[0] = 1;
                bytes[4..12].copy_from_slice(&p[4..12]);
                bytes[12..20].copy_from_slice(&self.board_boot.to_le_bytes());
                bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
                let name = if recovery {
                    bytes[2] = self.board_state as u8;
                    bytes[3] = 8 | 16 | 4 | if self.outputs == 0 { 2 } else { 0 };
                    bytes[28..32].copy_from_slice(&self.outputs.to_le_bytes());
                    bytes[32..40].copy_from_slice(&p[24..32]);
                    "BOARD_STATE_STATUS"
                } else {
                    bytes[1] = self.result;
                    if p[1] == 1 && packet.timestamp() <= self.drive_source {
                        bytes[1] = 4;
                    } else if p[1] == 1 {
                        self.mode = p[2];
                        self.outputs = 0;
                        self.drive_id = super::wire::setting_identity(packet.timestamp());
                        self.drive_source = packet.timestamp();
                        self.sets += 1;
                    }
                    bytes[2] = self.mode;
                    bytes[3] = 5;
                    bytes[34..36].copy_from_slice(&self.drive_id.to_le_bytes());
                    bytes[24..32].copy_from_slice(&p[24..32]);
                    if self.drop_drive_replies > 0 {
                        self.drop_drive_replies -= 1;
                        continue;
                    }
                    STATUS_TYPE
                };
                self.board
                    .tx_queue(
                        Packet::new(
                            crate::telemetry_schema::data_type(name),
                            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                            "AB",
                            packet.timestamp(),
                            Arc::from(bytes),
                        )
                        .unwrap(),
                    )
                    .unwrap();
            }
        }
    }
    pub(crate) async fn prime(&mut self) {
        assert_eq!(
            self.http(
                "POST",
                "/api/actuator/plumbing/query",
                Some("viewer"),
                json!({})
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            self.http(
                "POST",
                "/api/board-recovery/query",
                Some("viewer"),
                json!({"board":"AB"})
            )
            .await
            .status(),
            StatusCode::OK
        );
        self.board
            .tx_queue(
                Packet::new_with_nonce(
                    crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "AB",
                    self.host.network_time_ms().unwrap(),
                    800,
                    Arc::from([8, 0]),
                )
                .unwrap(),
            )
            .unwrap();
        self.pump();
        assert!(crate::board_recovery::actuator_configuration_proof(&self.state).is_some());
        assert!(
            self.state
                .plumbing_drive
                .inner
                .lock()
                .unwrap()
                .observed
                .is_some()
        );
    }
    pub(crate) fn body(&self, mode: &str, release: bool) -> Value {
        json!({"mode":mode,"expected_generation":"000000000000002a","expected_epoch":1,"backend_instance":format!("{:016x}",self.state.plumbing_drive.issuer),"expected_revision":self.state.plumbing_drive.inner.lock().unwrap().desired.revision,"expected_reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&self.state)),"release_stepper":release})
    }
    pub(super) fn sets(&self) -> Vec<Packet> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|p| {
                p.data_type() == crate::telemetry_schema::data_type(REQUEST_TYPE)
                    && p.payload()[1] == 1
            })
            .cloned()
            .collect()
    }
}
