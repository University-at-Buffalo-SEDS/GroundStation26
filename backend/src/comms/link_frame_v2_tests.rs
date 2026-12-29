use super::*;
use crate::comms::{RawUartFrameKind, RawUartFrameWait, take_v2_framed_payload_with_clock};
use std::time::{Duration, Instant};

/// A synthetic SEDSnet-shaped frame: bytes followed by their CRC32-LE.
fn sdk_like(len: usize, seed: u8) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| seed.wrapping_add(i as u8)).collect();
    // A SEDSnet frame never starts with an RR marker byte (>= 0xE0).
    v[0] = 0x11;
    let crc = crc32fast::hash(&v);
    v.extend_from_slice(&crc.to_le_bytes());
    v
}
fn take(rx: &mut Vec<u8>, wait: &mut RawUartFrameWait) -> Option<(RawUartFrameKind, Vec<u8>)> {
    take_at(rx, wait, 0)
}
fn take_at(
    rx: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    ms: u64,
) -> Option<(RawUartFrameKind, Vec<u8>)> {
    take_v2_framed_payload_with_clock(rx, wait, Instant::now(), Some(ms)).unwrap()
}
fn v2_wait() -> RawUartFrameWait {
    RawUartFrameWait {
        framing: crate::comms::LinkFraming::V2,
        ..RawUartFrameWait::default()
    }
}

#[test]
fn crc8_is_crc8_smbus() {
    assert_eq!(crc8(b"123456789"), 0xF4);
    assert_eq!(crc8(&[]), 0);
}

#[test]
fn the_header_round_trips_every_field() {
    for (sync, node, len, class, end, relay) in [
        (Sync::SedsNet, NODE_GS, 1, LinkClass::Normal, false, false),
        (Sync::Link, NODE_RF, 2047, LinkClass::Safety, true, true),
        (Sync::Ascii, 7, 300, LinkClass::Control, false, true),
        (Sync::SedsNet, NODE_RRLS, 183, LinkClass::Bulk, true, false),
    ] {
        let header = Header {
            sync,
            end_of_turn: end,
            node,
            len,
            class,
            relay_repeat: relay,
        };
        let bytes = header.encode();
        assert_eq!(bytes[1] & 0b1110_1000, 0b0100_0000, "0 1 0 E r n n n");
        assert_eq!(Header::decode(&bytes), Some(header));
    }
}

#[test]
fn a_damaged_or_foreign_header_is_rejected() {
    let good = Header {
        sync: Sync::SedsNet,
        end_of_turn: false,
        node: NODE_GS,
        len: 40,
        class: LinkClass::Normal,
        relay_repeat: false,
    }
    .encode();
    assert!(Header::decode(&good).is_some());
    // Any single flipped bit fails the CRC-8 or the fixed bits.
    for byte in 0..HEADER_BYTES {
        for bit in 0..8 {
            let mut bad = good;
            bad[byte] ^= 1 << bit;
            assert_eq!(Header::decode(&bad), None, "byte {byte} bit {bit}");
        }
    }
    // Version 1 headers are not v2 headers.
    assert_eq!(Header::decode(&[0xA5, 0x5A, 40, 0, 0]), None);
    assert_eq!(Header::decode(&[0xA6, 0x5B, 40, 0, 0]), None);
    // Zero length and reserved bits are refused even with a matching CRC.
    for word in [0u16, 40 | (1 << 14), 40 | (1 << 15)] {
        let [lo, hi] = word.to_le_bytes();
        let head = [SYNC_SEDSNET, 0x41, lo, hi];
        let bytes = [head[0], head[1], lo, hi, crc8(&head)];
        assert_eq!(Header::decode(&bytes), None, "{word:#x}");
    }
    assert!(build(Sync::SedsNet, NODE_GS, &[]).is_err());
    assert!(build(Sync::SedsNet, NODE_GS, &vec![0; MAX_LEN + 1]).is_err());
}

/// Design 4.1 (answer 10, row L7): a station write leaves without the RR
/// envelope, as its bare SEDSnet frame from node 1, and the 5 B header with
/// CRC-8 costs what version 1's 4 B header and 1 B RR marker did.
#[test]
fn a_station_write_goes_bare_in_b5_at_the_same_size() {
    let sdk = sdk_like(120, 3);
    let v1_body = crate::rrls::encode_envelope(5, &sdk);
    assert_eq!(v1_body.len(), sdk.len() + 1, "self-checked envelope");
    let v1_wire = crate::comms::build_raw_uart_command_frame(&v1_body).unwrap();
    let v2_wire = encode_v1_body(NODE_GS, true, &v1_body).unwrap();
    assert_eq!(v2_wire.len(), v1_wire.len(), "same size on the wire");
    let header = Header::decode(&v2_wire).unwrap();
    assert_eq!(header.sync, Sync::SedsNet);
    assert_eq!(header.node, NODE_GS);
    assert_eq!(header.class, LinkClass::Normal);
    assert!(!header.relay_repeat && !header.end_of_turn);
    assert_eq!(&v2_wire[HEADER_BYTES..], &sdk[..], "no RR marker");
    // Other RR kinds (mesh control, relays) keep the envelope, in B6.
    let health = crate::rrls::encode_envelope(0, b"health!!!");
    let wire = encode_v1_body(NODE_GS, true, &health).unwrap();
    assert_eq!(Header::decode(&wire).unwrap().sync, Sync::Link);
    assert_eq!(&wire[HEADER_BYTES..], &health[..]);
    let relay = crate::rrls::encode_envelope(1, &sdk);
    let wire = encode_v1_body(NODE_RRLS, true, &relay).unwrap();
    let header = Header::decode(&wire).unwrap();
    assert_eq!((header.sync, header.node), (Sync::Link, NODE_RRLS));
    // A station write whose payload lacks its own CRC keeps the CRC-form
    // envelope, in B6.
    let plain = crate::rrls::encode_envelope(5, b"no crc here");
    let wire = encode_v1_body(NODE_GS, true, &plain).unwrap();
    assert_eq!(Header::decode(&wire).unwrap().sync, Sync::Link);
}

/// What goes out comes back as version 1 carried it, so the mesh and the
/// RRLS see the same bodies as before.
#[test]
fn received_frames_come_back_in_version_1_terms() {
    let sdk = sdk_like(60, 9);
    let station_body = crate::rrls::encode_envelope(5, &sdk);
    let mut rx = Vec::new();
    rx.extend(encode_v1_body(NODE_GS, true, &station_body).unwrap());
    rx.extend(build(Sync::SedsNet, NODE_RF, &sdk).unwrap());
    let health = crate::rrls::encode_envelope(0, b"health!!!");
    rx.extend(encode_v1_body(NODE_RRLS, true, &health).unwrap());
    let beacon = crate::comms::slot_grid::beacon_v2_bytes(3, 1, 0b111);
    rx.extend(build(Sync::Link, NODE_RF, &beacon).unwrap());
    let mut wait = v2_wait();
    assert_eq!(
        take(&mut rx, &mut wait),
        Some((RawUartFrameKind::Command, station_body))
    );
    assert_eq!(
        take(&mut rx, &mut wait),
        Some((RawUartFrameKind::Data, sdk))
    );
    assert_eq!(
        take(&mut rx, &mut wait),
        Some((RawUartFrameKind::Command, health))
    );
    assert_eq!(
        take(&mut rx, &mut wait),
        Some((RawUartFrameKind::Command, beacon))
    );
    assert_eq!(take(&mut rx, &mut wait), None);
    assert!(rx.is_empty());
}

#[test]
fn a_beacon_from_a_ground_node_is_dropped() {
    let beacon = crate::comms::slot_grid::beacon_v2_bytes(3, 1, 0b111);
    let next = sdk_like(30, 1);
    let mut rx = build(Sync::Link, NODE_GS, &beacon).unwrap();
    rx.extend(build(Sync::SedsNet, NODE_RF, &next).unwrap());
    let mut wait = v2_wait();
    assert_eq!(
        take(&mut rx, &mut wait),
        Some((RawUartFrameKind::Data, next))
    );
}

#[test]
fn the_receiver_resynchronises_on_valid_headers_only() {
    let a = sdk_like(80, 1);
    let b = sdk_like(40, 2);
    let mut rx = vec![0xB5, 0x41, 0xFF, 0x00, 0x13, 0xA5, 0x5A, 0x00];
    rx.extend(build(Sync::SedsNet, NODE_RF, &a).unwrap());
    // A frame whose payload is damaged: refused, then the next one is found.
    let mut damaged = build(Sync::SedsNet, NODE_RF, &b).unwrap();
    damaged[HEADER_BYTES + 3] ^= 0x40;
    rx.extend(damaged);
    rx.extend(build(Sync::SedsNet, NODE_RF, &b).unwrap());
    let mut wait = v2_wait();
    assert_eq!(take(&mut rx, &mut wait), Some((RawUartFrameKind::Data, a)));
    let mut errors = 0;
    let found = loop {
        match take_v2_framed_payload_with_clock(&mut rx, &mut wait, Instant::now(), Some(0)) {
            Err(_) => errors += 1,
            Ok(found) => break found,
        }
    };
    assert_eq!(errors, 1, "the damaged payload fails its CRC32 once");
    assert_eq!(found, Some((RawUartFrameKind::Data, b)));
}

#[test]
fn a_frame_split_across_reads_is_reassembled_and_a_stuck_one_expires() {
    let a = sdk_like(100, 4);
    let wire = build(Sync::SedsNet, NODE_RF, &a).unwrap();
    let mut wait = v2_wait();
    let mut rx = Vec::new();
    for chunk in wire.chunks(7) {
        assert_eq!(take_at(&mut rx, &mut wait, 0), None);
        rx.extend_from_slice(chunk);
    }
    assert_eq!(
        take_at(&mut rx, &mut wait, 0),
        Some((RawUartFrameKind::Data, a))
    );
    // A header whose body never arrives expires after the timeout and frees
    // the frame behind it.
    let b = sdk_like(20, 5);
    let mut rx = wire[..30].to_vec();
    let mut wait = v2_wait();
    assert_eq!(take_at(&mut rx, &mut wait, 1_000), None);
    rx.extend(build(Sync::SedsNet, NODE_RF, &b).unwrap());
    // The stuck header claims more than is buffered: still waiting.
    let timeout = wait.timeout.as_millis() as u64;
    let mut out = None;
    for step in 0..200u64 {
        let now = 1_000 + step * timeout / 50;
        if let Ok(Some(frame)) =
            take_v2_framed_payload_with_clock(&mut rx, &mut wait, Instant::now(), Some(now))
        {
            out = Some((now, frame));
            break;
        }
    }
    let (at, frame) = out.expect("the frame behind expires free");
    assert!(at - 1_000 >= timeout, "not before the timeout ({at})");
    assert_eq!(frame, (RawUartFrameKind::Data, b));
    let _ = Duration::ZERO;
}

/// Reviewer LOW (as version 1): after a payload fails its CRC32, a header
/// inside the failed frame's bytes is not taken unless its whole frame is
/// valid. Here a false header inside the damaged payload claims 300 B: taken,
/// it would swallow the next real frame until the timeout.
#[test]
fn nothing_inside_a_failed_frame_is_taken_for_a_header() {
    let mut inner = vec![0x22; 60];
    let fake = Header {
        sync: Sync::SedsNet,
        end_of_turn: false,
        node: NODE_RF,
        len: 300,
        class: LinkClass::Normal,
        relay_repeat: false,
    }
    .encode();
    inner[10..15].copy_from_slice(&fake);
    let crc = crc32fast::hash(&inner);
    inner.extend_from_slice(&crc.to_le_bytes());
    let mut damaged = build(Sync::SedsNet, NODE_RF, &inner).unwrap();
    damaged[HEADER_BYTES + 2] ^= 0x01;
    let next = sdk_like(40, 9);
    let mut rx = damaged;
    rx.extend(build(Sync::SedsNet, NODE_RF, &next).unwrap());
    let mut wait = v2_wait();
    let mut errors = 0;
    let found = loop {
        match take_v2_framed_payload_with_clock(&mut rx, &mut wait, Instant::now(), Some(0)) {
            Err(_) => errors += 1,
            Ok(found) => break found,
        }
    };
    assert_eq!(errors, 1, "only the damaged frame fails");
    assert_eq!(
        found,
        Some((RawUartFrameKind::Data, next)),
        "at once, no timeout"
    );
}
