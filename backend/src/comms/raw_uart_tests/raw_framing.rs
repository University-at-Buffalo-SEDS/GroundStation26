//! Transport fragments, RAW UART framing, CRC recovery and GPS taps.

use super::*;

#[test]
#[cfg(unix)]
fn uart_adapter_passes_small_transport_fragments_to_router_reassembly() {
    let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let delivered_from_handler = delivered.clone();
    let receiver = Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                delivered_from_handler.lock().unwrap().push(packet.clone());
                Ok(())
            },
        ),
    ]));
    let receiver_side = receiver.add_side_packed_small_packets("radio", |_| Ok(()), 24);

    let fragments = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let fragments_from_tx = fragments.clone();
    let sender = Router::new(sedsnet::router::RouterConfig::new([]));
    sender.add_side_packed_small_packets(
        "radio",
        move |payload| {
            fragments_from_tx.lock().unwrap().push(payload.to_vec());
            Ok(())
        },
        24,
    );
    let packet = Packet::from_f32_slice(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[1.0, 2.0, 3.0],
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        123,
    )
    .unwrap();
    sender.tx(packet.clone()).unwrap();

    let fragments = fragments.lock().unwrap().clone();
    assert!(fragments.len() > 1, "test packet was not fragmented");
    assert!(
        fragments
            .iter()
            .any(|fragment| !is_valid_serialized_packet_or_ack(fragment)),
        "transport fragments unexpectedly all parsed as canonical packets"
    );
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let mut uart = UartComms {
        #[cfg(target_os = "linux")]
        inner: port,
        #[cfg(not(target_os = "linux"))]
        inner: Box::new(port),
        side_id: Some(receiver_side),
        rx_buf: Vec::new(),
        raw_uart_frame_wait: RawUartFrameWait::default(),
        raw_uart_data_frames: VecDeque::new(),
        raw_uart_data_trailing: VecDeque::new(),
        last_take_trailing: 0,
        radio_window_updates: VecDeque::new(),
        protocol: SerialProtocol::RawUart,
        recovery: None,
        write_lock: Default::default(),
        heard_air: Default::default(),
        baud_rate: 115200,
        hardware_flow_control: false,
        slow_start_deadline: None,
        last_rx_read: None,
    };
    for fragment in fragments {
        let framed = build_raw_uart_frame(&fragment).unwrap();
        uart.rx_buf.extend_from_slice(&framed[..2]);
        assert!(
            !uart
                .process_buffered_payloads_with_budget(
                    &mut |_| panic!("partial frame delivered"),
                    8
                )
                .unwrap()
        );
        uart.rx_buf.extend_from_slice(&framed[2..]);
        let mut delivered_bytes = 0;
        uart.process_buffered_payloads_with_budget(
            &mut |payload| {
                delivered_bytes += payload.len();
                queue_uart_router_payload(
                    &receiver,
                    receiver_side,
                    &payload,
                    &SerialProtocol::RawUart,
                    &mut |_| {},
                )
                .unwrap();
            },
            8,
        )
        .unwrap();
        assert_eq!(delivered_bytes, fragment.len());
    }
    receiver.process_all_queues().unwrap();

    let delivered = delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].data_type(), packet.data_type());
    assert_eq!(delivered[0].payload(), packet.payload());
}
#[test]
fn raw_uart_interleaved_radio_producers_recover_after_fragment_crc_loss() {
    let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
    let ty = crate::telemetry_schema::data_type("GPS_DATA");
    let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let sink = delivered.clone();
    let receiver = Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(endpoint, move |packet| {
            sink.lock().unwrap().push(packet.clone());
            Ok(())
        }),
    ]));
    let side = receiver.add_side_packed_small_packets("shared radio", |_| Ok(()), 24);
    let mut streams = Vec::new();
    for (index, name) in ["GS", "RF", "RRLS"].iter().enumerate() {
        let output = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let wire = output.clone();
        let sender = Router::new(sedsnet::router::RouterConfig::new([]).with_hostname(*name));
        sender.add_side_packed_small_packets(
            "radio",
            move |bytes| {
                wire.lock().unwrap().push(bytes.to_vec());
                Ok(())
            },
            24,
        );
        let payload = [index as f32, 2.0, 3.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        sender
            .tx(Packet::new(ty, &[endpoint], name, 123, Arc::<[u8]>::from(payload)).unwrap())
            .unwrap();
        let frames = output.lock().unwrap().clone();
        assert!(frames.len() > 1);
        streams.push(frames);
    }
    let mut serial = Vec::new();
    let count = streams.iter().map(Vec::len).max().unwrap();
    // Independent producers can interleave complete transport fragments.
    // Lose one fragment to CRC corruption, then replay the original frames.
    for replay in 0..2 {
        for index in 0..count {
            for (producer, frames) in streams.iter().enumerate() {
                if let Some(frame) = frames.get(index) {
                    let mut framed = build_raw_uart_frame(frame).unwrap();
                    if replay == 0 && producer == 1 && index == 0 {
                        *framed.last_mut().unwrap() ^= 0x40;
                    }
                    serial.extend_from_slice(&framed);
                }
            }
        }
    }
    let mut buffered = Vec::new();
    let mut wait = RawUartFrameWait::default();
    let mut corrupt = 0;
    for bytes in serial.chunks(7) {
        buffered.extend_from_slice(bytes);
        loop {
            match take_raw_uart_framed_payload_with_clock(
                &mut buffered,
                &mut wait,
                Instant::now(),
                Some(100),
            ) {
                Ok(Some((RawUartFrameKind::Data, payload))) => {
                    queue_uart_router_payload(
                        &receiver,
                        side,
                        &payload,
                        &SerialProtocol::RawUart,
                        &mut |_| {},
                    )
                    .unwrap();
                    receiver.process_all_queues().unwrap();
                }
                Ok(Some(_)) => panic!("unexpected command frame"),
                Ok(None) => break,
                Err(_) => corrupt += 1,
            }
        }
    }
    assert_eq!(corrupt, 1);
    assert!(buffered.is_empty());
    let received = delivered.lock().unwrap();
    assert_eq!(
        received.len(),
        3,
        "each original producer packet must arrive once after replay"
    );
    for index in 0..3 {
        assert_eq!(
            received
                .iter()
                .filter(|packet| packet.payload()[..4] == (index as f32).to_le_bytes())
                .count(),
            1
        );
    }
}
#[test]
fn raw_uart_maximum_frame_survives_a_read_straddling_the_next_frame() {
    let payload = vec![0x33; STREAM_PACKET_MAX_SIZE];
    let next = vec![9, 8, 7];
    let mut stream = build_raw_uart_frame(&payload).unwrap();
    stream.extend_from_slice(&build_raw_uart_frame(&next).unwrap());
    let mut buffered = Vec::new();
    let mut received = Vec::new();
    // Match the real reader: a 512-byte read can finish one frame and
    // include the start of another. A legal payload plus its UART header
    // must never be clipped by a payload-sized buffer ceiling.
    for bytes in stream.chunks(UART_READ_CHUNK_BYTES) {
        buffered.extend_from_slice(bytes);
        while let Some((kind, body)) = take_raw_uart_framed_payload(&mut buffered).unwrap() {
            assert!(matches!(kind, RawUartFrameKind::Data));
            received.push(body);
        }
    }
    assert_eq!(received.len(), 2);
    assert_eq!(received[0], payload);
    assert_eq!(received[1], next);
    assert!(buffered.is_empty());
}
#[cfg(unix)]
#[test]
fn raw_uart_recovers_a_following_frame_after_a_damaged_length_stalls() {
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let mut uart = UartComms {
        #[cfg(target_os = "linux")]
        inner: port,
        #[cfg(not(target_os = "linux"))]
        inner: Box::new(port),
        side_id: None,
        rx_buf: vec![0xa5, 0x5a, 0xff, 0x0f],
        raw_uart_frame_wait: RawUartFrameWait::default(),
        raw_uart_data_frames: VecDeque::new(),
        raw_uart_data_trailing: VecDeque::new(),
        last_take_trailing: 0,
        radio_window_updates: VecDeque::new(),
        protocol: SerialProtocol::RawUart,
        recovery: None,
        write_lock: Default::default(),
        heard_air: Default::default(),
        baud_rate: 115200,
        hardware_flow_control: false,
        slow_start_deadline: None,
        last_rx_read: None,
    };
    let good = vec![9, 8, 7];
    uart.rx_buf
        .extend_from_slice(&build_raw_uart_frame(&good).unwrap());
    assert!(uart.try_take_raw_uart_packet().unwrap().is_none());
    std::thread::sleep(Duration::from_millis(2_100));
    assert_eq!(uart.try_take_raw_uart_packet().unwrap(), Some(good));
    assert!(uart.rx_buf.is_empty());
}
#[test]
fn raw_uart_partial_expiry_preserves_valid_splits_and_uses_virtual_time() {
    let wall = Instant::now();
    let mut wait = RawUartFrameWait::default();
    let mut bytes = vec![0xa5, 0x5a, 0xff, 0x0f];
    let good = build_raw_uart_frame(&[9, 8, 7]).unwrap();
    bytes.extend_from_slice(&good);
    assert!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, Some(100))
            .unwrap()
            .is_none()
    );
    // A slow simulator may spend many wall seconds on one virtual second.
    assert!(
        take_raw_uart_framed_payload_with_clock(
            &mut bytes,
            &mut wait,
            wall + Duration::from_secs(60),
            Some(2099)
        )
        .unwrap()
        .is_none()
    );
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, Some(2100)).unwrap(),
        Some((RawUartFrameKind::Data, vec![9, 8, 7]))
    );
    assert!(bytes.is_empty());
    // A valid payload can contain frame-looking bytes. Do not resync into it.
    let payload = [1, 2, 0xa5, 0x5a, 1, 0, 9, 3];
    let whole = build_raw_uart_frame(&payload).unwrap();
    bytes.extend_from_slice(&whole[..whole.len() - 1]);
    assert!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, None)
            .unwrap()
            .is_none()
    );
    bytes.push(*whole.last().unwrap());
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(
            &mut bytes,
            &mut wait,
            wall + Duration::from_millis(1999),
            None
        )
        .unwrap(),
        Some((RawUartFrameKind::Data, payload.to_vec()))
    );
    assert!(wait.started.is_none());
}
#[test]
fn raw_uart_invalid_headers_do_not_delay_a_buffered_valid_frame() {
    let mut bytes = vec![0xa5, 0x5a, 0, 0, 0xa5, 0x5a, 0xff, 0xff];
    bytes.extend_from_slice(&build_raw_uart_frame(&[42]).unwrap());
    let mut wait = RawUartFrameWait::default();
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, Instant::now(), None)
            .unwrap(),
        Some((RawUartFrameKind::Data, vec![42]))
    );
    assert!(bytes.is_empty());
    assert!(RawUartFrameWait::for_baud(1200).timeout > Duration::from_secs(34));
}
#[test]
fn raw_uart_corrupt_frame_cannot_swallow_a_valid_following_frame() {
    // Captured failure shape: a 192-byte SDT frame loses 30 bytes, then
    // its claimed length absorbs the next frame's sync and payload.
    let mut damaged = vec![0x61, b'D', b'T', 3];
    damaged.resize(162, 0x31);
    // The following data frame must itself be a valid SDK packet. The
    // historical arbitrary 0..92 fixture had no CRC and only happened to
    // pass the old SDT-only integrity check.
    let packet = Packet::new(
        crate::telemetry_schema::data_type("BOARD_HEALTH"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "RF",
        99,
        Arc::from((0u8..96).collect::<Vec<_>>()),
    )
    .unwrap();
    let good = serialize::pack_packet(&packet).to_vec();
    assert_eq!(serialize::unpack_packet(&good).unwrap().payload().len(), 96);
    let mut bytes = vec![0xa5, 0x5a, 192, 0];
    bytes.extend_from_slice(&damaged);
    bytes.extend_from_slice(&build_raw_uart_frame(&good).unwrap());
    assert!(take_raw_uart_framed_payload(&mut bytes).is_err());
    assert_eq!(
        take_raw_uart_framed_payload(&mut bytes).unwrap(),
        Some((RawUartFrameKind::Data, good))
    );
    assert!(bytes.is_empty());
}
pub(super) fn crc_recovery_valid_body(payload: &[u8]) -> Vec<u8> {
    let mut body = b"\x61".to_vec();
    body.extend_from_slice(payload);
    body.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    body
}
pub(super) fn crc_recovery_damaged_frame() -> Vec<u8> {
    let mut body = vec![0_u8; 64];
    body[0] = 0x61;
    // Plausible 4096-byte header inside the CRC-rejected payload.
    body[16..20].copy_from_slice(&[0xa5, 0x5a, 0, 16]);
    build_raw_uart_frame(&body).unwrap()
}
#[test]
fn raw_uart_crc_recovery_skips_false_partial_inside_failed_span() {
    let mut bytes = crc_recovery_damaged_frame();
    let body = crc_recovery_valid_body(b"healthy");
    bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
    let now = Instant::now();
    let mut wait = RawUartFrameWait::default();
    assert!(take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err());
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap(),
        Some((RawUartFrameKind::Data, body))
    );
    assert_eq!(wait.failed_prefix, 0);
    assert!(bytes.is_empty());
}
#[test]
fn raw_uart_crc_recovery_preserves_every_following_frame_split() {
    let body = crc_recovery_valid_body(b"healthy split data");
    let good = build_raw_uart_frame(&body).unwrap();
    for split in 0..=good.len() {
        let mut bytes = crc_recovery_damaged_frame();
        bytes.extend_from_slice(&good[..split]);
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        assert!(take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err());
        let before =
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap();
        if split < good.len() {
            assert!(before.is_none(), "split={split}");
            bytes.extend_from_slice(&good[split..]);
            assert_eq!(
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap(),
                Some((RawUartFrameKind::Data, body.clone())),
                "split={split}"
            );
        } else {
            assert_eq!(before, Some((RawUartFrameKind::Data, body.clone())));
        }
        assert!(bytes.is_empty(), "split={split}");
        assert_eq!(wait.failed_prefix, 0);
    }
}
#[test]
fn raw_uart_crc_recovery_counts_consecutive_damaged_frames() {
    let mut bytes = crc_recovery_damaged_frame();
    bytes.extend_from_slice(&crc_recovery_damaged_frame());
    let body = crc_recovery_valid_body(b"after two errors");
    bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
    let mut wait = RawUartFrameWait::default();
    let now = Instant::now();
    for _ in 0..2 {
        assert!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, Some(100)).is_err()
        );
    }
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, Some(100)).unwrap(),
        Some((RawUartFrameKind::Data, body))
    );
    assert!(bytes.is_empty());
    assert_eq!(wait.failed_prefix, 0);
}
#[test]
fn raw_uart_recovery_resets_before_a_new_partial_payload_with_nested_valid_frame() {
    let inner = build_raw_uart_frame(&crc_recovery_valid_body(b"nested")).unwrap();
    let mut payload = b"outer-start".to_vec();
    payload.extend_from_slice(&inner);
    payload.extend_from_slice(&[42; 32]);
    let body = crc_recovery_valid_body(&payload);
    let outer = build_raw_uart_frame(&body).unwrap();
    let split = outer.len() - 7;
    for recover_first in [false, true] {
        let mut wait = RawUartFrameWait::default();
        let now = Instant::now();
        let mut bytes = if recover_first {
            crc_recovery_damaged_frame()
        } else {
            Vec::new()
        };
        bytes.extend_from_slice(&outer[..split]);
        if recover_first {
            assert!(
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err()
            );
        }
        assert!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            wait.failed_prefix, 0,
            "new trusted boundary must end lookahead"
        );
        assert!(
            take_raw_uart_framed_payload_with_clock(
                &mut bytes,
                &mut wait,
                now + Duration::from_millis(1_999),
                None
            )
            .unwrap()
            .is_none()
        );
        bytes.extend_from_slice(&outer[split..]);
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(
                &mut bytes,
                &mut wait,
                now + Duration::from_millis(1_999),
                None
            )
            .unwrap(),
            Some((RawUartFrameKind::Data, body.clone()))
        );
        assert!(bytes.is_empty());
    }
}
#[test]
fn raw_uart_crc_recovery_keeps_normal_command_at_new_boundary() {
    let mut bytes = crc_recovery_damaged_frame();
    let command = [0x52, 0x53, 1, 1, 2, 3, 0];
    bytes.extend_from_slice(&build_raw_uart_command_frame(&command).unwrap());
    let mut wait = RawUartFrameWait::default();
    let now = Instant::now();
    assert!(take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err());
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap(),
        Some((RawUartFrameKind::Command, command.to_vec()))
    );
    assert_eq!(wait.failed_prefix, 0);
}
#[test]
fn raw_uart_crc_recovery_does_not_invent_crc_for_legacy_data() {
    let mut body = b"legacy data".to_vec();
    body.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
    let bytes = build_raw_uart_frame(&body).unwrap();
    assert_eq!(raw_uart_recovery_anchor(&bytes, bytes.len()), None);
    // Outside rejected bytes, legacy framing retains its original semantics.
    assert_eq!(raw_uart_recovery_anchor(&bytes, 0), Some(0));
    let mut ordinary = bytes;
    assert_eq!(
        take_raw_uart_framed_payload(&mut ordinary).unwrap(),
        Some((RawUartFrameKind::Data, body))
    );
}
#[test]
fn raw_uart_crc_recovery_caps_oversized_input_before_scanning() {
    let mut wait = RawUartFrameWait {
        failed_prefix: STREAM_PACKET_MAX_SIZE,
        ..RawUartFrameWait::default()
    };
    let body = crc_recovery_valid_body(b"bounded");
    let mut bytes = vec![0_u8; RAW_UART_MAX_FRAME_BYTES * 2];
    bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, Instant::now(), None)
            .unwrap(),
        Some((RawUartFrameKind::Data, body))
    );
    assert!(bytes.is_empty());
    assert_eq!(wait.failed_prefix, 0);
}
#[test]
fn raw_uart_crc_recovery_bounds_lookahead_hash_work() {
    let mut bytes = vec![0_u8; RAW_UART_MAX_FRAME_BYTES];
    // Overlapping large candidate frames must not multiply CRC work by
    // their count. The last candidate is valid but beyond this pass's
    // hash budget, so ordinary timeout recovery remains the fallback.
    let payload_len = 2_048;
    let last = 80;
    for offset in (0..=last).step_by(8) {
        bytes[offset..offset + 4].copy_from_slice(&[0xa5, 0x5a, 0, 8]);
        bytes[offset + 4] = 0x61;
    }
    let body_start = last + RAW_UART_FRAME_HEADER_SIZE;
    let crc_at = body_start + payload_len - 4;
    let crc = crc32fast::hash(&bytes[body_start..crc_at]);
    bytes[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
    assert_eq!(
        crc32fast::hash(&bytes[body_start..crc_at]),
        u32::from_le_bytes(bytes[crc_at..crc_at + 4].try_into().unwrap())
    );
    assert_eq!(
        raw_uart_recovery_anchor(&bytes[last..], STREAM_PACKET_MAX_SIZE),
        Some(0)
    );
    assert_eq!(
        raw_uart_recovery_anchor(&bytes, STREAM_PACKET_MAX_SIZE),
        None
    );
}
#[test]
fn raw_uart_frame_roundtrip() {
    let payload = vec![1, 2, 3, 4, 5];
    let mut framed = build_raw_uart_frame(&payload).unwrap();
    let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
    assert_eq!(decoded, (RawUartFrameKind::Data, payload));
    assert!(framed.is_empty());
}
#[test]
fn flight_command_packets_use_raw_uart_data_frame() {
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        123,
        Arc::from([0x0a_u8]),
    )
    .unwrap();
    let wire = serialize::pack_packet(&pkt);

    let mut framed = build_raw_uart_frame(&wire).unwrap();
    let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
    assert_eq!(decoded, (RawUartFrameKind::Data, wire.to_vec()));
}
#[test]
fn raw_uart_frame_resyncs_after_garbage() {
    let payload = vec![9, 8, 7];
    let mut framed = vec![0x00, 0x11, 0x22];
    framed.extend_from_slice(&build_raw_uart_frame(&payload).unwrap());
    let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
    assert_eq!(decoded, (RawUartFrameKind::Data, payload));
    assert!(framed.is_empty());
}
#[test]
fn raw_uart_command_frame_waits_for_split_rfboard_grant() {
    let payload = [0x52, 0x53, 1, 1, 7, 5, 0, 100, 0];
    let framed = build_raw_uart_command_frame(&payload).unwrap();
    let mut partial = framed[..2].to_vec();

    assert!(
        take_raw_uart_framed_payload(&mut partial)
            .unwrap()
            .is_none()
    );
    assert_eq!(partial, framed[..2]);

    partial.extend_from_slice(&framed[2..]);
    let decoded = take_raw_uart_framed_payload(&mut partial).unwrap().unwrap();
    assert_eq!(decoded, (RawUartFrameKind::Command, payload.to_vec()));
    assert!(partial.is_empty());
}
#[test]
fn raw_uart_parser_accepts_reversed_data_and_command_sync() {
    let data_payload = vec![1, 2, 3];
    let command_payload = vec![0x52, 0x53, 1, 1, 9, 5, 0, 100, 0];
    let mut data = build_raw_uart_frame(&data_payload).unwrap();
    data.swap(0, 1);
    let mut command = build_raw_uart_command_frame(&command_payload).unwrap();
    command.swap(0, 1);

    let decoded_data = take_raw_uart_framed_payload(&mut data).unwrap().unwrap();
    let decoded_command = take_raw_uart_framed_payload(&mut command).unwrap().unwrap();

    assert_eq!(decoded_data, (RawUartFrameKind::Data, data_payload));
    assert_eq!(
        decoded_command,
        (RawUartFrameKind::Command, command_payload)
    );
}
/// RF writes a turn's frames as one burst and the station often reads
/// it at once. Each data frame is stamped at its own last byte: the read
/// instant minus the bytes that came in after it.
#[test]
fn a_burst_read_at_once_stamps_each_frame_at_its_own_end() {
    // Opaque bodies (0x64/0x65 are reserved first bytes, never a
    // SEDSnet frame) keep the plain length-framing contract.
    let first = vec![0x64u8; 40];
    let second = vec![0x65u8; 100];
    let mut rx_buf = build_raw_uart_frame(&first).unwrap();
    let second_wire = build_raw_uart_frame(&second).unwrap();
    rx_buf.extend_from_slice(&second_wire);
    let mut data_frames = VecDeque::new();
    let mut trailing = VecDeque::new();
    drain_raw_uart_buffered_frames(
        &mut rx_buf,
        &mut RawUartFrameWait::default(),
        &mut data_frames,
        &mut trailing,
        &mut VecDeque::new(),
        &SerialProtocol::RawUart,
    )
    .unwrap();
    assert_eq!(data_frames, VecDeque::from([first, second]));
    assert_eq!(trailing, VecDeque::from([second_wire.len(), 0]));
    let read_ns = 5_000_000_000u64;
    // 115200 baud: 86.8 us per byte.
    assert_eq!(frame_rx_ns(read_ns, 0, 115_200), read_ns);
    assert_eq!(
        frame_rx_ns(read_ns, second_wire.len(), 115_200),
        read_ns - second_wire.len() as u64 * 10_000_000_000 / 115_200
    );
}
#[test]
fn raw_uart_drain_processes_window_command_behind_data_frame() {
    let data_payload = vec![1, 2, 3];
    let command_payload = vec![0x52, 0x53, 1, 1, 9, 5, 0, 100, 0];
    let mut rx_buf = build_raw_uart_frame(&data_payload).unwrap();
    rx_buf.extend_from_slice(&build_raw_uart_command_frame(&command_payload).unwrap());
    let mut data_frames = VecDeque::new();
    let mut window_updates = VecDeque::new();

    let processed = drain_raw_uart_buffered_frames(
        &mut rx_buf,
        &mut RawUartFrameWait::default(),
        &mut data_frames,
        &mut VecDeque::new(),
        &mut window_updates,
        &SerialProtocol::RawUart,
    )
    .unwrap();

    assert!(processed);
    assert!(rx_buf.is_empty());
    assert_eq!(data_frames.pop_front(), Some(data_payload));
    let update = window_updates.pop_front().expect("missing window update");
    assert_eq!(update.kind, RadioWindowKind::UplinkOpen);
    assert_eq!(update.seq, 9);
    assert_eq!(update.credit, 5);
    assert_eq!(update.turnaround_ms, 100);
}
#[test]
fn tap_non_groundstation_gps_skips_groundstation_addressed_fill_telemetry() {
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("SD_CARD"),
        ],
        "GB",
        123,
        Arc::from(42.0f32.to_le_bytes().to_vec().into_boxed_slice()),
    )
    .unwrap();
    let wire = serialize::pack_packet(&pkt);
    let mut mirrored = None;
    tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
    assert!(mirrored.is_none());
}
#[test]
fn tap_non_groundstation_gps_includes_non_groundstation_gps() {
    let pkt = Packet::from_f32_slice(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[1.0, 2.0, 3.0],
        &[crate::telemetry_schema::endpoint("SD_CARD")],
        123,
    )
    .unwrap();
    let wire = serialize::pack_packet(&pkt);
    let mut mirrored = None;
    tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
    assert_eq!(
        mirrored.unwrap().data_type(),
        crate::telemetry_schema::data_type("GPS_DATA")
    );
}
#[test]
fn tap_non_groundstation_gps_skips_router_local_control_packets() {
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("HEART_BEAT"),
        ],
        "GB",
        123,
        Arc::from([].as_slice()),
    )
    .unwrap();
    let wire = serialize::pack_packet(&pkt);
    let mut mirrored = None;
    tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
    assert!(mirrored.is_none());
}
