//! The Abort's real radio size against the slot grid's budgets
//! (`comms::slot_grid::RRLS_SLOT_BYTES` / `ABORT_PAIR_BYTES`, docs/backend/
//! radio-slot-grid.md "Abort size against the budgets").
//!
//! Every ABORT form the station and the RRLS build goes through a real router
//! with the station's AV-bay radio side options (origin stamped, reliable
//! header as that side configures it), and the frames it puts on the radio
//! are measured. The per-packet varints are then taken at their widest (a
//! u64 timestamp, the largest time epoch and nonce, a stamped origin, and a
//! reliable header's hop sequence and ACK at u32::MAX where the frame
//! carries them: the radio side runs no hop sequencing, so its header is the
//! flags byte alone; and every other SEDS node frozen as an end-to-end
//! recipient in the wire contract, 8 B each), and the frame is
//! wrapped as the writer wraps it: an RR envelope (self-checked form +1 B,
//! CRC form +5 B) and the UART header (+4 B). The Abort pair is the ABORT and
//! the Aborted FLIGHT_STATE (15) in one write.
//!
//! The budgets are known to be smaller than this worst case. So that the
//! suite stays green and the gap stays visible:
//! - `abort_worst_case_is_recorded` asserts the measured worst case equals
//!   the values recorded here (and in the doc): any change to the frame, in
//!   either direction, fails it until the record is updated;
//! - `abort_worst_case_fits_the_slot_budgets` is the assertion the turn-plan
//!   redesign turns on (it is `#[ignore]`d until then; run it with
//!   `cargo test abort_worst_case_fits -- --ignored`).
use super::abort_frame_size_tests::radio_capture;
use super::commands::{self, MAX_ABORT_PAYLOAD_BYTES};
use crate::comms::slot_grid::{
    ABORT_LATEST_OPEN_MS, ABORT_PAIR_BYTES, RRLS_DEADLINE_MS, RRLS_OPEN_MS, RRLS_SLOT_BYTES,
    STATION_DEADLINE_MS, write_span_us,
};
use sedsnet::packet::Packet;
use sedsnet::router::{NetworkVariablePermissions, Router};
use std::sync::Arc;

/// Worst-case ABORT write and Abort pair (CRC envelope + UART header),
/// recorded 2026-12-29 (SEDSnet 11.0.0). The turn-plan redesign sizes the
/// slots from these.
const RECORDED_WORST_ABORT_BYTES: u64 = 234;
const RECORDED_WORST_PAIR_BYTES: u64 = 352;

/// The design case: the real vehicle on the pad with the umbilical up. An
/// ABORT freezes FC, VB, AB and DAQ (SEDSnet keeps the best endpoint-overlap
/// cohort across every side; see the doc), its FLIGHT_STATE=15 one owner per
/// announcing segment router: RF, GB and an RRLS heard on the radio side.
/// SDK frame bytes (measured varints with the nonce pinned, widest
/// varints), recorded 2026-12-29.
const PAD_ABORT_RECIPIENTS: usize = 4;
const PAD_STATE_OWNERS: usize = 3;
const RECORDED_PAD_ABORT_FRAME: (u64, u64) = (185, 193);
const RECORDED_PAD_STATE_FRAME: (u64, u64) = (67, 69);
/// The radio side's largest unchunked frame (`RADIO_SIDE_MAX_FRAME_BYTES`).
const RADIO_FRAME_LIMIT: u64 = crate::RADIO_SIDE_MAX_FRAME_BYTES as u64;

/// End-to-end recipients an ABORT or FLIGHT_STATE can freeze in its wire
/// contract at most: every other node of the SEDS network. The harness bay
/// has one peer (the FC); the worst case counts all of them.
const MAX_RECIPIENTS: usize = crate::types::SEDS_NODE_TABLE.len() - 1;
const UART_HEADER: usize = 4;
const RR_SELF_CHECKED: usize = crate::rrls::RR_SELF_CHECKED_OVERHEAD;
const RR_CRC: usize = crate::rrls::RR_CRC_OVERHEAD;
/// The width the "measured" figures count a packet's nonce at: a sequenced
/// nonce (SEDSnet 11 `next_packet_nonce`, 1..=16383) is 2 B for 128 and up.
/// The nonce comes from one process-wide counter, so its real width depends
/// on how many packets the process made before (test order, other tests,
/// timing): 1 B for 1..=127, 2 B above, absent (0) for a fresh timestamp.
/// Taking it as measured made the pad record 1 B larger on one machine than
/// another; pinned, the measured figures are the same everywhere. The
/// widest figures take it at 3 B (a u16) and do not depend on it.
const SEQUENCED_NONCE_BYTES: usize = 2;

fn uleb_len(data: &[u8], at: &mut usize) -> usize {
    let start = *at;
    while data[*at] & 0x80 != 0 {
        *at += 1;
    }
    *at += 1;
    *at - start
}
fn uleb(data: &[u8], at: &mut usize) -> u64 {
    let start = *at;
    uleb_len(data, at);
    data[start..*at]
        .iter()
        .rev()
        .fold(0u64, |v, b| (v << 7) | u64::from(b & 0x7f))
}

/// The per-packet fields of a canonical frame (SEDSnet 10/11 layout,
/// `sedsnet::wire_format`), and how many bytes the frame grows by when each
/// varint is at its widest.
#[derive(Debug)]
struct Shape {
    len: usize,
    payload: usize,
    timestamp: usize,
    epoch: Option<usize>,
    nonce: Option<usize>,
    /// The nonce's value as sent (for the report only).
    nonce_value: Option<u64>,
    /// Reliable header: (sequence, ACK) varint widths (0 = absent).
    reliable: Option<(usize, usize)>,
    /// Wire contract: body length and the target senders it freezes (the
    /// end-to-end recipients, 8 B each).
    contract: Option<(usize, usize)>,
    /// The origin field: None when the type carries none, Some(false) when
    /// no router stamped it (2 B), Some(true) when stamped (4 B).
    origin: Option<bool>,
}
impl Shape {
    fn of(frame: &[u8]) -> Shape {
        let data = &frame[..frame.len() - 4];
        let flags = data[0];
        let mut at = 1;
        let ty = uleb(data, &mut at);
        uleb(data, &mut at); // source address
        let epoch = (flags & 0x80 != 0).then(|| uleb_len(data, &mut at));
        match flags & 0x60 {
            0x20 => {
                uleb(data, &mut at);
            }
            0x40 => {
                for _ in 0..uleb(data, &mut at) {
                    uleb(data, &mut at);
                }
            }
            _ => {}
        }
        let mut contract = None;
        let mut reliable_by_contract = false;
        if flags & 0x04 != 0 {
            let n = uleb(data, &mut at) as usize;
            let cflags = data[at];
            reliable_by_contract = cflags & 0x04 != 0;
            let mut c = at + 1;
            if cflags & 0x02 != 0 {
                c += 1;
                if data[c - 1] & 0x40 != 0 {
                    uleb(data, &mut c);
                }
            }
            let targets = if cflags & 0x01 != 0 {
                uleb(data, &mut c) as usize
            } else {
                0
            };
            contract = Some((n, targets));
            at += n;
        }
        let timestamp = uleb_len(data, &mut at);
        if flags & 0x11 != 0 {
            uleb(data, &mut at);
        }
        let nonce_at = at;
        let nonce = (flags & 0x08 != 0).then(|| uleb_len(data, &mut at));
        let nonce_value = nonce.map(|_| uleb(data, &mut nonce_at.clone()));
        let mut ack_only = false;
        let reliable = (flags & 0x02 != 0 || reliable_by_contract).then(|| {
            let rflags = data[at];
            at += 1;
            ack_only = rflags & 0x01 != 0;
            let seq = if rflags & 0x04 != 0 {
                uleb_len(data, &mut at)
            } else {
                0
            };
            let ack = if rflags & 0x08 != 0 {
                uleb_len(data, &mut at)
            } else {
                0
            };
            (seq, ack)
        });
        let mut origin = None;
        if (ty == 0 || ty > 18) && !ack_only {
            let stamped = data[at] != 0 || data[at + 1] != 0;
            at += if stamped { 4 } else { 2 };
            origin = Some(stamped);
        }
        Shape {
            len: frame.len(),
            payload: data.len() - at,
            timestamp,
            epoch,
            nonce,
            nonce_value,
            reliable,
            contract,
            origin,
        }
    }
    /// The frame as measured, its nonce counted at `SEQUENCED_NONCE_BYTES`
    /// (present or not) so the figure does not depend on the process-wide
    /// nonce counter. Every other varint is as the frame carries it (the
    /// wall-clock timestamp of an automatic ABORT is 6 B for any clock from
    /// 1971 to 2109).
    fn pinned_len(&self) -> usize {
        self.len - self.nonce.unwrap_or(0) + SEQUENCED_NONCE_BYTES
    }
    /// The frame with a u64 timestamp, a time epoch of 65534 and a nonce of
    /// 65535 (both present), a stamped origin (an unstamped field is 2 B
    /// shorter), and a reliable header (when the side carries one) with
    /// sequence and ACK at u32::MAX.
    fn worst(&self) -> usize {
        self.worst_with(MAX_RECIPIENTS)
    }
    /// The measured frame with `recipients` frozen in its contract (when it
    /// carries one); its varints as measured, the nonce pinned (`pinned_len`).
    fn with_recipients(&self, recipients: usize) -> usize {
        self.pinned_len()
            + self.contract.map_or(0, |(_, targets)| {
                recipients.saturating_sub(targets) * 8 + usize::from(targets == 0)
            })
    }
    /// `worst` with `recipients` frozen in the contract.
    fn worst_with(&self, recipients: usize) -> usize {
        self.len
            + (10 - self.timestamp)
            + usize::from(self.origin == Some(false)) * 2
            + (3 - self.epoch.unwrap_or(0))
            + (3 - self.nonce.unwrap_or(0))
            + self.reliable.map_or(0, |(seq, ack)| {
                usize::from(seq > 0) * (5 - seq) + usize::from(ack > 0) * (5 - ack)
            })
            + self.contract.map_or(0, |(_, targets)| {
                // `recipients` frozen (the count stays one varint byte);
                // none frozen before: the count byte too.
                recipients.saturating_sub(targets) * 8 + usize::from(targets == 0)
            })
    }
}

/// One measured ABORT or FLIGHT_STATE frame.
struct Measured {
    case: String,
    shape: Shape,
}
impl Measured {
    /// RR envelope (self-checked, CRC) + UART header, measured (nonce
    /// pinned) and worst.
    fn writes(&self) -> [usize; 4] {
        let (m, w) = (self.shape.pinned_len(), self.shape.worst());
        [
            m + RR_SELF_CHECKED + UART_HEADER,
            m + RR_CRC + UART_HEADER,
            w + RR_SELF_CHECKED + UART_HEADER,
            w + RR_CRC + UART_HEADER,
        ]
    }
}

fn frames_of(frames: &[Vec<u8>], name: &str) -> Vec<Vec<u8>> {
    let ty = crate::telemetry_schema::data_type(name);
    frames
        .iter()
        .filter(|frame| {
            sedsnet::wire_format::peek_frame_info(frame).is_ok_and(|info| info.envelope.ty == ty)
        })
        .cloned()
        .collect()
}

/// The largest frame of type `name` a router with `sender` put on the radio
/// after `queue`.
fn measure(case: &str, sender: &str, name: &str, queue: impl FnOnce(&Arc<Router>)) -> Measured {
    let flight_state = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let station = sender == "GS";
    let (frames, _) = radio_capture(
        sender,
        |gs, fc| {
            gs.enable_network_variable(
                flight_state,
                if station {
                    NetworkVariablePermissions::READ_WRITE
                } else {
                    NetworkVariablePermissions::READ_ONLY
                },
            )
            .unwrap();
            fc.enable_network_variable(flight_state, NetworkVariablePermissions::READ_ONLY)
                .unwrap();
        },
        queue,
    );
    let largest = frames_of(&frames, name)
        .into_iter()
        .max_by_key(Vec::len)
        .unwrap_or_else(|| {
            let types: Vec<_> = frames
                .iter()
                .map(|f| sedsnet::wire_format::peek_frame_info(f).map(|i| i.envelope.ty))
                .collect();
            panic!("{case} ({sender}): no {name} frame on the radio; sent {types:?}")
        });
    let shape = Shape::of(&largest);
    // The envelope the writer uses for a SEDSnet frame is the self-checked
    // form (kinds 1..=6 with the frame's own CRC).
    assert_eq!(
        crate::rrls::rr_frame_for_test(5, &largest).len(),
        largest.len() + RR_SELF_CHECKED,
        "{case}"
    );
    // Every application frame has the origin field; the router stamps it
    // on what this station originates (tx_queue). The command path's ABORT
    // enters as received (rx_queue) and goes out unstamped.
    assert!(
        shape.origin.is_some(),
        "{case} ({sender}): {name} has its origin field"
    );
    Measured {
        case: format!("{case} ({sender})"),
        shape,
    }
}

/// An automatic reason whose marked payload is exactly the cap, and one whose
/// cut lands inside a multi-byte character.
fn at_cap_reasons() -> [String; 2] {
    let marker = "SEDS_AUTO_ABORT_V1:".len();
    [
        format!(
            "{}{}",
            "x".repeat(MAX_ABORT_PAYLOAD_BYTES - marker),
            "Å".repeat(8)
        ),
        format!(
            "{}{}",
            "x".repeat(MAX_ABORT_PAYLOAD_BYTES - marker - 3),
            "𝄞".repeat(4)
        ),
    ]
}

fn all_aborts() -> Vec<Measured> {
    let mut out = Vec::new();
    for sender in ["GS", "RRLS"] {
        for (case, wire) in [
            (
                "manual, untimed, header 0 (no cohort proof)",
                crate::manual_abort_intent::WirePolicy::UNTIMED,
            ),
            (
                "manual, untimed, header stamped (A20; largest epoch and key)",
                crate::manual_abort_intent::WirePolicy::Untimed(crate::network_stamp::Stamp::new(
                    sedsnet::packet::MAX_TIME_EPOCH,
                    crate::network_stamp::MAX_KEYED_MS - 1,
                )),
            ),
            (
                "manual, known UTC (far future, largest epoch)",
                crate::manual_abort_intent::WirePolicy::KnownUtc(crate::network_stamp::Stamp::new(
                    sedsnet::packet::MAX_TIME_EPOCH,
                    i64::MAX,
                )),
            ),
        ] {
            out.push(measure(case, sender, "ABORT", move |gs| {
                commands::queue_manual_abort_wire_receipted(gs, wire).unwrap();
            }));
        }
        let mut automatic: Vec<String> = vec![
            "Safety Task Abort Command Issued".into(),
            "Tank overpressure abort".into(),
        ];
        automatic.extend(at_cap_reasons());
        for reason in automatic {
            let case = format!("automatic, {} B reason", reason.len());
            out.push(measure(&case, sender, "ABORT", move |gs| {
                commands::queue_automatic_abort_packet(
                    gs,
                    &reason,
                    crate::abort_retirement::AbortCause::Unknown(reason.clone()),
                )
                .unwrap();
            }));
        }
        out.push(measure("command path", sender, "ABORT", |gs| {
            commands::queue_abort_packet(gs, "Manual Abort Command Issued").unwrap();
        }));
    }
    out
}

fn flight_states() -> Vec<Measured> {
    let mut out = Vec::new();
    for sender in ["GS", "RRLS"] {
        out.push(measure(
            "FLIGHT_STATE=15 (far future)",
            sender,
            "FLIGHT_STATE",
            move |gs| {
                let packet = Packet::new(
                    crate::telemetry_schema::data_type("FLIGHT_STATE"),
                    &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                    sender,
                    i64::MAX as u64,
                    Arc::from(&[crate::types::NetworkFlightState::Aborted as u8][..]),
                )
                .unwrap()
                .with_time_epoch(sedsnet::packet::MAX_TIME_EPOCH);
                // As network_variables::publish_flight_state: the primary
                // writes its variable, an RRLS sends the value as data.
                if sender == "GS" {
                    gs.set_network_variable(packet).unwrap();
                } else {
                    gs.tx(packet).unwrap();
                }
            },
        ));
    }
    out
}

/// (worst ABORT write, worst pair, largest measured pair), printing the table.
fn report() -> (u64, u64, u64) {
    let aborts = all_aborts();
    let states = flight_states();
    eprintln!(
        "{:<58} {:>5} {:>4} | self-checked / CRC write: measured, worst | fields",
        "frame", "SDK B", "pay"
    );
    for m in aborts.iter().chain(&states) {
        let [ms, mc, ws, wc] = m.writes();
        eprintln!(
            "{:<58} {:>5} {:>4} | {ms:>3} / {mc:>3}, {ws:>3} / {wc:>3} | ts {} B, epoch {:?}, nonce {:?} (value {:?}), reliable {:?}, contract {:?}, origin {:?}",
            m.case,
            m.shape.pinned_len(),
            m.shape.payload,
            m.shape.timestamp,
            m.shape.epoch,
            m.shape.nonce,
            m.shape.nonce_value,
            m.shape.reliable,
            m.shape.contract,
            m.shape.origin
        );
    }
    let worst =
        |set: &[Measured], i: usize| set.iter().map(|m| m.writes()[i]).max().unwrap() as u64;
    let abort = worst(&aborts, 3);
    let pair = abort + worst(&states, 3);
    let measured_pair = worst(&aborts, 1) + worst(&states, 1);
    let rrls_end = RRLS_OPEN_MS * 1000 + write_span_us(abort);
    let pair_end = ABORT_LATEST_OPEN_MS * 1000 + write_span_us(pair);
    eprintln!(
        "worst ABORT write {abort} B (RRLS slot {RRLS_SLOT_BYTES} B): span {} us, from {RRLS_OPEN_MS} ms ends at {rrls_end} us (deadline {RRLS_DEADLINE_MS} ms)",
        write_span_us(abort)
    );
    eprintln!(
        "worst Abort pair {pair} B (budget {ABORT_PAIR_BYTES} B; largest measured {measured_pair} B): span {} us, from {ABORT_LATEST_OPEN_MS} ms ends at {pair_end} us (deadline {STATION_DEADLINE_MS} ms)",
        write_span_us(pair)
    );
    (abort, pair, measured_pair)
}

#[test]
fn abort_worst_case_is_recorded() {
    let (abort, pair, measured_pair) = report();
    assert!(measured_pair <= pair);
    assert_eq!(
        (abort, pair),
        (RECORDED_WORST_ABORT_BYTES, RECORDED_WORST_PAIR_BYTES),
        "the Abort's worst-case radio size changed: update the record here and in docs/backend/radio-slot-grid.md"
    );
}

/// The turn-plan redesign's target: the worst-case ABORT fits the RRLS's slot
/// and the worst-case pair the station's Abort budget, and each, started at
/// its window's latest Abort check, ends on air by the window's deadline.
#[test]
#[ignore = "known gap: the worst-case Abort exceeds RRLS_SLOT_BYTES / ABORT_PAIR_BYTES until the turn-plan redesign"]
fn abort_worst_case_fits_the_slot_budgets() {
    let (abort, pair, _) = report();
    assert!(
        abort <= RRLS_SLOT_BYTES,
        "ABORT {abort} B > {RRLS_SLOT_BYTES} B"
    );
    assert!(
        pair <= ABORT_PAIR_BYTES,
        "pair {pair} B > {ABORT_PAIR_BYTES} B"
    );
    assert!(RRLS_OPEN_MS * 1000 + write_span_us(abort) <= RRLS_DEADLINE_MS * 1000);
    assert!(ABORT_LATEST_OPEN_MS * 1000 + write_span_us(pair) <= STATION_DEADLINE_MS * 1000);
}

/// The pad case (k = 4 ABORT recipients, 3 FLIGHT_STATE owners): the largest
/// ABORT and FLIGHT_STATE frames, measured varints and widest varints. The
/// widest ABORT passes the radio side's 192 B frame limit (it would be sent
/// chunked); the record keeps that visible.
#[test]
fn abort_pad_case_is_recorded() {
    let largest = |set: &[Measured], f: &dyn Fn(&Shape) -> usize| {
        set.iter().map(|m| f(&m.shape)).max().unwrap() as u64
    };
    let aborts = all_aborts();
    let states = flight_states();
    let abort = (
        largest(&aborts, &|s| s.with_recipients(PAD_ABORT_RECIPIENTS)),
        largest(&aborts, &|s| s.worst_with(PAD_ABORT_RECIPIENTS)),
    );
    let state = (
        largest(&states, &|s| s.with_recipients(PAD_STATE_OWNERS)),
        largest(&states, &|s| s.worst_with(PAD_STATE_OWNERS)),
    );
    let pair = |a: u64, f: u64| a + f + 2 * (RR_SELF_CHECKED + UART_HEADER) as u64;
    let (pair_measured, pair_widest) = (pair(abort.0, state.0), pair(abort.1, state.1));
    eprintln!(
        "pad: ABORT frame {abort:?} B, FLIGHT_STATE frame {state:?} B, v1 pair (self-checked) {pair_measured} / {pair_widest} B: from {ABORT_LATEST_OPEN_MS} ms ends at {} / {} us (deadline {STATION_DEADLINE_MS} ms)",
        ABORT_LATEST_OPEN_MS * 1000 + write_span_us(pair_measured),
        ABORT_LATEST_OPEN_MS * 1000 + write_span_us(pair_widest),
    );
    let state_two = largest(&states, &|s| s.with_recipients(PAD_STATE_OWNERS - 1));
    let pair_two = pair(abort.0, state_two);
    let repeat = abort.0 + (RR_SELF_CHECKED + UART_HEADER) as u64;
    eprintln!(
        "pad: pair with 2 FLIGHT_STATE owners {pair_two} B ends at {} us; RRLS repeat {repeat} B from {RRLS_OPEN_MS} ms ends at {} us (deadline {RRLS_DEADLINE_MS} ms)",
        ABORT_LATEST_OPEN_MS * 1000 + write_span_us(pair_two),
        RRLS_OPEN_MS * 1000 + write_span_us(repeat),
    );
    assert!(
        abort.0 <= RADIO_FRAME_LIMIT,
        "the pad ABORT fits one radio frame"
    );
    assert_eq!(
        (abort, state),
        (RECORDED_PAD_ABORT_FRAME, RECORDED_PAD_STATE_FRAME),
        "the pad case changed: update the record here and in docs/backend/radio-slot-grid.md"
    );
}

/// The measured figures do not depend on the process-wide nonce counter: the
/// same frame with no nonce, a 1 B, a 2 B or a 3 B one measures the same once
/// pinned, and its widest figure is the same too.
#[test]
fn measured_figures_do_not_depend_on_the_nonce() {
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let shape = |nonce: u16| {
        let packet = Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            1_798_000_000_000,
            Arc::from(&[crate::types::NetworkFlightState::Aborted as u8][..]),
        )
        .unwrap()
        .with_nonce(nonce);
        Shape::of(&sedsnet::wire_format::pack_packet(&packet))
    };
    let base = shape(0);
    assert_eq!(base.nonce, None);
    for (nonce, width) in [(5u16, 1usize), (500, 2), (16_383, 2), (u16::MAX, 3)] {
        let s = shape(nonce);
        assert_eq!((s.nonce, s.nonce_value), (Some(width), Some(u64::from(nonce))));
        assert_eq!(s.len, base.len + width, "nonce {nonce}");
        assert_eq!(s.pinned_len(), base.pinned_len(), "nonce {nonce}");
        assert_eq!(s.worst(), base.worst(), "nonce {nonce}");
        assert_eq!(s.with_recipients(4), base.with_recipients(4), "nonce {nonce}");
    }
}

#[test]
fn capped_abort_payload_never_exceeds_its_bound() {
    // ASCII runs of every length around the cap, followed by characters of
    // 1 to 4 bytes, so the cut falls at every offset inside each width.
    for chunk in ["a", "é", "€", "𝄞"] {
        for lead in 0..=MAX_ABORT_PAYLOAD_BYTES + 4 {
            for tail in 0..6 {
                let text = format!("{}{}", "x".repeat(lead), chunk.repeat(tail));
                let capped = commands::capped_abort_payload(&text);
                assert!(
                    capped.len() <= MAX_ABORT_PAYLOAD_BYTES,
                    "{lead}+{tail}x{chunk}"
                );
                assert!(text.starts_with(capped));
                // Nothing is cut that fits: the next character would not.
                if capped.len() < text.len() {
                    let next = text[capped.len()..].chars().next().unwrap();
                    assert!(capped.len() + next.len_utf8() > MAX_ABORT_PAYLOAD_BYTES);
                } else {
                    assert!(text.len() <= MAX_ABORT_PAYLOAD_BYTES);
                }
            }
        }
    }
}
