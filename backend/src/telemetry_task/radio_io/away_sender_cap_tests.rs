//! Held relayed senders are capped while the umbilical is away: forged radio
//! senders cannot hold one frame each without bound. At most
//! `MAX_HELD_RELAYED_SENDERS` relayed senders are held per kind, the oldest
//! dropped for the newest; the station's own senders (GS, RRLS) and the
//! boards' (aliases included) are never dropped and do not count. Each
//! drop is reported: a journal line and an operator warning.
use super::away_drops::MAX_HELD_RELAYED_SENDERS;
use super::*;

const AUTO: &[u8] = b"SEDS_AUTO_ABORT_V1:forged";

fn frame(name: &str, sender: &str, stamp: u64, payload: &[u8]) -> Vec<u8> {
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            stamp,
            Arc::from(payload.to_vec()),
        )
        .unwrap(),
    )
    .to_vec()
}

struct Away {
    activity: TransportTxActivity,
    sender: mpsc::UnboundedSender<(u8, Vec<u8>)>,
    queue: mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
    backlog: WireBacklog,
    drops: super::away_drops::AwayDrops,
}
impl Away {
    fn new() -> Self {
        crate::telemetry_schema::initialize().unwrap();
        let (sender, queue) = mpsc::unbounded_channel();
        Self {
            activity: TransportTxActivity::default(),
            sender,
            queue,
            backlog: WireBacklog::new(true),
            drops: super::away_drops::AwayDrops::default(),
        }
    }
    /// Queue one frame as the side handler does, then one worker pass.
    fn queue(&mut self, priority: u8, bytes: Vec<u8>) {
        let classifier = RecoveryFrameClassifier::default();
        let sender = self.sender.clone();
        self.activity
            .try_enqueue_owned(classifier.classify(&bytes), bytes, |owned| {
                sender
                    .send((priority, owned))
                    .map_err(|_| sedsnet::TelemetryError::HandlerError("closed"))
            })
            .unwrap();
        assert!(self.backlog.move_queue_while_away(
            &mut self.queue,
            || true,
            None,
            Some(&self.activity),
            &mut self.drops,
        ));
    }
    /// The report the worker would give now: journal line and notification.
    fn report(&self) -> Option<(String, Option<String>)> {
        self.drops.lines("umbilical_comms", false)
    }
    /// The held frames as (type name, sender, payload), and the owner count.
    fn held(mut self) -> (Vec<(String, String, Vec<u8>)>, usize) {
        let owners = self.activity.owners.lock().unwrap().len();
        let held = std::iter::from_fn(|| self.backlog.pop())
            .map(|(_, bytes)| {
                let packet = serialize::unpack_packet(&bytes).unwrap();
                let ty = if packet.data_type() == crate::telemetry_schema::data_type("ABORT") {
                    "ABORT"
                } else {
                    "FLIGHT_STATE"
                };
                (
                    ty.to_string(),
                    packet.sender().to_string(),
                    packet.payload().to_vec(),
                )
            })
            .collect();
        (held, owners)
    }
}

/// Fail first: 100 forged senders' automatic ABORTs used to hold 100 frames
/// (and 100 owners). Now the newest 16 are held and the rest released.
#[test]
fn forged_senders_hold_at_most_the_cap_per_kind() {
    let mut away = Away::new();
    for n in 0..100u64 {
        away.queue(0, frame("ABORT", &format!("FORGED{n}"), n + 1, AUTO));
    }
    let (held, owners) = away.held();
    assert_eq!(held.len(), MAX_HELD_RELAYED_SENDERS, "held {}", held.len());
    assert_eq!(
        owners, MAX_HELD_RELAYED_SENDERS,
        "dropped frames release their owners"
    );
    let mut senders: Vec<_> = held.iter().map(|(_, s, _)| s.clone()).collect();
    senders.sort();
    let mut newest: Vec<_> = (100 - MAX_HELD_RELAYED_SENDERS as u64..100)
        .map(|n| format!("FORGED{n}"))
        .collect();
    newest.sort();
    assert_eq!(senders, newest, "the oldest are dropped for the newest");
}

/// Each kind has its own cap: a flood of every kind holds 16 of each.
#[test]
fn each_kind_is_capped_on_its_own() {
    let mut away = Away::new();
    for n in 0..40u64 {
        let sender = format!("FORGED{n}");
        away.queue(0, frame("ABORT", &sender, n + 1, b"operator"));
        away.queue(0, frame("ABORT", &sender, n + 1, AUTO));
        away.queue(16, frame("FLIGHT_STATE", &sender, n + 1, &[15]));
    }
    let (held, owners) = away.held();
    assert_eq!(held.len(), 3 * MAX_HELD_RELAYED_SENDERS);
    assert_eq!(owners, 3 * MAX_HELD_RELAYED_SENDERS);
}

/// The operator ABORT (and the station's automatic ABORT and Abort state)
/// survive a flood of forged ABORTs of every kind, from either station
/// sender, whatever came first; they do not count toward the cap.
#[test]
fn the_operator_abort_survives_a_flood_of_forged_senders() {
    for station in [crate::types::Board::GroundStation.sender_id(), "RRLS"] {
        let mut away = Away::new();
        away.queue(0, frame("ABORT", station, 1, b"SEDS_MANUAL_ABORT_V1:"));
        away.queue(0, frame("ABORT", station, 2, b"SEDS_AUTO_ABORT_V1:station"));
        away.queue(16, frame("FLIGHT_STATE", station, 3, &[15]));
        for n in 0..100u64 {
            let sender = format!("FORGED{n}");
            away.queue(0, frame("ABORT", &sender, 10 + n, b"SEDS_MANUAL_ABORT_V1:"));
            away.queue(0, frame("ABORT", &sender, 10 + n, AUTO));
            away.queue(16, frame("FLIGHT_STATE", &sender, 10 + n, &[15]));
        }
        let (held, owners) = away.held();
        let own: Vec<_> = held.iter().filter(|(_, s, _)| s == station).collect();
        assert!(
            own.iter()
                .any(|(ty, _, p)| ty == "ABORT" && p.as_slice() == b"SEDS_MANUAL_ABORT_V1:"),
            "{station}: the operator ABORT was dropped"
        );
        assert!(
            own.iter()
                .any(|(ty, _, p)| ty == "ABORT" && p.as_slice() == b"SEDS_AUTO_ABORT_V1:station"),
            "{station}: the station's automatic ABORT was dropped"
        );
        assert!(
            own.iter()
                .any(|(ty, _, p)| ty == "FLIGHT_STATE" && p.as_slice() == [15]),
            "{station}: the station's Abort state was dropped"
        );
        assert_eq!(own.len(), 3);
        assert_eq!(held.len(), 3 + 3 * MAX_HELD_RELAYED_SENDERS);
        assert_eq!(owners, held.len());
    }
}

/// The real boards fit well inside the cap: every board's automatic ABORT
/// is held beside the station's.
#[test]
fn every_board_relay_is_held_under_the_cap() {
    let mut away = Away::new();
    let boards = ["VB", "AB", "FC", "RF", "PB", "GW", "DAQ"];
    away.queue(0, frame("ABORT", "GS", 1, b"SEDS_AUTO_ABORT_V1:station"));
    for (n, board) in boards.iter().enumerate() {
        away.queue(
            0,
            frame(
                "ABORT",
                board,
                2 + n as u64,
                b"SEDS_AUTO_ABORT_V1:tank overpressure",
            ),
        );
    }
    let (held, _) = away.held();
    assert_eq!(held.len(), 1 + boards.len());
}

/// Fail first: a forged flood used to push out real board frames (the
/// Valve Board's relayed overpressure ABORT, its "Valve board abort command"
/// echo, which is operator kind, and its Abort state). Every board sender,
/// aliases included, is now known and never dropped.
#[test]
fn every_real_board_abort_survives_a_forged_flood() {
    let mut away = Away::new();
    let boards = ["VB", "AB", "FC", "RF", "PB", "GB", "GW", "DAQ", "DAQB"];
    for (n, board) in boards.iter().enumerate() {
        let at = 1 + 3 * n as u64;
        away.queue(
            0,
            frame("ABORT", board, at, b"SEDS_AUTO_ABORT_V1:tank overpressure"),
        );
        away.queue(
            0,
            frame("ABORT", board, at + 1, b"Valve board abort command"),
        );
        away.queue(16, frame("FLIGHT_STATE", board, at + 2, &[15]));
    }
    for n in 0..100u64 {
        let sender = format!("FORGED{n}");
        away.queue(0, frame("ABORT", &sender, 100 + n, b"forged"));
        away.queue(0, frame("ABORT", &sender, 100 + n, AUTO));
        away.queue(16, frame("FLIGHT_STATE", &sender, 100 + n, &[15]));
    }
    let (held, owners) = away.held();
    for board in boards {
        let own: Vec<_> = held.iter().filter(|(_, s, _)| s == board).collect();
        assert!(
            own.iter().any(|(ty, _, p)| ty == "ABORT"
                && p.as_slice() == b"SEDS_AUTO_ABORT_V1:tank overpressure"),
            "{board}: its automatic ABORT was dropped"
        );
        assert!(
            own.iter()
                .any(|(ty, _, p)| ty == "ABORT" && p.as_slice() == b"Valve board abort command"),
            "{board}: its abort echo was dropped"
        );
        assert!(
            own.iter()
                .any(|(ty, _, p)| ty == "FLIGHT_STATE" && p.as_slice() == [15]),
            "{board}: its Abort state was dropped"
        );
    }
    assert_eq!(held.len(), 3 * boards.len() + 3 * MAX_HELD_RELAYED_SENDERS);
    assert_eq!(owners, held.len());
}

/// A cap drop is reported: the journal names the kind and sender address,
/// and the operator is warned (rate-limited with the other away drops),
/// saying when operator ABORTs were among the dropped frames.
#[test]
fn a_cap_drop_is_journaled_and_warns_the_operator() {
    let mut away = Away::new();
    assert!(away.report().is_none());
    for n in 0..(MAX_HELD_RELAYED_SENDERS as u64 - 1) {
        away.queue(0, frame("ABORT", &format!("FORGED{n}"), n + 1, AUTO));
    }
    assert!(away.report().is_none(), "under the cap nothing is dropped");
    away.queue(0, frame("ABORT", "FORGEDX", 99, AUTO));
    away.queue(0, frame("ABORT", "FORGEDY", 100, AUTO));
    let (journal, warning) = away.report().expect("a cap drop is reported");
    let first = sedsnet::packet::sender_address_u32("FORGED0");
    assert!(
        journal.contains("sender cap")
            && journal.contains(&format!("automatic ABORT from sender {first:#010x} x1")),
        "{journal}"
    );
    assert!(!journal.contains("dropped 0 queued"), "{journal}");
    let warning = warning.expect("the operator is warned");
    assert!(warning.contains("possible forged traffic"), "{warning}");
    assert!(warning.contains("the oldest 1 were dropped"), "{warning}");
    assert!(!warning.contains("operator ABORTs among them"), "{warning}");

    let mut away = Away::new();
    for n in 0..=(MAX_HELD_RELAYED_SENDERS as u64) {
        away.queue(0, frame("ABORT", &format!("FORGED{n}"), n + 1, b"forged"));
    }
    let (_, warning) = away.report().unwrap();
    assert!(
        warning.unwrap().contains("operator ABORTs among them"),
        "an operator-kind drop is named"
    );
}
