#[test]
fn embedded_network_packets_do_not_require_a_zstd_decoder() {
    let _tuning = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(super::network_delivery_tuning()).unwrap();
    let payload: std::sync::Arc<[u8]> = vec![0; 4096].into();
    let packet = sedsnet::packet::Packet::new(
        sedsnet::config::DataType::DiscoverySchema,
        &[sedsnet::config::DataEndpoint::Discovery],
        "GS",
        1,
        payload.clone(),
    )
    .unwrap();
    let wire = sedsnet::wire_format::pack_packet(&packet);
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    assert_eq!(
        wire[0] & 0x01,
        0,
        "wire packet requires an embedded zstd decoder"
    );
    assert_eq!(
        sedsnet::wire_format::unpack_packet(&wire)
            .unwrap()
            .payload(),
        payload.as_ref()
    );
}

/// Discovery types (the test above) are never compressed whatever the
/// threshold, so that test cannot catch a station that compresses board
/// traffic. Every board builds SEDSnet with zstd and so advertises the
/// payload-compression link capability, yet none has the heap to run it
/// (decompression needs a ~96 KiB context; the largest board heap is
/// ~14 KiB). A compressed command is not decoded, not acknowledged and is
/// retransmitted until retries run out. Send an ordinary, compressible
/// board-bound command over the station's radio side options to a
/// codec-capable peer and require plain payloads on the air.
#[test]
fn board_bound_commands_stay_plain_to_a_codec_capable_board() {
    use std::collections::VecDeque;
    let _tuning = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(super::network_delivery_tuning()).unwrap();

    let ty = super::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST");
    let endpoint = super::telemetry_schema::endpoint("BOARD_RECOVERY_RF");
    let delivered = Arc::new(AtomicUsize::new(0));
    let seen = delivered.clone();
    let now = Arc::new(AtomicU64::new(1_000));
    let (gs_clock, rf_clock) = (now.clone(), now.clone());
    let to_rf: Arc<Mutex<VecDeque<Vec<u8>>>> = Default::default();
    let to_gs: Arc<Mutex<VecDeque<Vec<u8>>>> = Default::default();
    let gs = sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
        Box::new(move || gs_clock.load(Ordering::Relaxed)),
    );
    let rf = sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([EndpointHandler::new_packet_handler(
            endpoint,
            move |_packet: &Packet| {
                seen.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )])
        .with_sender("RF"),
        Box::new(move || rf_clock.load(Ordering::Relaxed)),
    );
    let link = || {
        RouterSideOptions {
            reliable_enabled: false,
            ..Default::default()
        }
        .with_small_packet_transport(RADIO_SIDE_MAX_FRAME_BYTES)
    };
    let queue = to_rf.clone();
    let gs_side = gs.add_side_packed_with_options(
        "radio",
        move |frame: &[u8]| {
            queue.lock().unwrap().push_back(frame.to_vec());
            Ok(())
        },
        link(),
    );
    let queue = to_gs.clone();
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        move |frame: &[u8]| {
            queue.lock().unwrap().push_back(frame.to_vec());
            Ok(())
        },
        link(),
    );
    let mut command_frames = Vec::new();
    let mut pump = |watch: bool| {
        for _ in 0..8 {
            let frames: Vec<_> = to_rf.lock().unwrap().drain(..).collect();
            for frame in frames {
                if watch
                    && sedsnet::wire_format::peek_frame_info(&frame)
                        .is_ok_and(|info| info.envelope.ty == ty)
                {
                    command_frames.push(frame.clone());
                }
                let _ = rf.rx_packed_from_side(&frame, rf_side);
                let _ = rf.process_all_queues();
            }
            let frames: Vec<_> = to_gs.lock().unwrap().drain(..).collect();
            for frame in frames {
                let _ = gs.rx_packed_from_side(&frame, gs_side);
                let _ = gs.process_all_queues();
            }
            let _ = gs.periodic(0);
            let _ = rf.periodic(0);
        }
    };
    // Both learn each other's link capabilities, zstd included.
    for _ in 0..40 {
        let _ = gs.announce_discovery();
        let _ = rf.announce_discovery();
        pump(false);
        now.fetch_add(50, Ordering::Relaxed);
    }
    // 32 B, all zero: zstd shrinks it, so only the station's policy keeps it plain.
    let packet = Packet::new(
        ty,
        &[endpoint],
        "GS",
        now.load(Ordering::Relaxed),
        vec![0u8; 32].into(),
    )
    .unwrap();
    gs.tx(packet).unwrap();
    for _ in 0..20 {
        pump(true);
        now.fetch_add(50, Ordering::Relaxed);
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();

    assert!(
        !command_frames.is_empty(),
        "the command never reached the radio side"
    );
    for frame in &command_frames {
        assert_eq!(
            frame[0] & 0x01,
            0,
            "board-bound command was zstd-compressed on the air"
        );
    }
    assert_eq!(
        command_frames.len(),
        1,
        "a plain command is delivered and acknowledged once"
    );
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn no_explicit_clock_preserves_wall_runtime_in_an_isolated_process() {
    const NAME: &str =
        "router_link_policy_tests::no_explicit_clock_preserves_wall_runtime_in_an_isolated_process";
    if std::env::var_os("GS_NO_MODEL_CLOCK_CHILD").is_some() {
        assert_eq!(super::simulation_clock_ms(), None);
        let before = super::telemetry_task::get_current_timestamp_ms();
        let purpose = super::telemetry_task::procedure_clock::now();
        let after = super::telemetry_task::get_current_timestamp_ms();
        assert!(purpose.utc_ms() >= before && purpose.utc_ms() <= after);
        assert_eq!(purpose.model_monotonic_ms(), None);
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--test-threads=1"])
        .env("GS_NO_MODEL_CLOCK_CHILD", "1")
        .env_remove("GS_SIM_CLOCK_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn simulation_clock_survives_partial_writes_and_board_reset() {
    let path = std::env::temp_dir().join(format!("gs-clock-test-{}", std::process::id()));
    let last = std::sync::atomic::AtomicU64::new(0);
    for (contents, expected) in [
        ("1000", 1000),
        ("", 1000),
        ("10", 1000),
        ("invalid", 1000),
        ("1010\n", 1010),
        ("0", 1010),
        ("1020", 1020),
    ] {
        std::fs::write(&path, contents).unwrap();
        assert_eq!(super::read_simulation_clock(&path, &last), expected);
    }
    std::fs::remove_file(&path).unwrap();
    assert_eq!(super::read_simulation_clock(&path, &last), 1020);
}
#[test]
fn radio_delivery_window_exceeds_a_schema_transfer() {
    let tuning = super::network_delivery_tuning();
    tuning.validate().unwrap();
    if std::env::var_os("GS_RELIABLE_RETRANSMIT_MS").is_none() {
        assert_eq!(tuning.reliable_retransmit_ms, 400);
        assert_eq!(tuning.reliable_max_retries, 11);
        assert!(
            u64::from(tuning.reliable_retransmit_ms) * u64::from(tuning.reliable_max_retries + 1)
                >= 4500
        );
        assert_eq!(
            super::reliable_delivery_span(),
            Duration::from_millis(4_800)
        );
    }
    // Undeliverable is judged at least 1 s past the span, whatever the tuning.
    assert!(
        crate::gse::undeliverable_after()
            >= super::reliable_delivery_span() + Duration::from_secs(1)
    );
}

use super::*;

#[test]
fn hosted_router_retains_a_burst_larger_than_embedded_default() {
    let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = delivered.clone();
    let endpoint = telemetry_schema::endpoint("GROUND_STATION");
    let handler = EndpointHandler::new_packet_handler(endpoint, move |_packet: &Packet| {
        observed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    let router = sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([handler])
            .with_sender("GS")
            .with_memory_config(network_memory_config())
            .unwrap(),
    );
    // A brief host worker pause must not silently evict the early readings.
    // This burst exceeds the old 100 KiB shared state ceiling.
    for i in 0..2048 {
        let packet = Packet::new(
            telemetry_schema::data_type("BATTERY_VOLTAGE"),
            &[endpoint],
            "AB",
            i,
            15.0f32.to_le_bytes().to_vec().into(),
        )
        .unwrap();
        router.rx_queue(packet).unwrap();
    }
    assert!(router.export_runtime_stats().queues.shared_queue_bytes_used > 100 * 1024);
    router.process_rx_queue_with_timeout(0).unwrap();
    assert_eq!(delivered.load(Ordering::Relaxed), 2048);
}

#[test]
fn rrls_observer_does_not_accumulate_local_sdk_transmissions() {
    use sedsnet::router::{NetworkVariablePermissions, Router, RouterConfig};
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    telemetry_schema::initialize().unwrap();
    let clock = Arc::new(AtomicU64::new(0));
    let now = clock.clone();
    let observer = Router::new_with_clock(
        RouterConfig::new([]).with_sender("RRLS"),
        Box::new(move || now.load(Ordering::SeqCst)),
    );
    let primary = rrls::Mesh::new(rrls::Role::Primary, 1);
    let mut relay = rrls::Mesh::new(rrls::Role::Rrls, 2);
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let link: CommsLinkConfig = serde_json::from_value(serde_json::json!({
        "interface":"serial", "port":"/dev/test-radio", "protocol":"raw_uart"
    }))
    .unwrap();
    let side = observer.add_side_packed_with_priority_and_options(
        "radio",
        move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            Err(sedsnet::TelemetryError::Io(
                "observer has no local SDK egress",
            ))
        },
        rocket_router_side_options(&link, true),
    );
    let ty = telemetry_schema::data_type("FLIGHT_STATE");
    observer
        .enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    for tick in (0..30_000).step_by(100) {
        clock.store(tick, Ordering::SeqCst);
        // A live observer must learn a GS value while remaining silent.
        if tick % 1000 == 0 {
            let packet = Packet::new(
                ty,
                &[telemetry_schema::endpoint("FLIGHT_STATE")],
                "GS",
                tick + 1,
                vec![2].into(),
            )
            .unwrap();
            let wire = sedsnet::wire_format::pack_packet(&packet);
            let frame = primary.local_tx(false, &wire, tick).unwrap();
            let observed = relay
                .incoming(frame.command, &frame.bytes, tick)
                .expect("RRLS must expose primary radio data to its read-only observer");
            observer.rx_packed_from_side(&observed.bytes, side).unwrap();
            observer.request_managed_variable(ty).unwrap();
        }
        observer.process_all_queues_with_timeout(0).unwrap();
    }
    assert!(observer.get_cached_network_variable(ty).unwrap().is_some());
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        0,
        "RRLS must suppress local SDK work before its radio queue, not after pacing"
    );
    let stats = observer.export_runtime_stats();
    assert_eq!(stats.queues.tx_len, 0);
    assert_eq!(stats.total_handler_retries, 0);
}

#[test]
fn raw_uart_radio_matches_rf_hop_policy() {
    let link = CommsLinkConfig::Serial {
        serial: crate::comms_config::SerialLinkConfig {
            hardware_flow_control: false,
            rfd_profile: None,
            port: "sim://av-bay".to_owned(),
            baud_rate: 57_600,
            protocol: crate::comms_config::SerialProtocol::RawUart,
        },
    };

    assert!(!router_hop_reliable_enabled(&link));
    let mut framed = link.clone();
    if let CommsLinkConfig::Serial { serial } = &mut framed {
        serial.protocol = crate::comms_config::SerialProtocol::PacketFramed;
    }
    assert!(router_hop_reliable_enabled(&framed));
}

#[test]
fn pico_fi_i2c_uses_transport_delivery_without_hop_retries() {
    let link = CommsLinkConfig::I2c {
        i2c: crate::comms_config::I2cLinkConfig {
            protocol_version: 1,
            bus: 1,
            addr: 0x17,
            chunk_delay_ms: 1,
            initial_wait_ms: 0,
        },
    };

    assert!(!router_hop_reliable_enabled(&link));
}

#[test]
fn daq_source_cadence_preserves250_default_and_requires_five_intervals() {
    let legacy = super::DaqLoadcellCadence::parse(None).unwrap();
    assert_eq!(
        (
            legacy.hz,
            legacy.minimum_interval_ms,
            legacy.maximum_interval_ms
        ),
        (250, 2, 6)
    );
    for (raw, period) in [("40", 25), ("250", 4)] {
        let expected = super::DaqLoadcellCadence::parse(Some(raw)).unwrap();
        let mut probe = super::StreamRateProbe::default();
        for index in 0..=5 {
            assert_eq!(
                probe.observe(
                    index * period,
                    expected.minimum_interval_ms,
                    expected.maximum_interval_ms,
                    5
                ),
                index == 5
            );
        }
    }
}

#[test]
fn daq_source_cadence_rejects_the_other_publication_rate() {
    for (expected_hz, wrong_period) in [("40", 4), ("250", 25)] {
        let expected = super::DaqLoadcellCadence::parse(Some(expected_hz)).unwrap();
        let mut probe = super::StreamRateProbe::default();
        for index in 0..100 {
            assert!(!probe.observe(
                index * wrong_period,
                expected.minimum_interval_ms,
                expected.maximum_interval_ms,
                5
            ));
        }
    }
}

#[test]
fn daq_source_cadence_rejects_invalid_configuration() {
    for raw in ["", "0", "-1", "1001", "NaN", "1.5", "forty", " 40"] {
        assert!(
            super::DaqLoadcellCadence::parse(Some(raw)).is_err(),
            "accepted {raw:?}"
        );
    }
}

#[test]
fn stream_rate_probe_requires_consecutive_timestamp_intervals() {
    let mut probe = StreamRateProbe::default();
    assert!(!probe.observe(1_000, 750, 1_250, 2));
    assert!(!probe.observe(2_010, 750, 1_250, 2));
    assert!(probe.observe(3_020, 750, 1_250, 2));
    assert!(!probe.observe(5_000, 750, 1_250, 2));
}

#[test]
fn source_cadence_accepts_reordering_but_not_missing_samples_or_replays() {
    let mut probe = StreamRateProbe::default();
    // Unordered telemetry arrives late without changing its source cadence.
    for timestamp in [1000, 1400, 1200, 1800, 1600] {
        assert!(!probe.observe(timestamp, 150, 250, 5));
    }
    assert!(probe.observe(2000, 150, 250, 5));
    assert!(!probe.observe(1400, 150, 250, 5));
    assert!(!probe.observe(3000, 150, 250, 5));
    let mut missing = StreamRateProbe::default();
    for timestamp in [1000, 1200, 1600, 1800, 2000, 1000, 1200, 1600, 1800, 2000] {
        assert!(!missing.observe(timestamp, 150, 250, 5));
    }
}

#[test]
fn captured_unordered_flight_streams_retain_their_source_cadence() {
    let mut probe = StreamRateProbe::default();
    let mut passed = false;
    for timestamp in [
        2185, 2385, 2987, 2586, 2787, 3387, 3987, 3787, 5196, 4595, 6002, 6405, 6605, 6805, 7205,
        7005, 7605, 7405, 8005, 8595, 8395, 8795, 9796, 9997, 10627, 9396, 10417, 10837, 11244,
        11444, 11044, 11645, 11846, 12046, 12256, 12664, 12865, 12464, 13065, 13465, 13265, 13665,
        14064, 13865, 14254, 14444, 14843, 14643, 15043,
    ] {
        passed |= probe.observe(timestamp, 150, 250, 5);
    }
    assert!(
        passed,
        "IMU_DATA source cadence was lost by arrival ordering"
    );
    let mut probe = StreamRateProbe::default();
    let mut passed = false;
    for timestamp in [
        2393, 2837, 3072, 2632, 3688, 3889, 3473, 4359, 4119, 4559, 5160, 5399, 6240, 5839, 6440,
        7040, 6640, 6840, 7241, 7682, 8346, 8144, 7922, 8546, 9147, 9386, 9786, 9987, 10405, 10616,
        10195, 11112, 10868, 11312, 11512, 11712, 11912, 12117, 12570, 12368, 12770, 12972, 13410,
        13611, 14051, 14279, 14469, 13210, 14908, 14708, 15109, 15348, 15548,
    ] {
        passed |= probe.observe(timestamp, 150, 250, 5);
    }
    assert!(
        passed,
        "BAROMETER_DATA source cadence was lost by arrival ordering"
    );
}

#[test]
fn flight_stream_gate_requires_five_hz_not_one_hz() {
    let mut probe = StreamRateProbe::default();
    for timestamp in [0, 1000, 2000, 3000, 4000, 5000] {
        assert!(!probe.observe(timestamp, 150, 250, 5));
    }
    for timestamp in [5211, 5422, 5633, 5844] {
        assert!(!probe.observe(timestamp, 150, 250, 5));
    }
    assert!(probe.observe(6055, 150, 250, 5));
    assert!(!probe.observe(7055, 150, 250, 5));
}

#[test]
fn daq_stream_gate_accepts_250_hz_and_rejects_old_50_hz_cadence() {
    let mut probe = StreamRateProbe::default();
    for timestamp in [0, 20, 40, 60, 80, 100] {
        assert!(!probe.observe(timestamp, 2, 6, 5));
    }
    for timestamp in [104, 108, 112, 116] {
        assert!(!probe.observe(timestamp, 2, 6, 5));
    }
    assert!(probe.observe(120, 2, 6, 5));
    assert!(!probe.observe(140, 2, 6, 5));
}

#[test]
fn startup_topology_request_is_sent_on_every_physical_side() {
    let router = sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]));
    let left = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let right = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let left_tx = left.clone();
    let right_tx = right.clone();
    router.add_side_packed("rocket", move |bytes| {
        left_tx.lock().unwrap().push(bytes.to_vec());
        Ok(())
    });
    router.add_side_packed("fill", move |bytes| {
        right_tx.lock().unwrap().push(bytes.to_vec());
        Ok(())
    });

    request_startup_topology(&router).unwrap();
    router.process_all_queues().unwrap();

    for frames in [&left, &right] {
        let frames = frames.lock().unwrap();
        assert!(frames.iter().any(|frame| {
            sedsnet::wire_format::unpack_packet(frame).is_ok_and(|packet| {
                packet.data_type() == sedsnet::config::DataType::DiscoveryTopologyRequest
            })
        }));
    }
}
