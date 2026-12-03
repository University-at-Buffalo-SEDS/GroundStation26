// Mock FC fixtures and landing detection.

const T0: i64 = 1_800_000_000_000;
const HEADER: &str = "timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence\r\n";
const FORMAT_LINE: &str =
    "# seds-sd,format=fc,version=2,board=FC,firmware=0123456789ab,tick_hz=1000,schema=deadbeef\r\n";
/// FC CSV rows every `period` ms over `[from, to)` (network time).
fn fc_csv(from: i64, to: i64, period: i64) -> Vec<u8> {
    let mut text = format!("{HEADER}{FORMAT_LINE}# seds-sd-columns,u64:ms\r\n");
    let mut ts = from;
    let mut seq = 0;
    while ts < to {
        let mono = ts - T0 + 600_000;
        text.push_str(&format!("{ts},{mono},BARO,\"1.0e+02 9.1e+04 2.0e+01\",\"\",\"\",\"\",network,,,{mono},1000,{seq}\r\n"));
        ts += period;
        seq += 1;
    }
    text.into_bytes()
}
fn launch_name() -> String {
    format!("irec_LAUNCH-{}-000.csv", (T0 - 10_000) / 1000)
}
// ------------------------------------------------------------- mock FC

/// The FC's card: root only (dir 0), protocol v2 with 512-byte messages at
/// most, as the firmware serves it.
fn mock_fc(files: Vec<CardFile>) -> MockCard {
    let card = MockCard::new(Vec::new());
    *card.files.lock().unwrap() = files
        .into_iter()
        .map(|(n, b, open)| (0, n, b, open))
        .collect();
    card
}
fn routers() -> (Arc<Router>, Arc<Router>) {
    let gs = Arc::new(Router::new(
        RouterConfig::default()
            .with_hostname("GS")
            .with_static_address(0x2001),
    ));
    let fc = Arc::new(Router::new(
        RouterConfig::default()
            .with_hostname("FC")
            .with_static_address(0x2003),
    ));
    (gs, fc)
}
/// Instant link (as the DAQ tests).
fn link() -> (Arc<Router>, Arc<Router>) {
    let (gs, fc) = routers();
    let fc_rx = fc.clone();
    gs.add_side_packet("to-fc", move |packet| fc_rx.rx_from_side(packet, 0));
    let gs_rx = gs.clone();
    fc.add_side_packet("to-gs", move |packet| gs_rx.rx_from_side(packet, 0));
    gs.announce_discovery().unwrap();
    fc.announce_discovery().unwrap();
    for _ in 0..3 {
        gs.process_all_queues().unwrap();
        fc.process_all_queues().unwrap();
    }
    assert!(gs.resolve_hostname("FC").is_some());
    (gs, fc)
}
fn serve(fc: &Arc<Router>, board: Arc<MockCard>) {
    serve_card(fc, board, FC_MAX_MSG);
}
/// The FC's DATA message limit.
const FC_MAX_MSG: u16 = 512;
async fn capture(root: &FsPath, kind: EventKind) -> PathBuf {
    let capture = crate::recording_store::Capture {
        serial: 1,
        kind,
        key: "flight".into(),
        label: kind.title().into(),
        event_start_ms: T0,
        window_start_ms: T0 - 600_000,
        event_end_ms: Some(T0 + 120_000),
        post_roll_ms: 0,
        max_end_ms: T0 + 7_200_000,
        result: Some("Landed".into()),
        operator: None,
        station_mode: "normal".into(),
        provenance: None,
        details: serde_json::Value::Null,
        materializing: false,
    };
    crate::recording_store::materialize(root, &capture, T0 + 200_000)
        .await
        .unwrap()
        .folder
}
struct Fakes {
    signals: Arc<Signals>,
    blocked: Arc<Mutex<Option<String>>>,
    notes: Arc<Mutex<Vec<String>>>,
}
fn env(
    manager: &'static Manager,
    router: Arc<Router>,
    root: &FsPath,
    rate: u64,
    leadup: bool,
) -> (Env, Fakes) {
    let signals = Arc::new(Signals::new(1_500));
    let blocked = Arc::new(Mutex::new(None::<String>));
    let notes = Arc::new(Mutex::new(Vec::new()));
    let (s, b, n) = (signals.clone(), blocked.clone(), notes.clone());
    let env = Env {
        manager,
        router,
        root: root.to_path_buf(),
        link: Link::Radio,
        rate,
        leadup,
        pause: Arc::new(move |_| b.lock().unwrap().clone().or_else(|| s.reason(now_ms()))),
        capture_pending: Arc::new(|| false),
        notify: Arc::new(move |m| n.lock().unwrap().push(m)),
        alive: Arc::new(|| true),
        rate_fn: None,
        poll: Duration::from_millis(20),
        backoff_unit_ms: 10,
        capture_wait_ms: 0,
        igt: false,
        igt_sets: root.join("no-igt-sets"),
        service: Arc::new(|| None),
        no_service_list_timeout: Duration::from_secs(2),
        outbox: false,
    };
    (
        env,
        Fakes {
            signals,
            blocked,
            notes,
        },
    )
}
fn new_job(root: &FsPath) -> FcJob {
    observe_at(root, FlightState::Recovery, 1);
    evaluate_at(root, true, Some(T0), Link::Radio, (T0 + 300_000) as u64).unwrap()
}
async fn wait_done(root: &FsPath, limit: Duration) -> FcJob {
    let deadline = Instant::now() + limit;
    loop {
        let job = load(root).jobs.last().cloned().unwrap();
        if job.done || Instant::now() > deadline {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
async fn wait_for(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}
// ------------------------------------------------------------- trigger

#[test]
fn landed_must_hold_five_seconds_and_recovery_starts_at_once() {
    let root = TestDirectory::new();
    observe_at(&root.0, FlightState::InFlight, 0);
    observe_at(&root.0, FlightState::Landed, 10_000);
    assert!(
        evaluate_at(&root.0, true, None, Link::Radio, 14_999).is_none(),
        "not yet confirmed"
    );
    observe_at(&root.0, FlightState::Landed, 12_000); // a republish keeps the edge time
    let job = evaluate_at(&root.0, true, None, Link::Radio, 15_000)
        .expect("Landed confirmed starts the fetch");
    assert_eq!(
        (job.trigger.as_str(), job.stage, job.done),
        ("landed_confirmed", Stage::List, false)
    );
    // One job per flight: Recovery after it does not queue another.
    observe_at(&root.0, FlightState::Recovery, 16_000);
    assert!(evaluate_at(&root.0, true, None, Link::Radio, 16_001).is_none());
    assert_eq!(load(&root.0).jobs.len(), 1);
    assert!(launch_file_owed(&root.0));
}
#[test]
fn a_transient_landed_does_not_trigger() {
    let root = TestDirectory::new();
    observe_at(&root.0, FlightState::InFlight, 0);
    observe_at(&root.0, FlightState::Landed, 10_000);
    observe_at(&root.0, FlightState::InFlight, 12_000);
    for now in [15_000, 20_000, 60_000] {
        assert!(
            evaluate_at(&root.0, true, None, Link::Radio, now).is_none(),
            "{now}"
        );
    }
    // Landing again restarts the 5 s hold.
    observe_at(&root.0, FlightState::Landed, 70_000);
    assert!(evaluate_at(&root.0, true, None, Link::Radio, 74_000).is_none());
    assert!(evaluate_at(&root.0, true, None, Link::Radio, 75_000).is_some());
}
#[test]
fn recovery_starts_it_and_the_setting_off_does_not_and_a_new_flight_rearms() {
    let root = TestDirectory::new();
    observe_at(&root.0, FlightState::Recovery, 1_000);
    assert!(
        evaluate_at(&root.0, false, None, Link::Radio, 1_001).is_none(),
        "setting off"
    );
    assert!(load(&root.0).jobs.is_empty());
    let job = evaluate_at(&root.0, true, Some(5), Link::Wired, 1_002).expect("Recovery starts it");
    assert_eq!(
        (job.trigger.as_str(), job.flight_from_ms, job.link.as_str()),
        ("recovery", Some(5), "wired")
    );
    modify(&root.0, |s| s.jobs[0].done = true);
    // Still Recovery: the latch holds until the FC flies again.
    assert!(evaluate_at(&root.0, true, None, Link::Radio, 9_000).is_none());
    observe_at(&root.0, FlightState::Armed, 10_000);
    observe_at(&root.0, FlightState::Recovery, 20_000);
    assert!(
        evaluate_at(&root.0, true, None, Link::Radio, 20_001).is_some(),
        "re-armed by the next flight"
    );
}
#[tokio::test]
async fn fc_state_reports_reach_the_trigger() {
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    let data = crate::recording_export::directory(&state);
    crate::fc_phase::observe(
        &state,
        FlightState::Descent as u8,
        crate::fc_phase::Source::FcStateReport,
        0,
    );
    crate::fc_phase::observe(
        &state,
        FlightState::Landed as u8,
        crate::fc_phase::Source::FcFlightState,
        0,
    );
    let now = now_ms();
    assert!(
        evaluate_at(
            &data,
            state.recording_store.settings().fc_sd_auto_collect,
            None,
            Link::Radio,
            now
        )
        .is_none()
    );
    assert!(
        evaluate_at(
            &data,
            true,
            None,
            Link::Radio,
            now + LANDED_CONFIRM_MS + 100
        )
        .is_some()
    );
    assert!(
        state.recording_store.settings().fc_sd_auto_collect
            && state.recording_store.settings().fc_sd_leadup
    );
}
#[test]
fn launch_file_choice_names_and_signals() {
    let f = |name: &str, open| RemoteFile {
        dir: "ROOT".into(),
        name: name.into(),
        size: 10,
        open,
    };
    let files = vec![
        f("irec-1799990000-000.csv", false),
        f("irec_LAUNCH-1700000000-000.csv", false),
        f("irec_LAUNCH-1799999990-000.csv", false),
        f("irec_LAUNCH-1799999990-001.csv", true),
        f("irec_LAUNCH-1800090000-000.csv", false),
        f("notes.txt", false),
    ];
    let chosen = choose_launch_file(&files, Some(T0), T0 + 200_000).unwrap();
    assert_eq!(
        chosen.name, "irec_LAUNCH-1799999990-001.csv",
        "newest of this flight, by time then sequence"
    );
    assert_eq!(
        choose_launch_file(&files[..2], Some(T0), T0).unwrap().name,
        "irec_LAUNCH-1700000000-000.csv"
    );
    let undated = vec![
        f("irec_LAUNCH-734512-000.csv", false),
        f("irec_LAUNCH-912000-000.csv", false),
    ];
    assert_eq!(
        choose_launch_file(&undated, None, T0).unwrap().name,
        "irec_LAUNCH-912000-000.csv",
        "last listed"
    );
    assert!(choose_launch_file(&files[..1], None, T0).is_none());
    assert_eq!(
        name_utc_seconds("irec_LAUNCH-1799999990-001.csv"),
        Some(1_799_999_990)
    );
    assert_eq!(
        name_utc_seconds("irec-734512-000.csv"),
        None,
        "uptime ms names are not dates"
    );

    let s = Signals::new(10_000);
    assert!(s.reason(100_000).is_none());
    s.note_command(100_000);
    assert_eq!(
        s.reason(109_999).as_deref(),
        Some("commands were sent recently")
    );
    assert!(s.reason(110_000).is_none());
    // GPS: never arriving = never degraded; arriving then silent > 3 s = degraded.
    s.note_gps(200_000);
    assert!(s.gps_degraded(210_000).is_none(), "one fix is not a stream");
    s.note_gps(201_000);
    s.note_gps(202_000);
    assert!(s.gps_degraded(205_000).is_none());
    assert!(s.gps_degraded(205_001).unwrap().contains("recovery GPS"));
    assert!(
        s.gps_degraded(262_001).is_none(),
        "a GPS gone for a minute no longer holds the link"
    );
    assert!(radio_decision(1000, 5, 0, 0).is_none());
    assert!(radio_decision(40, 10, 0, 0).unwrap().contains("poor"));
    assert!(
        radio_decision(1000, 0, 2048, 0)
            .unwrap()
            .contains("congested")
    );
    assert!(radio_decision(1000, 0, 0, 4).is_some());
}
#[test]
fn the_adaptive_rate_rises_while_calm_and_drops_at_once() {
    let mut rate = AdaptiveRate::new(768, 1536);
    assert_eq!(rate.update(0, true, 0), 768, "starts at the base");
    assert_eq!(rate.update(1_999, true, 0), 768);
    assert_eq!(rate.update(2_000, true, 0), 896, "+128 B/s after 2 s calm");
    assert_eq!(rate.update(3_000, true, 0), 896, "one step per 2 s");
    let mut now = 2_000;
    for _ in 0..10 {
        now += 2_000;
        rate.update(now, true, 0);
    }
    assert_eq!(rate.update(now, true, 0), 1536, "capped at the ceiling");
    assert_eq!(rate.update(now + 1, true, 2), 768, "a gap halves it");
    assert_eq!(rate.update(now + 2, true, 1), 384);
    assert_eq!(rate.update(now + 3, true, 1), 256, "not below the floor");
    assert_eq!(
        rate.update(now + 2_003, true, 0),
        384,
        "and climbs again while calm"
    );
    assert_eq!(
        rate.update(now + 2_004, false, 0),
        384,
        "a yield trigger never raises it"
    );
    let mut fast = AdaptiveRate::new(768, 1536);
    for t in 1..=10 {
        fast.update(t * 2_000, true, 0);
    }
    assert_eq!(
        fast.update(30_000, false, 0),
        768,
        "any yield trigger: back to the base at once"
    );
    assert_eq!(
        fast.update(30_001, true, 0),
        768,
        "and the climb starts over"
    );
    let s = Signals::new(10_000);
    assert!(s.calm(1_000));
    s.note_command(1_000);
    assert!(!s.calm(30_999), "a command keeps it slow for 30 s");
    assert!(s.calm(31_000));
    assert!(AdaptiveRate::new(512, 100).ceiling >= 512);
}
// -------------------------------------------------------------- transfer

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crc_mismatch_is_requested_again_and_counted() {
    let (gs, fc) = link();
    let data = fc_csv(T0, T0 + 120_000, 100);
    let board = Arc::new(mock_fc(vec![(
        "irec_LAUNCH-1-000.csv".into(),
        data.clone(),
        false,
    )]));
    board.corrupt.store(2, Ordering::SeqCst);
    serve(&fc, board.clone());
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let root = TestDirectory::new();
    let listing = refresh_listing(
        manager,
        gs.clone(),
        Board::FlightComputer,
        Arc::new(|| None),
    )
    .await
    .unwrap();
    assert_eq!(listing.files.len(), 1);
    assert_eq!(listing.files[0].dir, "ROOT");
    let (id, cancel) = manager
        .create_job(Board::FlightComputer, "ROOT", "irec_LAUNCH-1-000.csv")
        .unwrap();
    let req = TransferRequest::new(
        id,
        Board::FlightComputer,
        0,
        "irec_LAUNCH-1-000.csv",
        root.0.clone(),
        10_000_000,
    );
    let open: Gate = Arc::new(|| None);
    transfer(manager, gs.clone(), &req, &open, &cancel)
        .await
        .unwrap();
    let (final_path, _) = local_paths(
        &root.0,
        Board::FlightComputer,
        "ROOT",
        "irec_LAUNCH-1-000.csv",
    );
    assert_eq!(
        std::fs::read(final_path).unwrap(),
        data,
        "corrupt answers never reach the file"
    );
    assert_eq!(req.crc_errors.load(Ordering::Relaxed), 2);
    assert_eq!(manager.get(id).unwrap().crc_errors, 2);
    assert_eq!(
        board.opens.load(Ordering::SeqCst),
        1 + 2,
        "each corrupt block opened again from it"
    );
    assert!(completed_file(&root.0, "FC", "ROOT", "irec_LAUNCH-1-000.csv").is_some());
    assert!(completed_file(&root.0, "FC", "LAUNCH", "irec_LAUNCH-1-000.csv").is_none());
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
// ---------------------------------------------------------- whole worker

/// (name, bytes, open) as the mock FC lists them.
type CardFile = (String, Vec<u8>, bool);
fn flight_files() -> (Vec<u8>, Vec<u8>, Vec<CardFile>) {
    let launch = fc_csv(T0 - 10_000, T0 + 20_000, 100);
    let ordinary = fc_csv(T0 - 610_000, T0 - 10_000, 100);
    let files = vec![
        (
            format!("irec-{}-000.csv", (T0 - 610_000) / 1000),
            ordinary.clone(),
            false,
        ),
        (
            "irec-1700000000-000.csv".into(),
            fc_csv(T0 - 9_000_000, T0 - 8_000_000, 1000),
            false,
        ),
        (launch_name(), launch.clone(), false),
    ];
    (launch, ordinary, files)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_collects_attaches_with_provenance_and_cuts_the_lead_up() {
    let root = TestDirectory::new();
    let folder = capture(&root.0, EventKind::Launch).await;
    let (launch, ordinary, files) = flight_files();
    let (gs, fc) = link();
    let board = Arc::new(mock_fc(files));
    serve(&fc, board.clone());
    let (running, task) = pump(gs.clone(), fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (env, fakes) = env(manager, gs.clone(), &root.0, 10_000_000, true);
    new_job(&root.0);
    tokio::time::timeout(Duration::from_secs(60), run(env))
        .await
        .unwrap();
    let job = load(&root.0).jobs.pop().unwrap();
    assert!(job.done, "{job:?}");
    assert_eq!(
        (job.phase.as_str(), job.launch_file.as_deref()),
        ("complete", Some(launch_name().as_str()))
    );
    let manifest = crate::recording_store::read_manifest(&folder).unwrap();
    let entry = manifest.board_sd.iter().find(|e| e.board == "FC").unwrap();
    assert_eq!(
        (entry.source.as_str(), entry.link.as_deref(), entry.bytes),
        ("network_download", Some("radio"), launch.len() as u64)
    );
    assert_eq!(entry.sha256, job.sha256.clone().unwrap());
    let format = entry.sd_format.as_ref().unwrap();
    assert_eq!(
        (
            format.format.as_str(),
            format.version,
            format.board.as_str(),
            format.tick_hz
        ),
        ("fc", 2, "FC", Some(1000))
    );
    assert_eq!(
        std::fs::read(folder.join("board_sd/FC").join(launch_name())).unwrap(),
        launch
    );
    // The lead-up: the minute before the launch file's first row, window only.
    assert_eq!(entry.lead_up_rows, 600, "{entry:?}");
    let lead = folder.join("board_sd/FC").join(format!(
        "{}.leadup.csv",
        launch_name().trim_end_matches(".csv")
    ));
    assert!(
        std::fs::read_to_string(lead)
            .unwrap()
            .contains("# seds-sd,format=fc")
    );
    let read_bytes = board.served.load(Ordering::SeqCst);
    assert!(
        read_bytes < launch.len() as u64 + ordinary.len() as u64 / 2,
        "window only: {read_bytes}"
    );
    let notes = fakes.notes.lock().unwrap().join("\n");
    assert!(
        notes.contains("attached to the Launch capture") && notes.contains("collection complete"),
        "{notes}"
    );
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
/// The ground-test image's card: its logs at the root (dir 0) and the replay
/// dataset in `/IGT` (dir 1), as the firmware serves them.
fn igt_card(files: Vec<CardFile>, dataset: &[(&str, &[u8])]) -> MockCard {
    let card = mock_fc(files);
    card.files.lock().unwrap().extend(
        dataset
            .iter()
            .map(|(n, b)| (FC_IGT_DIR, n.to_string(), b.to_vec(), false)),
    );
    card
}
