//! The radio test mode's transmit filter at the raw-UART boundary.
use super::*;
use crate::radio_reject_test::{FILTER_RELAY, FILTER_SILENT, egress_rejected};

fn frames() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // A direct AV-bay data frame (RR kind 5) and the primary's HEALTH (kind 0).
    let direct = build_raw_uart_command_frame(&crate::rrls::rr_frame_for_test(5, b"sdk")).unwrap();
    let health = build_raw_uart_command_frame(&crate::rrls::rr_frame_for_test(0, &[0; 9])).unwrap();
    let mut both = direct.clone();
    both.extend_from_slice(&health);
    (direct, health, both)
}

#[test]
fn force_relay_keeps_the_rrls_frame_of_a_write_and_drops_the_av_bay_one() {
    let (direct, health, both) = frames();
    let kept = radio_test_wire_with(&both, |p| !egress_rejected(FILTER_RELAY, p));
    assert_eq!(kept.as_deref(), Some(&health[..]));
    assert_eq!(
        radio_test_wire_with(&health, |p| !egress_rejected(FILTER_RELAY, p)),
        None,
        "nothing rejected"
    );
    assert_eq!(
        radio_test_wire_with(&direct, |p| !egress_rejected(FILTER_RELAY, p)).as_deref(),
        Some(&[][..])
    );
    let silent = radio_test_wire_with(&both, |p| !egress_rejected(FILTER_SILENT, p));
    assert_eq!(silent.as_deref(), Some(&[][..]));
    // A truncated or foreign tail is dropped, never written half-framed.
    let mut junk = health.clone();
    junk.extend_from_slice(&[0xA5, 0x5A, 200, 0, 1]);
    assert_eq!(
        radio_test_wire_with(&junk, |_| true).as_deref(),
        Some(&health[..])
    );
}

#[test]
fn a_rejected_frame_counts_as_written_and_never_reaches_the_uart() {
    let (_, health, both) = frames();
    let mut written = Vec::new();
    let mut accepted = 0;
    write_radio_kept(Some(health.clone()), &both, &mut accepted, |wire, n| {
        written.extend_from_slice(wire);
        *n = wire.len();
        Ok(())
    })
    .unwrap();
    assert_eq!(written, health);
    assert_eq!(
        accepted,
        both.len(),
        "the dropped frame was sent, as far as pacing knows"
    );
    // Everything rejected: no write at all.
    let mut accepted = 0;
    write_radio_kept(Some(Vec::new()), &both, &mut accepted, |_, _| {
        panic!("nothing to write")
    })
    .unwrap();
    assert_eq!(accepted, both.len());
    // No test: the write is untouched.
    let mut accepted = 0;
    write_radio_kept(None, &both, &mut accepted, |wire, n| {
        *n = wire.len() - 1;
        Err(std::io::ErrorKind::WouldBlock.into())
    })
    .unwrap_err();
    assert_eq!(accepted, both.len() - 1);
    // Off, or not the recovery radio: nothing is filtered.
    assert_eq!(radio_test_wire(true, &both), None);
    assert_eq!(radio_test_wire(false, &both), None);
}
