// Umbilical latency, heartbeat cadence and schema transfers.

/// Umbilical command latency through the station's router worker loop while
/// the radio writer is full and the router keeps queueing radio frames
/// (a growing radio backlog, as on the bench at Idle in Normal mode).
fn umbilical_latency_with_saturated_radio(gated: bool) -> (Vec<u64>, u32, u64) {
    let _tuning = StationTuning::install();
    crate::telemetry_schema::initialize().unwrap();
    let host = Arc::new(Router::new(
        RouterConfig::new([])
            .with_sender("GS")
            .with_memory_config(crate::network_memory_config())
            .unwrap(),
    ));
    let budget = Arc::new(TxQueueBudget::new_radio(2048, 256));
    let (tx, _rx_held) = mpsc::unbounded_channel::<(u8, Vec<u8>)>(); // never drained
    let cb = budget.clone();
    let radio = host.add_side_packed_with_priority_and_options(
        "rocket_comms",
        move |bytes, priority| cb.try_send(&tx, priority, bytes),
        RouterSideOptions {
            reliable_enabled: false,
            ..Default::default()
        }
        .with_small_packet_transport(192),
    );
    let to_peer: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let to_host: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let out = to_peer.clone();
    let umbilical = host.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            out.lock().unwrap().push(bytes.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    let received = Arc::new(Mutex::new(Vec::<(u8, std::time::Instant)>::new()));
    let seen = received.clone();
    let peer = Router::new(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
            move |packet| {
                if packet.data_type() == crate::telemetry_schema::data_type("ACTUATOR_COMMAND") {
                    seen.lock()
                        .unwrap()
                        .push((packet.payload()[0], std::time::Instant::now()));
                }
                Ok(())
            },
        )])
        .with_sender("AB"),
    );
    let back = to_host.clone();
    let peer_side = peer.add_side_packed_with_options(
        "wire",
        move |bytes| {
            back.lock().unwrap().push(bytes.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            ..Default::default()
        },
    );
    let announce = |sender: &str, endpoint: &str| {
        sedsnet::discovery::build_discovery_announce(
            sender,
            1,
            &[crate::telemetry_schema::endpoint(endpoint)],
        )
        .unwrap()
    };
    host.rx_from_side(&announce("FC", "FLIGHT_CONTROLLER"), radio)
        .unwrap();
    host.rx_from_side(&announce("AB", "ACTUATOR_BOARD"), umbilical)
        .unwrap();
    peer.rx_from_side(&announce("GS", "GROUND_STATION"), peer_side)
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (worker_host, worker_stop, worker_budget) = (host.clone(), stop.clone(), budget.clone());
    let worker = std::thread::spawn(move || {
        let mut backoff = RadioRefusalBackoff::default();
        let mut stamp = 0u64;
        while !worker_stop.load(Ordering::Acquire) {
            // A steady stream of radio-bound telemetry that cannot be written.
            stamp += 1;
            let _ = worker_host.tx_queue(
                Packet::new(
                    crate::telemetry_schema::data_type("GPS_DATA"),
                    &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                    "GS",
                    stamp,
                    Arc::from([0u8; 12]),
                )
                .unwrap(),
            );
            process_router_queues_with_backoff(
                &worker_host,
                gated.then_some(worker_budget.as_ref()),
                &mut backoff,
            );
            for bytes in std::mem::take(&mut *to_peer.lock().unwrap()) {
                let _ = peer.rx_packed_from_side(&bytes, peer_side);
            }
            let _ = peer.process_all_queues_with_timeout(0);
            for bytes in std::mem::take(&mut *to_host.lock().unwrap()) {
                let _ = worker_host.rx_packed_from_side(&bytes, umbilical);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    let mut latencies = Vec::new();
    for i in 0..10u8 {
        let sent = std::time::Instant::now();
        host.tx_queue(
            Packet::new(
                crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
                "GS",
                100_000 + u64::from(i),
                Arc::from([i]),
            )
            .unwrap(),
        )
        .unwrap();
        let arrived = loop {
            if let Some((_, at)) = received
                .lock()
                .unwrap()
                .iter()
                .find(|(id, _)| *id == i)
                .copied()
            {
                break Some(at);
            }
            if sent.elapsed() > Duration::from_secs(3) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        latencies.push(arrived.map_or(3_000, |at| (at - sent).as_millis() as u64));
        std::thread::sleep(Duration::from_millis(30));
    }
    stop.store(true, Ordering::Release);
    worker.join().unwrap();
    latencies.sort_unstable();
    let tx_len = host.queue_counters()[2];
    let refusals = budget.activity_counters().0;
    eprintln!(
        "UMBILICAL_WITH_SATURATED_RADIO gated={gated} {latencies:?} tx_len={tx_len} radio_refusals={refusals} budget={}",
        budget.diagnostics()
    );
    (latencies, tx_len, refusals)
}
/// A radio that cannot keep up (here: never drains) must not hold the
/// router's shared TX queue. On the bench the radio backlog reached 14k
/// router frames; the router serves its queue in priority order inside a
/// 3 ms pass, so umbilical commands and receipts waited behind refused radio
/// frames, and each pass re-offered (spun on) every one of them.
#[test]
fn saturated_radio_does_not_delay_umbilical_commands() {
    let (latencies, tx_len, refusals) = umbilical_latency_with_saturated_radio(true);
    assert!(latencies[5] < 50, "umbilical command p50 {latencies:?}");
    assert!(latencies[9] < 500, "umbilical command max {latencies:?}");
    assert!(
        tx_len < 64,
        "the router does not hold a radio backlog: tx_len {tx_len}"
    );
    assert!(
        refusals < 2_000,
        "no refusal spin while the radio is full: {refusals}"
    );
}
/// The FC is the only AV-bay consumer of the station HEARTBEAT. After
/// GND_TIMEOUT = 3000 ms without one it sets Lost_GroundStation, which is
/// never cleared until reset: it blocks the Startup/Armed monitor preflight
/// and makes the failure evaluator treat the mission as active (recovery.c).
/// Every 500 ms heartbeat must therefore reach the radio, keeping a loss
/// margin of 5 consecutive heartbeats; stale ones may be shed only behind a
/// fresher one.
#[test]
fn radio_keeps_the_full_heartbeat_cadence() {
    crate::telemetry_schema::initialize().unwrap();
    let clock = Arc::new(AtomicU64::new(1_000));
    let router_clock = clock.clone();
    let router = Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        Box::new(move || router_clock.load(Ordering::Acquire)),
    );
    let budget = Arc::new(TxQueueBudget::new_radio(2048, 256));
    let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    let cb = budget.clone();
    let side = router.add_side_packed_with_priority_and_options(
        "rocket_comms",
        move |bytes, priority| cb.try_send(&tx, priority, bytes),
        RouterSideOptions {
            reliable_enabled: false,
            ..Default::default()
        }
        .with_small_packet_transport(192),
    );
    router
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "FC",
                1,
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            )
            .unwrap(),
            side,
        )
        .unwrap();
    let classifier = RecoveryFrameClassifier::default();
    let mut heartbeats = Vec::new();
    for step in 0..10_000u64 {
        let now = 1_000 + step;
        clock.store(now, Ordering::Release);
        set_test_station_clock(Some(now));
        if step % 500 == 0 {
            let packet = Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &[
                    crate::telemetry_schema::endpoint("HEART_BEAT"),
                    crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
                ],
                "GS",
                now,
                Arc::from([]),
            )
            .unwrap();
            let _ = router.tx_queue(packet);
        }
        let _ = router.process_all_queues_with_timeout(0);
        while let Ok((priority, bytes)) = rx.try_recv() {
            classifier.classify(&bytes);
            if classifier.peek_type(&bytes) == Some(crate::telemetry_schema::data_type("HEARTBEAT"))
            {
                heartbeats.push(now);
            }
            budget.complete(priority, &bytes);
        }
    }
    set_test_station_clock(None);
    let gaps: Vec<u64> = heartbeats.windows(2).map(|w| w[1] - w[0]).collect();
    eprintln!("RADIO_HEARTBEATS {} gaps {gaps:?}", heartbeats.len());
    assert!(
        heartbeats.len() >= 19,
        "every 500 ms heartbeat: {heartbeats:?}"
    );
    assert!(
        gaps.iter().all(|gap| *gap <= 600),
        "loss margin of 5 inside the FC's 3 s timeout: {gaps:?}"
    );
}
/// A peer's DISCOVERY_SCHEMA request makes the station send its whole
/// schema: about 20 chunks of 192 bytes, four seconds of the radio share.
/// Chunks never change the compact-frame dictionary, so other frames may
/// pass them; a station heartbeat (FC timeout 3 s), time sync or telemetry
/// queued behind a schema transfer must not wait for all of it.
#[test]
fn schema_transfer_does_not_hold_frames_queued_behind_it() {
    crate::telemetry_schema::initialize().unwrap();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    for index in 0u16..20 {
        let chunk = crate::side_frame_test_support::chunk_of_len(77, index, 20, 192);
        budget.try_send(&tx, 254, &chunk).unwrap();
    }
    let heartbeat = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1,
            Arc::from([]),
        )
        .unwrap(),
    )
    .to_vec();
    budget.try_send(&tx, 253, &heartbeat).unwrap();
    // Drain at the 25% share of 32 kbit/s: 1 byte per ms.
    let mut credit = 0.0f64;
    let mut backlog = WireBacklog::new(true);
    let mut heartbeat_at = None;
    let mut chunks_written = Vec::new();
    for now in 0..6_000u64 {
        let mut drain = 256;
        backlog.refill(&mut rx, &mut drain);
        credit = (credit + 1.0).min(256.0);
        loop {
            let selection = backlog.selection_state();
            let Some((priority, bytes)) = backlog.pop() else {
                break;
            };
            let cost = (bytes.len() + 16) as f64;
            if cost > credit {
                backlog.restore_selected(selection, (priority, bytes), None);
                break;
            }
            credit -= cost;
            if bytes == heartbeat && heartbeat_at.is_none() {
                heartbeat_at = Some(now);
            }
            if let Some(index) = crate::side_frame_test_support::chunk_index(&bytes) {
                chunks_written.push(index);
            }
            budget.complete(priority, &bytes);
        }
    }
    eprintln!("HEARTBEAT_BEHIND_SCHEMA_MS {heartbeat_at:?} chunks {chunks_written:?}");
    assert!(
        heartbeat_at.is_some_and(|ms| ms < 1_000),
        "heartbeat waited {heartbeat_at:?} ms"
    );
    assert_eq!(
        chunks_written,
        (0..20).collect::<Vec<_>>(),
        "the schema still completes, in order"
    );
}
/// MANAGED_VARIABLE_REQUEST was excluded from the park, and nothing may pass
/// a parked frame, so on a busy radio every request was refused on every
/// router pass and never sent (faithful simulation: 0 sent, about 230
/// refusals/s, the largest remaining spin). Within its rate share it now
/// queues behind the parked frames like any other ordinary frame.
#[test]
fn managed_variable_request_is_not_starved_by_parked_frames() {
    use sedsnet::config::{DataEndpoint, DataType};
    let request = serialize::pack_packet(
        &Packet::new(
            DataType::ManagedVariableRequest,
            &[DataEndpoint::Discovery],
            "GS",
            1,
            Arc::from(vec![1u8; 4]),
        )
        .unwrap(),
    )
    .to_vec();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    budget.try_send(&tx, 0, &[1; 200]).unwrap();
    budget.try_send(&tx, 0, &[2; 100]).unwrap();
    assert_eq!(budget.diagnostics()["parked_frames"], 1);
    budget
        .try_send(&tx, 254, &request)
        .expect("a request within its share is accepted");
    let mut written = Vec::new();
    while let Ok((p, f)) = rx.try_recv() {
        budget.complete(p, &f);
        written.push(f);
        while let Ok((p, f)) = rx.try_recv() {
            budget.complete(p, &f);
            written.push(f);
        }
    }
    assert!(
        written.iter().any(|f| *f == request),
        "the request reaches the writer"
    );
}
/// The RFD modem already arbitrates the air (ASYNC, LBT, its own copies).
/// Host pacing only has to keep the 4 KiB modem buffer from overflowing
/// (no RTS/CTS), so with the default profile one host alone may use the
/// modem's whole serial-to-air drain rate (usable_air_bps, measured on the
/// bench with S5=0). Before, the GS held itself to a 25% share
/// with 100 ms bursts and 55 ms gaps (about 620 B/s of receipts) and the RF
/// to 35%, each reserving airtime the other was not using.
#[test]
fn one_host_alone_can_use_the_modem_drain_rate() {
    crate::telemetry_schema::initialize().unwrap();
    let profile = crate::comms::rfd_profile::Profile::parse(include_bytes!(
        "../../../comms/rfd-profile.json"
    ))
    .unwrap();
    // S5=0 bench pair (2026-11-10, scripts/rfd_link_test.py): one-way 2.9 KB/s
    // lost 0.5% and 5.8 KB/s lost 6%, well under air_bps/8; the profile's
    // usable_air_bps is that measured drain.
    let drain = (profile.modem.air_bps / (1 + profile.modem.broadcast_retries))
        .min(profile.transport.usable_air_bps)
        / 8;
    let cap = crate::comms::rfd_capacity::Capacity::from_defaults(
        115200,
        crate::comms::rfd_capacity::Defaults {
            air_bps: profile.transport.usable_air_bps,
            overhead_bytes: profile.transport.frame_overhead_bytes,
            packet_burst_ms: profile.transport.packet_burst_ms,
            packet_gap_ms: profile.transport.packet_gap_ms,
            host_share_percent: profile.transport.host_default_share_percent,
        },
    );
    let (frames, bytes) = capacity_rate(cap, true);
    // Air bytes include the per-frame modem overhead the pacing charges.
    let air = bytes + frames * profile.transport.frame_overhead_bytes as f64;
    eprintln!("ONE_HOST_RATE frames/s {frames:.1} B/s {bytes:.0} air B/s {air:.0} drain {drain}");
    assert!(
        air >= drain as f64 * 0.7,
        "one host uses at least 70% of the {drain} B/s drain: {air:.0} B/s"
    );
    assert!(
        air <= drain as f64,
        "and never more than the modem can drain: {air:.0} B/s"
    );
}
/// A retry of a frame whose identical bytes are still waiting for the writer
/// (a reliable retransmission, or a command the router offers again) was
/// refused on every router pass until the first copy was written: on the
/// bench Pi 24k duplicate_command refusals. The copy already waiting carries
/// the same bytes first, so the retry is accepted and dropped.
#[test]
fn identical_retry_of_a_waiting_frame_is_coalesced_not_refused() {
    crate::telemetry_schema::initialize().unwrap();
    let command = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
            "GS",
            1,
            Arc::from([1_u8]),
        )
        .unwrap(),
    )
    .to_vec();
    let telemetry = vec![5u8; 60];
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    budget.try_send(&tx, 16, &command).unwrap();
    // Fill the ordinary allowance so the next frame parks.
    budget.try_send(&tx, 0, &[1; 250]).unwrap();
    budget.try_send(&tx, 0, &telemetry).unwrap();
    assert_eq!(budget.diagnostics()["parked_frames"], 1);
    for _ in 0..100 {
        budget
            .try_send(&tx, 16, &command)
            .expect("a command retry is not refused");
        budget
            .try_send(&tx, 0, &telemetry)
            .expect("a retry of a parked frame is not refused");
    }
    let d = budget.diagnostics();
    assert_eq!(d["refusals"]["duplicate_command"], 0);
    assert_eq!(d["parked_frames"], 1, "the parked copy is not duplicated");
    let mut written = Vec::new();
    while let Ok((p, f)) = rx.try_recv() {
        budget.complete(p, &f);
        written.push(f);
    }
    assert_eq!(written.iter().filter(|f| **f == command).count(), 1);
    assert_eq!(written.iter().filter(|f| **f == telemetry).count(), 1);
    // Once written, the same bytes are a new transmission again.
    budget.try_send(&tx, 16, &command).unwrap();
    assert_eq!(rx.try_recv().unwrap().1, command);
}
/// The large-frame reservation made every smaller ordinary frame leave room
/// for a refused large one. With the radio park every frame the writer cannot
/// take yet waits in order, so the reservation only ever refused offers:
/// 157k large_frame_reservation refusals on the bench Pi. The radio has no
/// reservation; nothing is refused for one.
#[test]
fn radio_never_refuses_for_a_large_frame_reservation() {
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    budget.try_send(&tx, 0, &[1; 250]).unwrap();
    // Fill the park with frames that cannot be shed (schema chunks).
    let mut transfer = 0u32;
    loop {
        let chunk = crate::side_frame_test_support::chunk_of_len(transfer, 1, 2, 1000);
        transfer += 1;
        if budget.try_send(&tx, 254, &chunk).is_err() {
            break;
        }
    }
    // Top the park up with short frames until it takes no more.
    for k in 0u32.. {
        let mut filler = vec![9u8; 8];
        filler[..4].copy_from_slice(&k.to_le_bytes());
        if budget.try_send(&tx, 0, &filler).is_err() {
            break;
        }
    }
    // A starving frame and then short frames meet the full park.
    let _ = budget.try_send(&tx, 0, &[2; 200]);
    for n in 0..50u8 {
        let _ = budget.try_send(&tx, 0, &[3, n, 0, 0, 0, 0, 0, 0]);
    }
    assert_eq!(
        budget.diagnostics()["refusals"]["large_frame_reservation"],
        0
    );
    assert!(
        budget.large_waiter.lock().unwrap().is_none(),
        "no reservation is held"
    );
    drop(rx);
}
/// Both modems share one half-duplex air channel. Each host paces only its own
/// UART, just under one modem's drain rate. When both hosts are busy at once
/// (a schema transfer from the GS while the RF streams telemetry), each modem
/// only gets part of the air; without RTS/CTS its 4 KiB buffer must not
/// overflow, and receipts, time sync and commands must still reach the air
/// within 1 s. Each host hears the other's packets (broadcast), so the air
/// they use is visible to it.
struct SharedAirHost {
    cap: crate::comms::rfd_capacity::Capacity,
    heard: crate::comms::rfd_capacity::HeardAir,
    wire: crate::comms::virtual_uart::WireDrain,
    /// Bytes in the modem buffer, oldest first: (remaining, created, priority).
    modem: std::collections::VecDeque<(usize, u64, bool)>,
    modem_bytes: usize,
    peak: usize,
    overflowed: usize,
    priority_waiting: std::collections::VecDeque<u64>,
    priority_worst_ms: u64,
    bulk_delivered: usize,
    bulk: bool,
}
fn shared_air_run(a_bulk: bool, b_bulk: bool) -> [SharedAirHost; 2] {
    const MODEM_BUFFER: usize = 4096;
    const AIR_PACKET: usize = 256;
    let profile = crate::comms::rfd_profile::Profile::parse(include_bytes!(
        "../../../comms/rfd-profile.json"
    ))
    .unwrap();
    let copies = 1 + profile.modem.broadcast_retries;
    let overhead = profile.transport.frame_overhead_bytes as usize;
    let air_bits_per_ms = profile.modem.air_bps / 1000;
    let new_host = |bulk| SharedAirHost {
        cap: crate::comms::rfd_capacity::Capacity::from_defaults(
            115200,
            crate::comms::rfd_capacity::Defaults {
                air_bps: profile.transport.usable_air_bps,
                overhead_bytes: profile.transport.frame_overhead_bytes,
                packet_burst_ms: profile.transport.packet_burst_ms,
                packet_gap_ms: profile.transport.packet_gap_ms,
                host_share_percent: profile.transport.host_default_share_percent,
            },
        ),
        heard: Default::default(),
        wire: Default::default(),
        modem: Default::default(),
        modem_bytes: 0,
        peak: 0,
        overflowed: 0,
        priority_waiting: Default::default(),
        priority_worst_ms: 0,
        bulk_delivered: 0,
        bulk,
    };
    let mut hosts = [new_host(a_bulk), new_host(b_bulk)];
    let wall = std::time::Instant::now();
    let mut air_free_at = 0u64;
    let mut turn = 0usize;
    for now in 0..20_000u64 {
        // The air: one packet at a time, modems alternate when both hold data.
        if now >= air_free_at {
            let order = [turn, 1 - turn];
            if let Some(&tx) = order.iter().find(|&&i| hosts[i].modem_bytes > 0) {
                turn = 1 - tx;
                let mut take = AIR_PACKET.min(hosts[tx].modem_bytes);
                let sent = take;
                while take > 0 {
                    let front = hosts[tx].modem.front_mut().unwrap();
                    let part = take.min(front.0);
                    front.0 -= part;
                    take -= part;
                    if front.0 == 0 {
                        let (_, created, priority) = hosts[tx].modem.pop_front().unwrap();
                        if priority {
                            let host = &mut hosts[tx];
                            host.priority_worst_ms = host.priority_worst_ms.max(now - created);
                        }
                    }
                }
                hosts[tx].modem_bytes -= sent;
                hosts[tx].bulk_delivered += sent;
                let air_ms = (copies as usize * (sent + overhead) * 8)
                    .div_ceil(air_bits_per_ms as usize) as u64;
                air_free_at = now + air_ms.max(1);
                // The other host's modem hears the first copy.
                let other = &mut hosts[1 - tx];
                other
                    .heard
                    .charge(&mut other.cap, wall, Some(now), (sent + overhead) as u64);
            }
        }
        for host in hosts.iter_mut() {
            // A receipt, time sync or command every 100 ms.
            if now % 100 == 0 {
                host.priority_waiting.push_back(now);
            }
            if !host.wire.ready(now) {
                continue;
            }
            let (len, created, priority) = if let Some(&created) = host.priority_waiting.front() {
                (60usize, created, true)
            } else if host.bulk {
                (200, now, false)
            } else {
                continue;
            };
            if !host.cap.ready_for(wall, Some(now), priority) {
                continue;
            }
            if priority {
                host.priority_waiting.pop_front();
            }
            host.cap.committed(wall, Some(now), len);
            host.wire.committed(now, len, 115200);
            host.cap.drained_virtual(host.wire.stop_us());
            if host.modem_bytes + len > MODEM_BUFFER {
                host.overflowed += len;
                continue;
            }
            host.modem.push_back((len, created, priority));
            host.modem_bytes += len;
            host.peak = host.peak.max(host.modem_bytes);
        }
    }
    for host in hosts.iter_mut() {
        if let Some(&created) = host.priority_waiting.front() {
            host.priority_worst_ms = host.priority_worst_ms.max(20_000 - created);
        }
    }
    hosts
}
#[test]
fn both_hosts_saturated_never_overflow_a_modem_and_keep_priority_frames_under_1s() {
    for (a_bulk, b_bulk) in [(true, true), (false, true), (true, false)] {
        let hosts = shared_air_run(a_bulk, b_bulk);
        for (index, host) in hosts.iter().enumerate() {
            eprintln!(
                "SHARED_AIR bulk=({a_bulk},{b_bulk}) host {index}: peak {} B overflowed {} B priority worst {} ms delivered {} B/s",
                host.peak,
                host.overflowed,
                host.priority_worst_ms,
                host.bulk_delivered / 20
            );
            assert_eq!(
                host.overflowed, 0,
                "host {index} overflowed its modem (bulk {a_bulk},{b_bulk})"
            );
            assert!(
                host.priority_worst_ms < 1_000,
                "host {index} priority frames waited {} ms",
                host.priority_worst_ms
            );
            if host.bulk {
                assert!(
                    host.bulk_delivered / 20 >= 800,
                    "a busy host keeps a fair part of the air: {} B/s",
                    host.bulk_delivered / 20
                );
            }
        }
    }
}
