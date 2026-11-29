use super::*;
use std::sync::Arc;

fn native_heartbeat(timestamp: u64) -> Vec<u8> {
    let packet = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "RF",
        timestamp,
        Arc::from([]),
    )
    .unwrap();
    let bytes = serialize::pack_packet(&packet).to_vec();
    assert!(!sedsnet::side_peek::is_side_transport_frame(&bytes));
    assert_eq!(
        serialize::unpack_packet(&bytes).unwrap().timestamp(),
        timestamp
    );
    bytes
}

#[test]
fn native_crc_rejection_preserves_following_frame_inside_damaged_uart_length() {
    let first = native_heartbeat(41);
    let following = native_heartbeat(42);
    let following_frame = build_raw_uart_frame(&following).unwrap();
    let mut stream = build_raw_uart_frame(&first).unwrap();
    // The corrupt outer length incorrectly claims both packets as one.
    let damaged_length = u16::try_from(first.len() + following_frame.len()).unwrap();
    stream[2..4].copy_from_slice(&damaged_length.to_le_bytes());
    stream.extend_from_slice(&following_frame);
    let now = Instant::now();
    let mut wait = RawUartFrameWait::default();
    assert!(
        matches!(
            take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0)),
            Err(TelemetryError::Unpack(_))
        ),
        "corrupt native length must be rejected before consuming the next frame"
    );
    let (kind, recovered) =
        take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0))
            .unwrap()
            .expect("following CRC-valid frame must recover without a timeout");
    assert!(matches!(kind, RawUartFrameKind::Data));
    assert_eq!(recovered, following);
    assert_eq!(
        serialize::unpack_packet(&recovered).unwrap().timestamp(),
        42
    );
    assert!(stream.is_empty());
}

/// One corrupted RR relay frame whose payload happens to contain a
/// UART sync and short length. Before the fix the parser resynchronized
/// inside the rejected span: it delivered the fake inner bytes as a frame
/// (or rejected them again as another CRC mismatch) instead of skipping to
/// the next real frame.
#[test]
fn rejected_rr_span_is_never_reparsed_for_a_false_sync() {
    let mut body = crate::rrls::encode(5, &[9, 9, 0xA5, 0x5A, 0x04, 0x00, 1, 2, 3, 4, 9, 9]);
    let n = body.len() - 4;
    for (b, damage) in body[n..].iter_mut().zip(0xDEAD_BEEFu32.to_le_bytes()) {
        *b ^= damage; // damaged CRC
    }
    let mut stream = build_raw_uart_frame(&body).unwrap();
    let following = native_heartbeat(43);
    let now = Instant::now();
    let mut wait = RawUartFrameWait::default();
    assert!(matches!(
        take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0)),
        Err(TelemetryError::Unpack("raw UART RR crc32 mismatch"))
    ));
    // Nothing beyond the rejected span has arrived yet.
    for ms in 1..4 {
        let got = take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(ms));
        assert!(
            matches!(got, Ok(None)),
            "false inner frame surfaced: {got:?}"
        );
    }
    stream.extend_from_slice(&build_raw_uart_frame(&following).unwrap());
    let (_, recovered) =
        take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(5))
            .unwrap()
            .expect("the next real frame is taken");
    assert_eq!(recovered, following);
    assert!(stream.is_empty());
}

#[test]
fn valid_native_payload_can_contain_an_entire_other_uart_frame() {
    let nested = build_raw_uart_frame(&native_heartbeat(44)).unwrap();
    let mut payload = vec![0u8; 24 * 4];
    assert!(24 + nested.len() <= payload.len());
    payload[24..24 + nested.len()].copy_from_slice(&nested);
    let packet = Packet::new(
        crate::telemetry_schema::data_type("BOARD_HEALTH"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "RF",
        45,
        Arc::from(payload),
    )
    .unwrap();
    let wire = serialize::pack_packet(&packet).to_vec();
    assert_eq!(serialize::unpack_packet(&wire).unwrap().timestamp(), 45);
    let framed = build_raw_uart_frame(&wire).unwrap();
    let nested_at = framed
        .windows(nested.len())
        .position(|bytes| bytes == nested)
        .unwrap();
    let split = nested_at + nested.len();
    assert!(split < framed.len());
    let now = Instant::now();
    let mut wait = RawUartFrameWait::default();
    let mut received = framed[..split].to_vec();
    assert!(
        take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(100),)
            .unwrap()
            .is_none()
    );
    assert_eq!(received, framed[..split]);
    received.extend_from_slice(&framed[split..]);
    let (_, actual) =
        take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(101))
            .unwrap()
            .unwrap();
    assert_eq!(actual, wire);
    assert!(received.is_empty());
}

#[test]
fn native_crc_corruption_does_not_lose_the_next_independent_packet() {
    let mut corrupt = native_heartbeat(46);
    let crc = corrupt.len() - 1;
    corrupt[crc] ^= 1;
    let next = native_heartbeat(47);
    let mut received = build_raw_uart_frame(&corrupt).unwrap();
    received.extend_from_slice(&build_raw_uart_frame(&next).unwrap());
    let now = Instant::now();
    let mut wait = RawUartFrameWait::default();
    assert!(matches!(
        take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(0),),
        Err(TelemetryError::Unpack("raw UART native crc32 mismatch"))
    ));
    let (_, actual) =
        take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(0))
            .unwrap()
            .unwrap();
    assert_eq!(actual, next);
    assert!(received.is_empty());
}

#[test]
fn partial_native_producer_interleaving_rejects_corruption_and_recovers_each_retry() {
    // Model an asynchronous radio burst boundary inside one UART frame,
    // then another producer's complete frame. This is deliberate byte
    // corruption, not a claim about the proprietary modem's MAC behavior.
    crate::telemetry_schema::initialize().unwrap();
    let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
    let packet = |sender, stamp| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &[endpoint],
                sender,
                stamp,
                Arc::from([]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let a = packet("RF", 51);
    let b = packet("RRLS", 52);
    let c = packet("GS", 53);
    let a_frame = build_raw_uart_frame(&a).unwrap();
    let b_frame = build_raw_uart_frame(&b).unwrap();
    let c_frame = build_raw_uart_frame(&c).unwrap();
    let split = RAW_UART_FRAME_HEADER_SIZE + a.len() / 2;
    let stream = [
        &a_frame[..split],
        &b_frame,
        &a_frame[split..],
        &c_frame,
        &a_frame,
        &b_frame,
    ]
    .concat();
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = received.clone();
    let receiver = Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(endpoint, move |p| {
            sink.lock().unwrap().push(p.timestamp());
            Ok(())
        }),
    ]));
    let side = receiver.add_side_packed("shared UART", |_| Ok(()));
    let now = Instant::now();
    let mut buffer = Vec::new();
    let mut wait = RawUartFrameWait::default();
    let mut rejected = 0;
    for chunk in stream.chunks(7) {
        buffer.extend_from_slice(chunk);
        loop {
            match take_raw_uart_framed_payload_with_clock(&mut buffer, &mut wait, now, Some(0)) {
                Ok(Some((RawUartFrameKind::Data, bytes))) => {
                    match receiver.rx_packed_from_side(&bytes, side) {
                        Ok(()) => {}
                        // Interleaving may damage the native header itself
                        // beyond recognition by the outer UART classifier.
                        // The actual SDK must still reject those bytes.
                        Err(TelemetryError::Unpack("crc32 mismatch")) => rejected += 1,
                        Err(error) => panic!("unexpected SDK rejection: {error:?}"),
                    }
                }
                Ok(Some(_)) => panic!("unexpected command frame"),
                Ok(None) => break,
                Err(_) => rejected += 1,
            }
        }
    }
    assert!(rejected >= 1, "interleaved first frame must be rejected");
    assert!(buffer.is_empty());
    let mut delivered = received.lock().unwrap().clone();
    // Depending on the wire header length, B may survive the damaged
    // span immediately or arrive on its retry. These independent senders
    // have no cross-producer ordering contract, but none may be lost or
    // delivered twice.
    delivered.sort_unstable();
    assert_eq!(
        delivered,
        [51, 52, 53],
        "each original producer must arrive exactly once without a timeout"
    );
}
