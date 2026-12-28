// Status/stop routes and a shared radio budget.

#[tokio::test]
async fn status_and_stop_routes_follow_the_sd_download_permissions() {
    use tower::ServiceExt;
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"anonymous":{"view_data":true},"users":[
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"operator","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, user, commands) in [("view-token", "viewer", 0), ("cmd-token", "operator", 1)] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms)VALUES(?,?,'session',1,?,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(user).bind(commands)
            .execute(&state.auth_db).await.unwrap();
    }
    let call = |method: &str, uri: &str, token: &str| {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let app = crate::sd_download::routes().with_state(state.clone());
    let viewed = app
        .clone()
        .oneshot(call("GET", "/api/sd_download/fc", "view-token"))
        .await
        .unwrap();
    assert_eq!(viewed.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(viewed.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (body["enabled"].as_bool(), body["stopped"].as_bool()),
        (Some(true), Some(false))
    );
    assert_eq!(
        app.clone()
            .oneshot(call("POST", "/api/sd_download/fc/stop", "view-token"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let stopped = app
        .clone()
        .oneshot(call("POST", "/api/sd_download/fc/stop", "cmd-token"))
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::OK);
    let data = crate::recording_export::directory(&state);
    assert!(load(&data).stopped);
    assert_eq!(load(&data).stopped_by.as_deref(), Some("operator"));
    assert_eq!(
        app.clone()
            .oneshot(call("POST", "/api/sd_download/fc/resume", "cmd-token"))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(!load(&data).stopped);
}
// ------------------------------------------------- shared radio link safety

/// The AV-bay radio side as production configures it (`main.rs`): no hop
/// reliability, 192-byte small-packet frames.
fn radio_side() -> sedsnet::router::RouterSideOptions {
    sedsnet::router::RouterSideOptions {
        reliable_enabled: false,
        ..Default::default()
    }
    .with_small_packet_transport(192)
}
/// A frame on the simulated AV-bay UART: router bytes, or a stand-in for
/// recovery GPS (FC/RF -> GS) or a command (GS -> FC).
enum Frame {
    Router(Vec<u8>),
    /// The turn it was queued in.
    Gps(u64),
    Command(u64),
}
impl Frame {
    fn len(&self) -> usize {
        match self {
            Self::Router(b) => b.len() + 4,
            Self::Gps(_) => 48 + 4,
            Self::Command(_) => 40 + 4,
        }
    }
}
/// Turn-based radio: per direction at most 691 bytes per 200 ms turn, FIFO
/// (RF board section 4.3), so the whole budget is ~3.4 KB/s each way.
#[derive(Default)]
struct Air {
    down: Mutex<VecDeque<Frame>>,
    up: Mutex<VecDeque<Frame>>,
    stream_down_bytes: AtomicU64,
    stream_up_bytes: AtomicU64,
    /// When the FC router handed each frame to the radio, and its size.
    fc_tx_log: Mutex<Vec<(Instant, usize)>>,
    gps_latency_ms: Mutex<Vec<u64>>,
    command_latency_ms: Mutex<Vec<u64>>,
    /// Turns so far, and when each began (latency is counted in turns, so a
    /// loaded test machine does not stretch it).
    turn: AtomicU64,
    turn_starts: Mutex<Vec<Instant>>,
}
const TURN_BYTES: usize = 691;
const TURN: Duration = Duration::from_millis(200);
/// FC-shaped launch file (firmware float text and record mix) of this many
/// milliseconds.
fn realistic_launch(ms: u64) -> Vec<u8> {
    crate::sd_download::test_data::fc_launch_csv(ms, 5)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn on_a_shared_radio_budget_gps_and_commands_keep_rate_and_latency() {
    let root = TestDirectory::new();
    capture(&root.0, EventKind::Launch).await;
    let launch = realistic_launch(4_000);
    assert!(launch.len() > 40_000, "{}", launch.len());
    let (gs, fc) = routers();
    let air = Arc::new(Air::default());
    let a = air.clone();
    let gs_side = gs.add_side_packed_with_options(
        "radio",
        move |bytes| {
            a.up.lock()
                .unwrap()
                .push_back(Frame::Router(bytes.to_vec()));
            Ok(())
        },
        radio_side(),
    );
    let a = air.clone();
    let fc_side = fc.add_side_packed_with_options(
        "radio",
        move |bytes| {
            a.fc_tx_log
                .lock()
                .unwrap()
                .push((Instant::now(), bytes.len() + 4));
            a.down
                .lock()
                .unwrap()
                .push_back(Frame::Router(bytes.to_vec()));
            Ok(())
        },
        radio_side(),
    );
    let alive = Arc::new(AtomicBool::new(true));
    // Routers run continuously; the air delivers once per turn.
    let (g, f, live) = (gs.clone(), fc.clone(), alive.clone());
    let routers_task = tokio::spawn(async move {
        while live.load(Ordering::Relaxed) {
            let _ = g.process_all_queues();
            let _ = f.process_all_queues();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let (a, g, f, live) = (air.clone(), gs.clone(), fc.clone(), alive.clone());
    let air_task = tokio::spawn(async move {
        while live.load(Ordering::Relaxed) {
            let turn = a.turn.fetch_add(1, Ordering::SeqCst) + 1;
            a.turn_starts.lock().unwrap().push(Instant::now());
            for down in [true, false] {
                let queue = if down { &a.down } else { &a.up };
                let mut budget = TURN_BYTES;
                loop {
                    let frame = {
                        let mut q = queue.lock().unwrap();
                        match q.front() {
                            Some(fr) if fr.len() <= budget || budget == TURN_BYTES => q.pop_front(),
                            _ => None,
                        }
                    };
                    let Some(frame) = frame else { break };
                    budget = budget.saturating_sub(frame.len());
                    match frame {
                        Frame::Router(bytes) => {
                            if down {
                                a.stream_down_bytes
                                    .fetch_add(bytes.len() as u64 + 4, Ordering::Relaxed);
                                let _ = g.rx_packed_from_side(&bytes, gs_side);
                            } else {
                                a.stream_up_bytes
                                    .fetch_add(bytes.len() as u64 + 4, Ordering::Relaxed);
                                let _ = f.rx_packed_from_side(&bytes, fc_side);
                            }
                        }
                        // Queued during turn `at`: the next turn begins at most
                        // one turn later; delivered at the end of the burst.
                        Frame::Gps(at) => a
                            .gps_latency_ms
                            .lock()
                            .unwrap()
                            .push((turn - at) * TURN.as_millis() as u64 + 60),
                        Frame::Command(at) => a
                            .command_latency_ms
                            .lock()
                            .unwrap()
                            .push((turn - at) * TURN.as_millis() as u64 + 60),
                    }
                }
            }
            tokio::time::sleep(TURN).await;
        }
    });
    gs.announce_discovery().unwrap();
    fc.announce_discovery().unwrap();
    assert!(
        wait_for(Duration::from_secs(5), || gs
            .resolve_hostname("FC")
            .is_some())
        .await,
        "discovery over the air"
    );
    // Let the discovery exchange drain off the air before measuring.
    for _ in 0..3 {
        assert!(
            wait_for(Duration::from_secs(20), || air
                .down
                .lock()
                .unwrap()
                .is_empty()
                && air.up.lock().unwrap().is_empty())
            .await
        );
        tokio::time::sleep(2 * TURN).await;
    }
    let board = Arc::new(mock_fc(vec![(launch_name(), launch.clone(), false)]));
    serve(&fc, board.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let (env, fakes) = env(manager, gs.clone(), &root.0, RADIO_DEFAULT_BPS, false);
    let signals = fakes.signals.clone();
    let wire_before = (
        air.stream_down_bytes.load(Ordering::Relaxed),
        air.stream_up_bytes.load(Ordering::Relaxed),
    );
    new_job(&root.0);
    let worker = tokio::spawn(run(env));
    // Recovery GPS at 1 Hz from the vehicle, a command every 3 s from the GS.
    let started = Instant::now();
    let mut gps_sent = 0;
    let mut last_gps = Instant::now() - Duration::from_secs(1);
    let mut last_command = Instant::now();
    let mut commands = Vec::new();
    while !load(&root.0).jobs[0].done && started.elapsed() < Duration::from_secs(90) {
        if last_gps.elapsed() >= Duration::from_secs(1) {
            last_gps = Instant::now();
            air.down
                .lock()
                .unwrap()
                .push_back(Frame::Gps(air.turn.load(Ordering::SeqCst)));
            signals.note_gps(now_ms());
            gps_sent += 1;
        }
        if last_command.elapsed() >= Duration::from_secs(3) && commands.len() < 3 {
            last_command = Instant::now();
            air.up
                .lock()
                .unwrap()
                .push_back(Frame::Command(air.turn.load(Ordering::SeqCst)));
            signals.note_command(now_ms());
            commands.push(last_command);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let elapsed = started.elapsed().as_secs_f64();
    let job = load(&root.0).jobs[0].clone();
    alive.store(false, Ordering::Relaxed);
    let _ = worker.await;
    let _ = routers_task.await;
    let _ = air_task.await;
    assert!(job.done, "{job:?}");
    assert_eq!(
        std::fs::read(root.0.join("sd-downloads/FC/ROOT").join(launch_name())).unwrap(),
        launch
    );
    let gps = air.gps_latency_ms.lock().unwrap().clone();
    let command_latency = air.command_latency_ms.lock().unwrap().clone();
    // Every GPS fix and command got through, each within two turns.
    assert!(
        gps.len() + 1 >= gps_sent,
        "{} of {gps_sent} GPS fixes",
        gps.len()
    );
    assert_eq!(command_latency.len(), commands.len());
    let worst_gps = gps.iter().max().copied().unwrap_or(0);
    let worst_command = command_latency.iter().max().copied().unwrap_or(0);
    assert!(
        worst_gps <= 2 * TURN.as_millis() as u64 + 80,
        "GPS latency {gps:?}"
    );
    assert!(
        worst_command <= 2 * TURN.as_millis() as u64 + 80,
        "command latency {command_latency:?}"
    );
    // The fetch yields for each command's quiet time (1.5 s here): the GS
    // sends rate 0 at once, the board has it within three turns, and from
    // then until the quiet time ends the FC hands the radio nothing new but
    // control traffic: less than one DATA message (a 460-byte message is
    // three frames, ~590 B) in total. DATA already queued for the air before
    // the pause took effect still drains, as it would on the real radio.
    let pauses = board.pause_acks.lock().unwrap().clone();
    let log = air.fc_tx_log.lock().unwrap().clone();
    let mut pause_delays = Vec::new();
    for tc in &commands {
        let Some(pa) = pauses.iter().find(|p| *p >= tc) else {
            panic!("no pause after the command at {tc:?}: {pauses:?}")
        };
        let delay = pa.duration_since(*tc);
        pause_delays.push(delay.as_millis());
        let turns = air
            .turn_starts
            .lock()
            .unwrap()
            .iter()
            .filter(|t| *t > tc && *t <= pa)
            .count();
        assert!(turns <= 3, "pause took {turns} turns ({delay:?})");
        let quiet_end = *tc + Duration::from_millis(1_450);
        let after: usize = log
            .iter()
            .filter(|(t, _)| *t > *pa + Duration::from_millis(20) && *t < quiet_end)
            .map(|(_, n)| n)
            .sum();
        assert!(
            after < 400,
            "{after} B handed to the radio after the pause took effect"
        );
    }
    let down = air.stream_down_bytes.load(Ordering::Relaxed) - wire_before.0;
    let up = air.stream_up_bytes.load(Ordering::Relaxed) - wire_before.1;
    let payload_rate = launch.len() as f64 / elapsed;
    println!(
        "FC SD v2 over the simulated radio (691 B / 200 ms turns, {} B FC launch file, 768 B/s DATA): {payload_rate:.0} B/s of CSV in {elapsed:.1} s; wire {down} B down + {up} B up = {:.3} down + {:.3} up per payload byte; downlink share {:.0} B/s of 3455; GPS worst {worst_gps} ms, commands worst {worst_command} ms; pause took effect after {pause_delays:?} ms",
        launch.len(),
        down as f64 / launch.len() as f64,
        up as f64 / launch.len() as f64,
        down as f64 / elapsed
    );
    // The fetch's downlink stays inside what telemetry leaves (~1.5 KB/s of
    // AV-bay telemetry on a 3.4 KB/s turn).
    assert!(
        (down as f64 / elapsed) < 0.55 * (TURN_BYTES as f64 * 5.0),
        "{down} B down in {elapsed:.1} s"
    );
    // DATA at <= 768 B/s, so the CSV rate stays near 768 x the SDX ratio.
    assert!(payload_rate > 2_000.0, "{payload_rate}");
}
/// Two routers on radio-configured sides, delivered at once but each frame
/// dropped with the given probability per direction (and all of them while
/// `cut` is set). Counts wire bytes (plus the 4-byte radio header) each way.
struct LossyLink {
    gs: Arc<Router>,
    fc: Arc<Router>,
    cut: Arc<AtomicBool>,
    down: Arc<AtomicU64>,
    up: Arc<AtomicU64>,
}
fn lossy_link(drop_down: f64, drop_up: f64, seed: u64) -> LossyLink {
    use crate::sd_download::test_data::Noise;
    let (gs, fc) = routers();
    let cut = Arc::new(AtomicBool::new(false));
    let (down, up) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let gs_slot = Arc::new(std::sync::OnceLock::new());
    let fc_slot = Arc::new(std::sync::OnceLock::new());
    let rnd = Arc::new(Mutex::new(Noise::new(seed)));
    let lose = move |p: f64, rnd: &Mutex<Noise>| {
        (rnd.lock().unwrap().next_u64() % 1_000_000) as f64 / 1e6 < p
    };
    let (f, slot, c, counter, r) = (
        fc.clone(),
        fc_slot.clone(),
        cut.clone(),
        up.clone(),
        rnd.clone(),
    );
    let gs_side = gs.add_side_packed_with_options(
        "radio",
        move |b| {
            counter.fetch_add(b.len() as u64 + 4, Ordering::Relaxed);
            if c.load(Ordering::Relaxed) || lose(drop_up, &r) {
                return Ok(());
            }
            f.rx_packed_from_side(b, *slot.get().unwrap())
        },
        radio_side(),
    );
    let (g, slot, c, counter, r) = (gs.clone(), gs_slot.clone(), cut.clone(), down.clone(), rnd);
    let fc_side = fc.add_side_packed_with_options(
        "radio",
        move |b| {
            counter.fetch_add(b.len() as u64 + 4, Ordering::Relaxed);
            if c.load(Ordering::Relaxed) || lose(drop_down, &r) {
                return Ok(());
            }
            g.rx_packed_from_side(b, *slot.get().unwrap())
        },
        radio_side(),
    );
    fc_slot.set(fc_side).unwrap();
    gs_slot.set(gs_side).unwrap();
    LossyLink {
        gs,
        fc,
        cut,
        down,
        up,
    }
}
async fn discover(gs: &Arc<Router>, fc: &Arc<Router>) {
    for _ in 0..200 {
        let _ = gs.announce_discovery();
        let _ = fc.announce_discovery();
        for _ in 0..5 {
            let _ = gs.process_all_queues();
            let _ = fc.process_all_queues();
        }
        if gs.resolve_hostname("FC").is_some() && fc.resolve_hostname("GS").is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no discovery");
}
/// Wire cost of the protocol itself (no losses): bytes on the radio per raw
/// CSV byte each way, for an FC-shaped launch file, including SEDSnet frame
/// headers and the 4-byte radio frame header. Printed for the docs'
/// transfer-time table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wire_bytes_per_payload_byte_on_an_instant_link() {
    let link = lossy_link(0.0, 0.0, 1);
    discover(&link.gs, &link.fc).await;
    let data = realistic_launch(12_000);
    let board = Arc::new(mock_fc(vec![(launch_name(), data.clone(), false)]));
    serve(&link.fc, board);
    let (running, task) = pump(link.gs.clone(), link.fc.clone());
    let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
    let root = TestDirectory::new();
    let open: Gate = Arc::new(|| None);
    let (id, cancel) = manager
        .create_job(Board::FlightComputer, "ROOT", &launch_name())
        .unwrap();
    let mut req = TransferRequest::new(
        id,
        Board::FlightComputer,
        0,
        &launch_name(),
        root.0.clone(),
        10_000_000,
    );
    req.profile = Profile::RADIO;
    let (d0, u0) = (
        link.down.load(Ordering::Relaxed),
        link.up.load(Ordering::Relaxed),
    );
    transfer(manager, link.gs.clone(), &req, &open, &cancel)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (down, up) = (
        link.down.load(Ordering::Relaxed) - d0,
        link.up.load(Ordering::Relaxed) - u0,
    );
    let n = data.len() as f64;
    // DATA bytes for the same file (SDX + DATA headers), for the ratio.
    let mut sdx = 0usize;
    let mut messages = 0usize;
    let mut at = 0;
    while at < data.len() {
        let (used, body) = sdx::Encoder::encode_block(&data[at..], 16 * 1024);
        messages += body.len().div_ceil(usize::from(RADIO_MSG_BYTES) - 17);
        sdx += body.len() + 17 * body.len().div_ceil(usize::from(RADIO_MSG_BYTES) - 17);
        at += used;
    }
    println!(
        "FC SD v2 wire per payload byte ({} B FC launch file, 460 B messages): down {:.3} ({down} B), up {:.3} ({up} B); DATA {sdx} B in {messages} messages ({:.2}x CSV/DATA); down wire per DATA byte {:.3}",
        data.len(),
        down as f64 / n,
        up as f64 / n,
        n / sdx as f64,
        down as f64 / sdx as f64
    );
    assert!(down as f64 / n < 0.25, "{down}");
    assert!(up as f64 / n < 0.05, "{up}");
    running.store(false, Ordering::Relaxed);
    task.await.unwrap();
}
/// Retries a whole transfer like the worker does, each try with a fresh
/// manager (a station restart); `before_try` runs before each.
async fn transfer_until_done(
    link: &LossyLink,
    root: &FsPath,
    name: &str,
    attempts: usize,
    mut stop: impl FnMut(&FsPath) -> bool,
) -> (usize, u64) {
    let part = root.join("FC/ROOT").join(format!("{name}.part"));
    let fin = root.join("FC/ROOT").join(name);
    let mut tries = 0;
    let mut crc_errors = 0;
    while !fin.exists() && tries < attempts {
        tries += 1;
        let manager: &'static Manager = Box::leak(Box::new(Manager::default()));
        let (id, cancel) = manager
            .create_job(Board::FlightComputer, "ROOT", name)
            .unwrap();
        let mut req = TransferRequest::new(
            id,
            Board::FlightComputer,
            0,
            name,
            root.to_path_buf(),
            64 * 1024,
        );
        req.profile = Profile::RADIO;
        let req = Arc::new(req);
        let cancel = Arc::new(AtomicBool::new(cancel.load(Ordering::Relaxed)));
        let (r, g, c) = (req.clone(), link.gs.clone(), cancel.clone());
        let open: Gate = Arc::new(|| None);
        let task = tokio::spawn(async move { transfer(manager, g, &r, &open, &c).await });
        // A restart: abort the station mid-transfer when `stop` says so.
        while !task.is_finished() {
            if stop(&part) {
                task.abort();
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = task.await;
        crc_errors += req.crc_errors.load(Ordering::Relaxed);
    }
    (tries, crc_errors)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_lossy_radio_with_a_link_drop_and_a_restart_still_yields_the_identical_file() {
    let data = realistic_launch(6_000);
    let want = xfer::sha256(&data);
    for (i, loss) in [0.05, 0.15, 0.30].into_iter().enumerate() {
        let link = lossy_link(loss, loss, 100 + i as u64);
        discover(&link.gs, &link.fc).await;
        let board = Arc::new(mock_fc(vec![(launch_name(), data.clone(), false)]));
        serve(&link.fc, board.clone());
        let (running, task) = pump(link.gs.clone(), link.fc.clone());
        let root = TestDirectory::new();
        let started = Instant::now();
        // Cut the link for 3 s once a third has arrived; restart the station
        // once two thirds have.
        let len = data.len() as u64;
        let (cut, mut dropped, mut restarted) = (link.cut.clone(), false, false);
        let mut kept_at_restart = 0;
        let (tries, crc) = transfer_until_done(&link, &root.0, &launch_name(), 20, |part| {
            let have = std::fs::metadata(part).map_or(0, |m| m.len());
            if !dropped && have >= len / 3 {
                dropped = true;
                cut.store(true, Ordering::SeqCst);
                let cut = cut.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    cut.store(false, Ordering::SeqCst);
                });
            }
            if !restarted && have >= 2 * len / 3 {
                restarted = true;
                kept_at_restart = have;
                return true;
            }
            false
        })
        .await;
        let got = std::fs::read(root.0.join("FC/ROOT").join(launch_name())).unwrap_or_default();
        let (down, up) = (
            link.down.load(Ordering::Relaxed),
            link.up.load(Ordering::Relaxed),
        );
        println!(
            "lossy radio {:.0} % each way: {} B in {:.1} s over {tries} station runs, link cut 3 s, restart at {kept_at_restart} B; {} B served by the board ({:.2}x the file); wire {:.3} down / {:.3} up per payload byte; bad blocks {crc}",
            loss * 100.0,
            data.len(),
            started.elapsed().as_secs_f64(),
            board.served.load(Ordering::SeqCst),
            board.served.load(Ordering::SeqCst) as f64 / data.len() as f64,
            down as f64 / data.len() as f64,
            up as f64 / data.len() as f64
        );
        assert!(dropped && restarted, "the drop and the restart happened");
        assert_eq!(xfer::sha256(&got), want, "byte-identical at {loss}");
        assert!(kept_at_restart > 0);
        running.store(false, Ordering::Relaxed);
        task.await.unwrap();
    }
}
