use super::*;
/// A payload carrying its own trailing CRC, like an SDK frame.
fn self_checked_payload(len: usize) -> Vec<u8> {
    let mut p: Vec<u8> = (0..len as u8).map(|b| b.wrapping_mul(37) ^ 0x5a).collect();
    p.extend_from_slice(&crc(&p).to_le_bytes());
    p
}
#[test]
fn every_kind_round_trips_in_both_forms_with_the_documented_overhead() {
    let plain = b"no own crc".to_vec();
    let checked = self_checked_payload(20);
    for kind in 0..=RR_MAX_KIND {
        let crc_form = encode(kind, &plain);
        assert_eq!(crc_form[0], 0xE0 + kind);
        assert_eq!(crc_form.len(), plain.len() + RR_CRC_OVERHEAD);
        assert_eq!(decode(&crc_form), Some((kind, &plain[..])));
        assert_eq!(kind_of(&crc_form), Some(kind));
        assert_eq!(payload_unchecked(&crc_form), Some(&plain[..]));
        let wrapped = encode(kind, &checked);
        if (1..=6).contains(&kind) {
            assert_eq!(wrapped[0], RR_SELF_CHECKED[usize::from(kind - 1)]);
            assert_eq!(wrapped.len(), checked.len() + RR_SELF_CHECKED_OVERHEAD);
        } else {
            assert_eq!(
                wrapped[0],
                0xE0 + kind,
                "kind {kind} never uses the self-checked form"
            );
            assert_eq!(wrapped.len(), checked.len() + RR_CRC_OVERHEAD);
        }
        assert_eq!(decode(&wrapped), Some((kind, &checked[..])), "kind {kind}");
        assert_eq!(kind_of(&wrapped), Some(kind));
        assert_eq!(payload_unchecked(&wrapped), Some(&checked[..]));
        assert!(envelope_valid(&wrapped) && is_envelope(&wrapped));
    }
    assert_eq!(RR_SELF_CHECKED, [0xF3, 0xF5, 0xF6, 0xF9, 0xFA, 0xFC]);
}
#[test]
fn the_self_checked_form_needs_a_payload_that_verifies_itself() {
    // Too short (an empty body with its CRC) and a wrong trailing CRC.
    let empty = crc(&[]).to_le_bytes().to_vec();
    let mut wrong = self_checked_payload(12);
    *wrong.last_mut().unwrap() ^= 1;
    for kind in 1..=6 {
        for payload in [&empty, &wrong, &Vec::new()] {
            let e = encode(kind, payload);
            assert_eq!(e[0], 0xE0 + kind);
            assert_eq!(decode(&e), Some((kind, &payload[..])));
        }
        assert_eq!(encode(kind, &self_checked_payload(1)).len(), 5 + 1);
    }
}
#[test]
fn single_bit_errors_in_a_marker_are_always_rejected() {
    let plain = b"health-ish".to_vec();
    let checked = self_checked_payload(16);
    for kind in 0..=RR_MAX_KIND {
        for payload in [&plain, &checked] {
            let good = encode(kind, payload);
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[0] ^= 1 << bit;
                assert_eq!(decode(&bad), None, "kind {kind} marker bit {bit}");
            }
        }
    }
    // A self-checked marker with one flipped bit is never another
    // self-checked marker; at most (bit 4) it is a CRC-form marker,
    // whose outer CRC check rejects it (above).
    for &marker in &RR_SELF_CHECKED {
        for bit in 0..8 {
            match rr_marker(marker ^ (1 << bit)) {
                None => {}
                Some((kind, false)) => {
                    assert_eq!((kind, bit), (marker & 0x0F, 4), "{marker:#x} bit {bit}")
                }
                Some(other) => panic!("{marker:#x} bit {bit} decodes as {other:?}"),
            }
        }
    }
    for marker in 0xF1..=0xFFu8 {
        assert_eq!(
            rr_marker(marker).is_some(),
            RR_SELF_CHECKED.contains(&marker)
        );
    }
    for marker in 0..0xE0u8 {
        assert_eq!(rr_marker(marker), None);
        assert!(!is_envelope(&[marker]));
    }
}
#[test]
fn any_payload_or_crc_corruption_is_rejected() {
    let plain = b"settings or control body".to_vec();
    let checked = self_checked_payload(24);
    for kind in [0, 2, 5, 6, 11, 16] {
        for payload in [&plain, &checked] {
            let good = encode(kind, payload);
            for byte in 1..good.len() {
                for bit in 0..8 {
                    let mut bad = good.clone();
                    bad[byte] ^= 1 << bit;
                    assert_eq!(decode(&bad), None, "kind {kind} byte {byte} bit {bit}");
                    assert!(!envelope_valid(&bad));
                }
            }
            assert_eq!(decode(&good[..good.len() - 1]), None, "truncated");
        }
    }
    assert_eq!(decode(&[]), None);
    assert_eq!(decode(&[0xE0, 0, 0, 0]), None, "shorter than the CRC form");
}
