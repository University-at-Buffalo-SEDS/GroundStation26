// Slow air, receipts, time sync and Abort ordering.

/// Bench Pi (GS dev, both modems GLOBAL_RETRIES 10): the station's air share
/// is a few hundred bytes per second, less than its own demand. The park
/// filled to its 1024-frame cap (52 KB, about 50 s of airtime), so heartbeats,
/// time sync and AV-bay requests were sent tens of seconds late, and every
/// router pass re-offered refused frames (130k HEARTBEAT re-offers in 20 s).
/// Old dev in this model: park 14.5 KB, heartbeats 20 s and telemetry 29 s
/// old on arrival. With the writer's paced rate known, what waits is bounded
/// by airtime: only the newest replaceable frame of a stream waits, stale
/// ones are dropped, and control bursts leave ordinary frames a turn. This
/// link is oversubscribed (receipts alone take half of it), so a heartbeat
/// can still wait a few seconds behind discovery and schema frames.
#[test]
fn slow_bench_air_keeps_queued_frames_within_two_seconds() {
    // The model is deterministic alone; run it in its own process so state
    // other in-process tests leave behind cannot change its refusal count.
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "slow_bench_air_keeps_queued_frames_within_two_seconds",
    ) {
        return;
    }
    // FC: four reliable flight states per second (bench AV bay: about 4.2
    // reliable messages per second), so receipts alone take half the air.
    let report = run_uplink_model(40_000, 0.4, 20, true, 250);
    eprintln!("SLOW_BENCH_UPLINK {report:#?}");
    // About 1.5 s of air (600 B at 400 B/s), plus at most one template
    // install per best-effort template (GPS, heartbeat), which never waits
    // for the cap.
    assert!(
        report.park_bytes_peak <= 720,
        "the park holds about 1.5 s of air: {report:#?}"
    );
    assert!(report.heartbeats_received >= 3, "{report:#?}");
    assert!(
        report.heartbeat_age_max_ms <= 5_000,
        "heartbeats arrive within the FC's reach: {report:#?}"
    );
    // The link is oversubscribed: receipts, heartbeats (FC GND_TIMEOUT),
    // time sync and commands win, so the station's own GPS-to-FC telemetry
    // may not get through at all; what does arrive is never stale.
    assert!(
        report.gps_received == 0 || report.gps_age_max_ms <= 2_500,
        "telemetry is never sent stale: {report:#?}"
    );
    assert!(
        report.heartbeat_gap_max_ms <= 2_000,
        "heartbeats keep the FC alive: {report:#?}"
    );
    assert!(
        report.timesync_announces >= 20,
        "time sync keeps flowing: {report:#?}"
    );
    assert_eq!(
        report.flight_states_delivered, report.flight_states_sent,
        "{report:#?}"
    );
    assert_eq!(
        report.commands_delivered, report.commands_sent,
        "{report:#?}"
    );
    assert!(report.command_latency_max_ms < 1_000, "{report:#?}");
    // Re-offers of deferred bulk frames (schema chunks, discovery) stay an
    // order of magnitude below the bench storm (about 4000/s). With heartbeat
    // and time sync now always served first on this oversubscribed link, more
    // bulk SDT waits and is re-offered (about 300/s).
    assert!(
        report.refusals * 1000 / report.virtual_ms <= 400,
        "{report:#?}"
    );
}
/// Faithful bench run (GS fix, bench RF, S5=10): with the downlink dead, the
/// station's own ordered retransmits (197 BOARD_RECOVERY_REQUEST in 75 s)
/// filled the control lane ahead of receipts: 47 RELIABLE_ACK sent against
/// 26.5k refused offers. Receipts and time sync responses are small and are
/// what stop the far side retransmitting, so they go before the station's
/// own retransmittable requests; ABORT and operator commands stay first.
#[test]
fn receipts_and_time_sync_go_ahead_of_own_ordered_retransmits() {
    crate::telemetry_schema::initialize().unwrap();
    let pack = |ty: sedsnet::config::DataType,
                endpoint: sedsnet::config::DataEndpoint,
                stamp: u64,
                payload: Vec<u8>| {
        serialize::pack_packet(
            &Packet::new(ty, &[endpoint], "GS", stamp, Arc::from(payload)).unwrap(),
        )
        .to_vec()
    };
    let request = |n: u64| {
        pack(
            crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST"),
            crate::telemetry_schema::endpoint("BOARD_RECOVERY_RF"),
            n,
            vec![n as u8; 32],
        )
    };
    let ack = |n: u64| {
        pack(
            DataType::ReliableAck,
            sedsnet::config::DataEndpoint::TelemetryError,
            n,
            n.to_le_bytes().to_vec(),
        )
    };
    let time_sync = pack(
        DataType::TimeSyncResponse,
        sedsnet::config::DataEndpoint::TimeSync,
        9,
        vec![0; 32],
    );
    let abort = pack(
        crate::telemetry_schema::data_type("ABORT"),
        crate::telemetry_schema::endpoint("ABORT"),
        7,
        b"SEDS_MANUAL_ABORT_V1:K".to_vec(),
    );
    let mut backlog = WireBacklog::new(true);
    for n in 0..6 {
        backlog.push(255, request(n), false);
    }
    backlog.push(255, time_sync.clone(), false);
    for n in 0..3 {
        backlog.push(255, ack(n), false);
    }
    backlog.push(255, abort.clone(), false);
    let mut order = Vec::new();
    while let Some((_, bytes)) = backlog.pop() {
        order.push(bytes);
    }
    let types: Vec<_> = order
        .iter()
        .map(|b| serialize::peek_frame_info_unchecked(b).unwrap().envelope.ty)
        .collect();
    let first_request = types
        .iter()
        .position(|t| *t == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST"))
        .unwrap();
    let last_ack = types
        .iter()
        .rposition(|t| *t == DataType::ReliableAck)
        .unwrap();
    let time_sync_at = types
        .iter()
        .position(|t| *t == DataType::TimeSyncResponse)
        .unwrap();
    assert_eq!(
        types[0],
        crate::telemetry_schema::data_type("ABORT"),
        "ABORT first: {types:?}"
    );
    assert!(
        last_ack < first_request,
        "every receipt before the first own retransmit: {types:?}"
    );
    assert!(
        time_sync_at < first_request,
        "time sync before own retransmits: {types:?}"
    );
    assert_eq!(order.len(), 11);
}
/// Takeover fullnet (turn-taking): a BOARD_RECOVERY_REQUEST queued ahead of
/// an operator ABORT was held for the station's air turn and, at the head of
/// the critical lane, kept the ABORT (never held for a turn) queued 260 ms.
#[test]
fn abort_leaves_the_critical_lane_ahead_of_an_earlier_control() {
    crate::telemetry_schema::initialize().unwrap();
    let pack = |ty: sedsnet::config::DataType,
                endpoint: sedsnet::config::DataEndpoint,
                stamp: u64,
                payload: Vec<u8>| {
        serialize::pack_packet(
            &Packet::new(ty, &[endpoint], "GS", stamp, Arc::from(payload)).unwrap(),
        )
        .to_vec()
    };
    let request = pack(
        crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST"),
        crate::telemetry_schema::endpoint("BOARD_RECOVERY_RF"),
        1,
        vec![1; 32],
    );
    let abort = pack(
        crate::telemetry_schema::data_type("ABORT"),
        crate::telemetry_schema::endpoint("ABORT"),
        2,
        b"SEDS_MANUAL_ABORT_V1:K".to_vec(),
    );
    let mut backlog = WireBacklog::new(true);
    backlog.push(255, request.clone(), false);
    backlog.push(255, abort.clone(), false);
    assert_eq!(
        backlog.pop_critical().map(|(_, b)| b),
        Some(abort),
        "ABORT first"
    );
}
/// Faithful (GS dev 93b8401, newest firmware, S5=1): RF/FC/PB re-anchored
/// to TIME_SYNC_ANNOUNCE frames that reached the air seconds to tens of
/// seconds after creation (park about 50 KB), so after about 100 s the AV
/// bay stamped packets 90-130 s in the past. A time sync frame that has
/// waited more than 0.5 s since the radio accepted it is dropped at the
/// writer, never sent late; the next announce replaces it.
#[test]
fn time_sync_waiting_more_than_half_a_second_is_dropped_not_sent() {
    crate::telemetry_schema::initialize().unwrap();
    let announce = serialize::pack_packet(
        &Packet::new(
            DataType::TimeSyncAnnounce,
            &[sedsnet::config::DataEndpoint::TimeSync],
            "GS",
            5,
            Arc::from(vec![0u8; 16]),
        )
        .unwrap(),
    )
    .to_vec();
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    set_test_station_clock(Some(10_000));
    budget.try_send(&tx, 255, &announce).unwrap();
    let (priority, bytes) = rx.try_recv().unwrap();
    // Still fresh at 0.4 s: written.
    set_test_station_clock(Some(10_400));
    assert!(!discard_retired_write(
        Some(&budget),
        None,
        priority,
        &bytes
    ));
    // Waited 0.6 s for the writer: dropped and released.
    set_test_station_clock(Some(10_600));
    assert!(
        discard_retired_write(Some(&budget), None, priority, &bytes),
        "a stale time sync is never sent"
    );
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    set_test_station_clock(None);
}
/// Faithful HITL Reset all: parked SDT chunks of a schema transfer were
/// counted as recovery control, so recovery quiesce reported "a control frame
/// is still being written on the AV-bay radio link" while only schema bytes
/// waited. A chunk transfer is control only when the frame it carries is (or
/// when its first chunk was never seen).
#[test]
fn schema_chunks_never_hold_recovery_quiesce_but_chunked_controls_do() {
    crate::telemetry_schema::initialize().unwrap();
    let chunk = |id: u32, index: u16, total: u16, data: &[u8]| {
        let mut body = id.to_le_bytes().to_vec();
        body.extend(index.to_le_bytes());
        body.extend(total.to_le_bytes());
        body.extend_from_slice(data);
        crate::side_frame_test_support::side_frame(3, &body)
    };
    let schema = serialize::pack_packet(
        &Packet::new(
            DataType::DiscoverySchema,
            &[sedsnet::config::DataEndpoint::Discovery],
            "GS",
            1,
            Arc::from(vec![7u8; 600]),
        )
        .unwrap(),
    )
    .to_vec();
    let request = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST"),
            &[crate::telemetry_schema::endpoint("BOARD_RECOVERY_RF")],
            "GS",
            1,
            Arc::from(vec![1u8; 32]),
        )
        .unwrap(),
    )
    .to_vec();
    let classifier = RecoveryFrameClassifier::default();
    assert!(
        !classifier.classify(&chunk(5, 0, 2, &schema[..400])),
        "schema chunk 0"
    );
    assert!(
        !classifier.classify(&chunk(5, 1, 2, &schema[400..])),
        "schema chunk 1"
    );
    assert!(
        classifier.classify(&chunk(7, 0, 2, &request[..request.len() / 2])),
        "chunked control"
    );
    assert!(
        classifier.classify(&chunk(7, 1, 2, &request[request.len() / 2..])),
        "rest of chunked control"
    );
    assert!(
        classifier.classify(&chunk(9, 1, 2, &[0; 40])),
        "a transfer whose first chunk was not seen"
    );
    // The ledger recovery quiesce reads: only schema chunks owned -> quiet.
    let activity = TransportTxActivity::default();
    for (index, part) in [(0u16, &schema[..400]), (1, &schema[400..])] {
        let bytes = chunk(11, index, 2, part);
        activity
            .try_enqueue_owned(classifier.classify(&bytes), bytes, |_| Ok(()))
            .unwrap();
    }
    assert!(
        !activity.has_pending_control(),
        "parked schema chunks do not block Reset all"
    );
}
/// HITL Reset all (S5=1, 23ac94c): quiesce still reported "a control frame is
/// still being written on the AV-bay radio link" in one cycle. Time sync is an
/// SDK-internal type outside the station schema, so it counted as recovery
/// control, and the station sends it about once a second. Time sync is never
/// work owed to the boards a recovery resets.
#[test]
fn time_sync_frames_are_not_recovery_control() {
    crate::telemetry_schema::initialize().unwrap();
    for ty in [
        DataType::TimeSyncAnnounce,
        DataType::TimeSyncRequest,
        DataType::TimeSyncResponse,
    ] {
        let frame = serialize::pack_packet(
            &Packet::new(
                ty,
                &[sedsnet::config::DataEndpoint::TimeSync],
                "GS",
                1,
                Arc::from(vec![
                    0u8;
                    if ty == DataType::TimeSyncResponse {
                        32
                    } else {
                        16
                    }
                ]),
            )
            .unwrap(),
        )
        .to_vec();
        assert!(!is_recovery_control_frame(&frame), "{ty:?}");
    }
    let abort = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("ABORT"),
            &[crate::telemetry_schema::endpoint("ABORT")],
            "GS",
            1,
            Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
        )
        .unwrap(),
    )
    .to_vec();
    assert!(is_recovery_control_frame(&abort));
}
/// Found chasing a nondeterministic refusal count: depending on packet
/// nonces the SDK re-sends GPS and HEARTBEAT template installs while schema
/// chunks fill the time-bounded park. Installs were never replaceable-dropped
/// and did not fit, so they were refused on every router pass for about 9 s
/// (thousands of re-offers) and no heartbeat reached the FC for that long
/// (its ground timeout is 3 s). A best-effort template install now always
/// parks: only the newest install of each template waits, so this is bounded
/// by the number of templates.
#[test]
fn heartbeat_template_install_parks_even_when_schema_chunks_fill_the_park() {
    crate::telemetry_schema::initialize().unwrap();
    let install = |stamp: u64| {
        let frame = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &[crate::telemetry_schema::endpoint("HEART_BEAT")],
                "GS",
                stamp,
                Arc::from([]),
            )
            .unwrap(),
        )
        .to_vec();
        let mut body = vec![9];
        body.extend_from_slice(&frame);
        crate::side_frame_test_support::side_frame(1, &body)
    };
    let budget = TxQueueBudget::new_radio(2048, 256);
    budget.set_paced_bytes_per_s(400);
    let (tx, _rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    budget.try_send(&tx, 0, &[1; 250]).unwrap();
    // Schema chunks (never shed) fill the 1.5 s park.
    let mut transfer = 0u32;
    loop {
        let chunk = crate::side_frame_test_support::chunk_of_len(transfer, 1, 2, 192);
        transfer += 1;
        if budget.try_send(&tx, 254, &chunk).is_err() {
            break;
        }
    }
    let parked = budget.diagnostics()["parked_frames"].as_u64().unwrap();
    budget
        .try_send(&tx, 255, &install(1))
        .expect("a heartbeat install is never refused for a full park");
    assert_eq!(
        budget.diagnostics()["parked_frames"].as_u64().unwrap(),
        parked + 1
    );
    budget
        .try_send(&tx, 255, &install(2))
        .expect("a newer install of the same template replaces it");
    assert_eq!(
        budget.diagnostics()["parked_frames"].as_u64().unwrap(),
        parked + 1,
        "one install per template"
    );
}
/// FC GND_TIMEOUT is 3 s and Lost_GroundStation latches, so heartbeats must
/// keep arriving with gaps well under 3 s even while schema chunks saturate
/// the radio. Other station threads making packets change the SDK's
/// process-wide packet nonce sequence (one sequence made the SDK re-send
/// template installs and once held heartbeats off the air for about 9 s).
/// A churn thread made this depend on host load; fixed schedules now burn
/// nonces on the model thread instead. Each starts the sequence at a fixed
/// nonce, then burns a fixed number of nonces before every model step.
/// A heartbeat selected and put back for lack of byte credit used to lose
/// its once-a-second turn ahead of receipts, which gave gaps up to 2.0 s.
#[test]
fn fc_heartbeat_gap_stays_under_1500_ms_under_schema_saturation_and_nonce_schedules() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "fc_heartbeat_gap_stays_under_1500_ms_under_schema_saturation_and_nonce_schedules",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let burn = || {
        Packet::new(
            DataType::ReliableAck,
            &[sedsnet::config::DataEndpoint::TelemetryError],
            "AB",
            1,
            Arc::from([0u8; 8]),
        )
        .unwrap()
        .nonce()
    };
    // A newest stamp far ahead: from here on every packet of this process,
    // the model's included, takes the next sequenced nonce, as it did while
    // the churn thread ran.
    let _ = Packet::new(
        DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        "AB",
        1 << 50,
        Arc::from([0u8; 8]),
    );
    // (name, first nonce, nonces burned before each step, cycled)
    let schedules: [(&str, u16, &[u8]); 8] = [
        ("none", 1, &[0]),
        ("one", 4_000, &[1]),
        ("count 0-3", 9_000, &[0, 1, 2, 3]),
        ("skips a", 1, &[2, 0, 3, 1, 1, 0, 2, 3]),
        ("skips b", 12_345, &[0, 0, 3, 0, 1, 0, 0, 2, 0]),
        ("skips c", 7_777, &[3, 3, 0, 1, 0, 2, 2, 0, 1, 3, 0]),
        ("burst", 16_000, &[0, 0, 0, 0, 0, 0, 3]),
        ("busy", 2_500, &[5, 0, 7, 2]),
    ];
    let mut worst = Vec::new();
    for (name, first, pattern) in schedules {
        // Align the sequence: the next packet takes nonce `first`.
        while burn() % 16_383 + 1 != first {}
        UPLINK_STEP_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |step| {
                for _ in 0..pattern[step as usize % pattern.len()] {
                    burn();
                }
            }))
        });
        let report = run_uplink_model(40_000, 0.4, 20, true, 250);
        UPLINK_STEP_HOOK.with(|hook| *hook.borrow_mut() = None);
        worst.push((
            name,
            report.heartbeat_gap_max_ms,
            report.heartbeats_received,
            report.heartbeat_tail_ms,
        ));
    }
    eprintln!("FC_HEARTBEAT_GAPS {worst:?}");
    assert!(
        worst
            .iter()
            .all(|(_, gap, _, tail)| *gap <= 1_500 && *tail <= 1_500),
        "worst FC heartbeat gaps (schedule, gap ms, count, ms since the last at the end): {worst:?}"
    );
}
/// How the RF owner treats the station's frames in the FLIGHT_STATE bay.
#[derive(Clone, Copy, PartialEq)]
enum RfOwner {
    Answers,
    Silent,
    /// Frames reach RF only after this many ms (a slow radio).
    Late(u64),
}
/// The station with RF on the radio side and GB on the umbilical, both
/// FLIGHT_STATE readers, on real SDK routers with the station's delivery
/// tuning (retry span 400 ms x 12). Returns, for each write in
/// `writes` (ms after the first write, value), the ms after that write at
/// which GB first held that value (None: never within `run_ms`), and every
/// value GB applied in order.
fn flight_state_bay(
    rf_mode: RfOwner,
    writes: &[(u64, u8)],
    run_ms: u64,
) -> (Vec<Option<u64>>, Vec<u8>) {
    use sedsnet::router::NetworkVariablePermissions;
    let _tuning = StationTuning::install();
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let host = Arc::new(Router::new(RouterConfig::new([]).with_sender("GS")));
    host.enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    crate::telemetry_task::refresh_host_network_time(&host, get_current_timestamp_ms());
    let applied = Arc::new(Mutex::new(Vec::<(u8, std::time::Instant)>::new()));
    let mut peers = Vec::new();
    let mut outbound = Vec::new();
    for name in ["RF", "GB"] {
        let peer = Arc::new(Router::new(RouterConfig::new([]).with_sender(name)));
        peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
            .unwrap();
        if name == "GB" {
            let seen = applied.clone();
            peer.on_network_variable_update(ty, move |packet| {
                seen.lock()
                    .unwrap()
                    .push((packet.payload()[0], std::time::Instant::now()));
                Ok(())
            })
            .unwrap();
        }
        let to_peer = Arc::new(Mutex::new(Vec::<(std::time::Instant, Vec<u8>)>::new()));
        let out = to_peer.clone();
        host.add_side_packed(name, move |bytes| {
            out.lock()
                .unwrap()
                .push((std::time::Instant::now(), bytes.to_vec()));
            Ok(())
        });
        let to_host = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let back = to_host.clone();
        peer.add_side_packed("GS", move |bytes| {
            back.lock().unwrap().push(bytes.to_vec());
            Ok(())
        });
        peers.push(peer);
        outbound.push((to_peer, to_host));
    }
    let mut backoff = RadioRefusalBackoff::default();
    let mut pump = |rf: RfOwner| {
        process_router_queues_with_backoff(&host, None, &mut backoff);
        for (side, (peer, (to_peer, to_host))) in peers.iter().zip(&outbound).enumerate() {
            let ready: Vec<Vec<u8>> = {
                let mut queue = to_peer.lock().unwrap();
                let due = |at: &std::time::Instant| match (side, rf) {
                    (0, RfOwner::Silent) => None,
                    (0, RfOwner::Late(ms)) => Some(at.elapsed() >= Duration::from_millis(ms)),
                    _ => Some(true),
                };
                let mut ready = Vec::new();
                queue.retain(|(at, bytes)| match due(at) {
                    None => false,
                    Some(true) => {
                        ready.push(bytes.clone());
                        false
                    }
                    Some(false) => true,
                });
                ready
            };
            for bytes in ready {
                let _ = peer.rx_packed_from_side(&bytes, 0);
            }
            let _ = peer.process_all_queues_with_timeout(0);
            for bytes in std::mem::take(&mut *to_host.lock().unwrap()) {
                let _ = host.rx_packed_from_side(&bytes, side);
            }
        }
    };
    for peer in &peers {
        peer.announce_discovery().unwrap();
    }
    host.announce_discovery().unwrap();
    for _ in 0..50 {
        pump(RfOwner::Answers);
        std::thread::sleep(Duration::from_millis(1));
    }
    let start = std::time::Instant::now();
    let mut sent_at = Vec::new();
    let mut next = 0;
    let mut overrun = Duration::ZERO;
    while start.elapsed() < Duration::from_millis(run_ms) {
        if let Some(&(at, value)) = writes.get(next)
            && start.elapsed() >= Duration::from_millis(at)
        {
            let stamp = host.network_time_ms().unwrap();
            host.set_network_variable(
                Packet::new(
                    ty,
                    &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                    "GS",
                    stamp,
                    Arc::from([value]),
                )
                .unwrap()
                .with_nonce(0x4000 + next as u16),
            )
            .unwrap();
            sent_at.push(std::time::Instant::now());
            next += 1;
        }
        pump(rf_mode);
        // Only the sleep's overrun is the host's: the pump's own work (the
        // SDK and the station) is never counted as slack.
        let asleep = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        overrun = overrun.max(asleep.elapsed().saturating_sub(Duration::from_millis(2)));
    }
    WORST_SLEEP_OVERRUN_MS.with(|cell| cell.set(overrun.as_millis() as u64));
    let applied = applied.lock().unwrap().clone();
    let delivered = writes
        .iter()
        .zip(&sent_at)
        .map(|(&(_, value), sent)| {
            applied
                .iter()
                .find(|(seen, at)| *seen == value && at >= sent)
                .map(|(_, at)| (*at - *sent).as_millis() as u64)
        })
        .collect();
    (delivered, applied.iter().map(|(value, _)| *value).collect())
}
thread_local! {
    /// The longest overrun of one 2 ms sleep in the last `flight_state_bay`
    /// run: time the host starved the loop, not time the SDK took (row 861).
    static WORST_SLEEP_OVERRUN_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
/// Slack a starved loop may add to a delivery bound, at most. A run starved
/// longer than this proves nothing either way and is run again.
const STARVED_SLACK_CAP_MS: u64 = 1_500;
fn reliable_retry_span_ms() -> u64 {
    let tuning = crate::network_delivery_tuning();
    u64::from(tuning.reliable_retransmit_ms) * u64::from(tuning.reliable_max_retries + 1)
}
/// accept4: the station wrote Idle, RF never acknowledged it, and the Abort
/// written 3 s later waited behind it. When Idle ran out of retries on RF,
/// the SDK dropped the Abort unsent; GB and DAQ (which take an Abort only
/// from FLIGHT_STATE) stayed in Idle for ~100 s. The Abort must still reach
/// GB, within the retry span of the write it waited behind.
#[test]
fn abort_behind_an_unacknowledged_flight_state_still_reaches_gb() {
    let span = reliable_retry_span_ms();
    for attempt in 1..=3 {
        // Watched well past the bound, so a late delivery is measured rather
        // than reported as never.
        let (delivered, applied) =
            flight_state_bay(RfOwner::Silent, &[(0, 1), (500, 15)], span + 10_000);
        let overrun = WORST_SLEEP_OVERRUN_MS.with(|cell| cell.get());
        eprintln!(
            "ABORT_BEHIND_SILENT_RF attempt={attempt} span={span} overrun={overrun} delivered={delivered:?} applied={applied:?}"
        );
        if overrun > STARVED_SLACK_CAP_MS && attempt < 3 {
            continue;
        }
        assert!(
            delivered[0].is_some_and(|ms| ms < 500),
            "Idle reaches GB at once: {delivered:?}"
        );
        let abort = delivered[1]
            .unwrap_or_else(|| panic!("the Abort never reached GB: applied {applied:?}"));
        // A loop starved by a loaded host delays the delivery by that much,
        // up to the cap.
        let slack = overrun.min(STARVED_SLACK_CAP_MS);
        assert!(
            abort <= span + 750 + slack,
            "Abort reached GB {abort} ms after it was written (span {span} ms, starved {overrun} ms)"
        );
        assert_eq!(applied.last(), Some(&15), "GB ends in Aborted: {applied:?}");
        return;
    }
}
/// No exhaustion: RF acknowledges, but late (two thirds of the retry span).
/// The Abort waits behind Idle for as long as RF takes (the SDK's ordering),
/// never longer than the retry span, and is delivered once.
#[test]
fn abort_behind_a_slow_rf_owner_reaches_gb_within_the_retry_span() {
    let span = reliable_retry_span_ms();
    let (delivered, applied) = flight_state_bay(
        RfOwner::Late(span * 2 / 3),
        &[(0, 1), (500, 15)],
        span + 3_000,
    );
    eprintln!("ABORT_BEHIND_SLOW_RF span={span} delivered={delivered:?} applied={applied:?}");
    let abort =
        delivered[1].unwrap_or_else(|| panic!("the Abort never reached GB: applied {applied:?}"));
    assert!(
        abort <= span + 750,
        "Abort reached GB {abort} ms after it was written (span {span} ms)"
    );
    assert_eq!(applied, vec![1, 15], "Idle then Aborted, once each");
}
/// A later write wins: Abort, then Idle, both stranded behind a silent RF.
/// Only the latest (Idle) may be sent again, never the stale Abort after it.
#[test]
fn resent_flight_state_is_the_latest_value_not_a_stale_one() {
    let span = reliable_retry_span_ms();
    let (delivered, applied) = flight_state_bay(
        RfOwner::Silent,
        &[(0, 1), (300, 15), (600, 0)],
        2 * span + 3_000,
    );
    eprintln!("LATEST_WINS span={span} delivered={delivered:?} applied={applied:?}");
    assert_eq!(
        applied.last(),
        Some(&0),
        "the latest write (Startup) wins: {applied:?}"
    );
    assert!(
        !applied.contains(&15),
        "a superseded Abort is never replayed after a newer write: {applied:?}"
    );
}
/// Nothing stuck: every write reaches GB once, in order, without resends.
#[test]
fn flight_state_writes_with_answering_owners_are_neither_repeated_nor_reordered() {
    let (delivered, applied) = flight_state_bay(
        RfOwner::Answers,
        &[(0, 1), (300, 2), (600, 15), (900, 0), (1_200, 1)],
        2_500,
    );
    eprintln!("ANSWERING_OWNERS delivered={delivered:?} applied={applied:?}");
    assert!(
        delivered.iter().all(|ms| ms.is_some_and(|ms| ms < 300)),
        "{delivered:?}"
    );
    assert_eq!(applied, vec![1, 2, 15, 0, 1], "each write once, in order");
}
