//! Commands queued while the umbilical peer is away are dropped, launch-class
//! and automatic overpressure commands included; heartbeats, time sync and
//! discovery announcements expire; ABORT, read-only queries and every other
//! frame keep their dev behaviour and priority order.
use super::away_drops::{AwayDrops, DROP_REPORTS, Dropped, Origin, classify};
use super::peer_link_tests::{Fixture, changes, frame};
use super::*;
use std::time::Instant;

/// A canonical station frame of `name`, as the router puts it on the side.
fn canonical(name: &str, stamp: u64, payload: &[u8]) -> Vec<u8> {
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            stamp,
            Arc::from(payload.to_vec()),
        )
        .unwrap(),
    )
    .to_vec()
}
fn valve(byte: u8, stamp: u64) -> Vec<u8> {
    canonical("VALVE_COMMAND", stamp, &[byte])
}
fn actuator(byte: u8, stamp: u64) -> Vec<u8> {
    canonical("ACTUATOR_COMMAND", stamp, &[byte])
}
/// A 32-byte request (BOARD_RECOVERY_REQUEST, AB_FILL_DRIVE_SETTINGS).
fn request(name: &str, version: u8, op: u8, stamp: u64) -> Vec<u8> {
    let mut wire = [0u8; 32];
    wire[0] = version;
    wire[1] = op;
    wire[4..12].copy_from_slice(&stamp.to_le_bytes());
    canonical(name, stamp, &wire)
}

fn enqueue_at(fx: &Fixture, priority: u8, bytes: Vec<u8>) {
    fx.activity
        .try_enqueue_owned(true, bytes, |owned| {
            fx.sender
                .send((priority, owned))
                .map_err(|_| sedsnet::TelemetryError::HandlerError("closed"))
        })
        .unwrap();
}

fn reports(worker: &str) -> Vec<(String, Option<String>)> {
    DROP_REPORTS
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _, _)| name == worker)
        .map(|(_, journal, notice)| (journal.clone(), notice.clone()))
        .collect()
}

fn wait_for(name: &str, connected: bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while changes(name).last() != Some(&connected) {
        assert!(Instant::now() < deadline, "{name}: {:?}", changes(name));
        thread::sleep(Duration::from_millis(1));
    }
}

const GUARANTEE: &str = "no copy queued while the umbilical was away is written; \
     the router may still retry a command within its retry span (about 5 s)";

/// Frames queued around an unplug, with their router priorities: the
/// commands that are dropped, and everything that is kept.
fn mixed_queue() -> (Vec<(u8, Vec<u8>)>, Vec<(u8, Vec<u8>)>) {
    let vent_open = valve(1, 1_000);
    let dropped = vec![
        (200, vent_open.clone()),
        (200, valve(4, 2_000)),
        // The end-to-end retry copy of the first press: same packet.
        (200, vent_open),
        // Automatic Nitrous open: automatic, but not toward the safe state.
        (200, actuator(10 | 0x80, 3_000)),
        (200, canonical("DAQ_DAC_COMMAND", 3_100, &[1; 48])),
        (200, request("BOARD_RECOVERY_REQUEST", 1, 1, 3_200)),
        // Launch class (Rylan, msg373): dropped like the others.
        (200, valve(6, 3_300)),
        (200, canonical("FLIGHT_COMMAND", 3_400, &[1])),
        (200, actuator(14, 3_500)),
        // Automatic overpressure copies: the VB handles overpressure onboard.
        (200, actuator(16 | 0x80, 3_600)),
        (200, valve(2 | 0x80, 3_700)),
    ];
    let kept = vec![
        (16, frame(1)),
        (255, canonical("HEARTBEAT", 1_100, &[])),
        (0, canonical("ABORT", 4_000, b"operator")),
        (16, canonical("FLIGHT_STATE", 4_001, &[15])),
        (200, request("BOARD_RECOVERY_REQUEST", 1, 0, 4_400)), // QUERY
        (200, request("AB_FILL_DRIVE_SETTINGS", 1, 0, 4_500)), // drive QUERY
        (200, request("AB_FILL_DRIVE_SETTINGS", 2, 0, 4_600)), // motion QUERY
        (16, frame(2)),
    ];
    (dropped, kept)
}

/// The order the worker writes `frames` in when nothing is dropped.
fn reference_order(frames: &[(u8, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut backlog = WireBacklog::new(true);
    for (priority, bytes) in frames {
        backlog.push(*priority, bytes.clone(), false);
    }
    std::iter::from_fn(|| backlog.pop().map(|(_, bytes)| bytes)).collect()
}

fn interleaved(dropped: &[(u8, Vec<u8>)], kept: &[(u8, Vec<u8>)]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut d = dropped.iter().cloned();
    for frame in kept.iter().cloned() {
        out.push(frame);
        out.extend(d.next());
    }
    out.extend(d);
    out
}

#[tokio::test]
async fn commands_queued_from_boot_while_away_are_dropped_and_the_rest_is_delivered_in_order() {
    let name = "away_drops_fixture_main";
    let fx = Fixture::start(name, false, false).await;
    // Before the first connection (station boot): queued at once.
    let (dropped, kept) = mixed_queue();
    for (priority, bytes) in interleaved(&dropped, &kept) {
        enqueue_at(&fx, priority, bytes);
    }
    // The queued HEARTBEAT expires while away (rows 391, 426).
    let kept: Vec<_> = kept
        .into_iter()
        .filter(|(_, bytes)| !super::away_drops::expires_while_away(bytes))
        .collect();
    assert_eq!(kept.len(), 7);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(changes(name), vec![false], "never connected yet");
    assert_eq!(fx.attempts.load(Ordering::Acquire), 0);
    assert!(
        reports(name).is_empty(),
        "reported while away, before the hold"
    );

    fx.ready.store(1, Ordering::Release);
    let sent = fx.collect(kept.len(), Duration::from_millis(500)).unwrap();
    assert_eq!(
        sent,
        reference_order(&kept),
        "priority order of what remains"
    );
    assert_eq!(
        sent.iter().filter(|b| is_abort_frame(b)).count(),
        1,
        "ABORT delivered"
    );
    assert!(
        fx.collect(1, Duration::from_millis(200)).is_err(),
        "a command followed"
    );
    assert_eq!(fx.attempts.load(Ordering::Acquire), kept.len());
    let deadline = Instant::now() + Duration::from_secs(2);
    while fx.activity.has_pending() {
        assert!(Instant::now() < deadline, "dropped owners not released");
        thread::sleep(Duration::from_millis(1));
    }
    // One report; queries are neither dropped nor counted; the operator sees
    // only the actuating commands, each as operator or automatic.
    let lines = reports(name);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let (journal, notice) = &lines[0];
    assert_eq!(
        journal,
        &format!(
            "{name} peer away: dropped 10 queued commands (ACTUATOR_COMMAND x1 operator, \
             FLIGHT_COMMAND x1 operator, VALVE_COMMAND x3 operator, ACTUATOR_COMMAND x2 \
             automatic, VALVE_COMMAND x1 automatic, BOARD_RECOVERY_REQUEST x1, \
             DAQ_DAC_COMMAND x1, 11 copies with retries); {GUARANTEE}"
        )
    );
    assert!(!journal.contains('\n'), "the report is a single line");
    let notice = notice.as_ref().expect("actuating commands notify");
    assert!(
        notice.starts_with(
            "Umbilical away: dropped 8 queued commands (ACTUATOR_COMMAND x1 operator, \
             FLIGHT_COMMAND x1 operator, VALVE_COMMAND x3 operator, ACTUATOR_COMMAND x2 \
             automatic, VALVE_COMMAND x1 automatic). No copy queued while the umbilical was away \
             is written; the router may still retry"
        ),
        "{notice}"
    );
    assert_eq!(
        fx.state
            .notifications_snapshot()
            .iter()
            .filter(|n| &n.message == notice)
            .count(),
        1
    );
    fx.stop();
}

#[tokio::test]
async fn a_fresh_command_on_the_first_pass_after_the_return_is_written() {
    let name = "away_drops_fixture_fresh";
    let fx = Fixture::start(name, false, false).await;
    enqueue_at(&fx, 200, valve(1, 10));
    thread::sleep(Duration::from_millis(50));
    let fresh = valve(4, 20);
    fx.ready.store(1, Ordering::Release);
    enqueue_at(&fx, 200, fresh.clone());
    assert_eq!(
        fx.collect(1, Duration::from_millis(500)).unwrap(),
        vec![fresh]
    );
    assert!(fx.collect(1, Duration::from_millis(200)).is_err());
    assert_eq!(reports(name).len(), 1);
    fx.stop();
}

#[tokio::test]
async fn nothing_is_dropped_while_the_peer_is_connected() {
    let name = "away_drops_fixture_connected";
    let fx = Fixture::start(name, false, false).await;
    fx.ready.store(1, Ordering::Release);
    wait_for(name, true);
    let (dropped, kept) = mixed_queue();
    let all: Vec<_> = dropped.into_iter().chain(kept).collect();
    for (priority, bytes) in all.iter().cloned() {
        enqueue_at(&fx, priority, bytes);
    }
    let mut sent = fx.collect(all.len(), Duration::from_millis(500)).unwrap();
    let mut expected: Vec<_> = all.into_iter().map(|(_, bytes)| bytes).collect();
    sent.sort();
    expected.sort();
    assert_eq!(sent, expected, "every frame written while connected");
    assert!(reports(name).is_empty());
    fx.stop();
}

#[tokio::test]
async fn a_flap_reports_each_absence_once_and_keeps_abort() {
    let name = "away_drops_fixture_flap";
    let fx = Fixture::start(name, false, false).await;
    enqueue_at(&fx, 200, valve(1, 100));
    thread::sleep(Duration::from_millis(50));
    fx.ready.store(1, Ordering::Release);
    wait_for(name, true);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(reports(name).len(), 1);

    fx.ready.store(0, Ordering::Release);
    wait_for(name, false);
    enqueue_at(&fx, 200, actuator(9, 200));
    enqueue_at(&fx, 0, canonical("ABORT", 300, b"operator"));
    thread::sleep(Duration::from_millis(50));
    fx.ready.store(2, Ordering::Release);
    let sent = fx.collect(1, Duration::from_millis(500)).unwrap();
    assert!(is_abort_frame(&sent[0]));
    assert!(fx.collect(1, Duration::from_millis(200)).is_err());
    assert_eq!(changes(name), vec![false, true, false, true]);
    let lines = reports(name);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].0.contains("(VALVE_COMMAND x1 operator)"),
        "{}",
        lines[0].0
    );
    assert!(
        lines[1].0.contains("(ACTUATOR_COMMAND x1 operator)"),
        "{}",
        lines[1].0
    );
    assert_eq!(fx.attempts.load(Ordering::Acquire), 1);
    fx.stop();
}

#[tokio::test]
async fn while_the_peer_stays_away_drops_are_reported_every_ten_seconds_at_most() {
    let name = "away_drops_report_timer";
    let state = crate::state::tests::test_app_state().await;
    let mut drops = AwayDrops::default();
    let t0 = get_current_timestamp_ms();
    drops.note(Dropped {
        kind: "VALVE_COMMAND",
        origin: Origin::Operator,
        packet_id: Some(7),
    });
    drops.report_at(name, &state, false, t0 + 9_000);
    assert!(reports(name).is_empty(), "reported before 10 s");
    drops.report_at(name, &state, false, t0 + 60_000);
    let lines = reports(name);
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0].0,
        format!(
            "{name} peer away (still away): dropped 1 queued command \
             (VALVE_COMMAND x1 operator); {GUARANTEE}"
        )
    );
    assert!(
        lines[0]
            .1
            .as_ref()
            .unwrap()
            .starts_with("Umbilical away (still away): dropped 1")
    );
    // Reported once: the return has nothing more to say.
    drops.report_at(name, &state, true, t0 + 61_000);
    assert_eq!(reports(name).len(), 1);
    // Log-only drops never reach the operator.
    drops.note(Dropped {
        kind: "DAQ_DAC_COMMAND",
        origin: Origin::LogOnly,
        packet_id: Some(8),
    });
    drops.report_at(name, &state, true, t0 + 62_000);
    let lines = reports(name);
    assert_eq!(lines.len(), 2);
    assert!(
        lines[1].0.contains("(DAQ_DAC_COMMAND x1)"),
        "{}",
        lines[1].0
    );
    assert_eq!(lines[1].1, None);
}

#[test]
fn classification_drops_launch_class_and_overpressure_and_keeps_abort_and_queries() {
    let dropped = |bytes: &[u8]| classify(bytes).map(|d| (d.kind, d.origin));
    // Launch class is dropped, operator or automatic (Rylan, msg373).
    for (kind, byte) in [
        ("FLIGHT_COMMAND", 1),
        ("VALVE_COMMAND", 6),
        ("ACTUATOR_COMMAND", 14),
    ] {
        assert_eq!(
            dropped(&canonical(kind, 1, &[byte])),
            Some((kind, Origin::Operator)),
            "{kind} {byte}"
        );
        assert_eq!(
            dropped(&canonical(kind, 1, &[byte | 0x80])),
            Some((kind, Origin::Automatic)),
            "{kind} {byte} automatic"
        );
    }
    // Overpressure commands (Pilot open/close, Vent and Dump open, Nitrogen
    // and Nitrous close, AB overpressure abort) are dropped, automatic or not:
    // the VB handles overpressure onboard (msg373).
    for (kind, byte) in [
        ("VALVE_COMMAND", 0),
        ("VALVE_COMMAND", 1),
        ("VALVE_COMMAND", 2),
        ("VALVE_COMMAND", 3),
        ("ACTUATOR_COMMAND", 12),
        ("ACTUATOR_COMMAND", 13),
        ("ACTUATOR_COMMAND", 16),
    ] {
        assert_eq!(
            dropped(&canonical(kind, 1, &[byte | 0x80])),
            Some((kind, Origin::Automatic)),
            "{kind} {byte} automatic"
        );
        assert_eq!(
            dropped(&canonical(kind, 1, &[byte])),
            Some((kind, Origin::Operator)),
            "{kind} {byte}"
        );
    }
    assert_eq!(
        dropped(&canonical("FLIGHT_COMMAND", 1, &[12])),
        Some(("FLIGHT_COMMAND", Origin::Operator))
    );
    // Read-only queries are kept; the actions behind them are dropped.
    for name in ["BOARD_RECOVERY_REQUEST", "AB_FILL_DRIVE_SETTINGS"] {
        assert_eq!(dropped(&request(name, 1, 0, 1)), None, "{name} query");
        assert_eq!(
            dropped(&request(name, 1, 1, 1)),
            Some((name, Origin::LogOnly))
        );
    }
    assert_eq!(dropped(&request("AB_FILL_DRIVE_SETTINGS", 2, 0, 1)), None);
    for (name, len) in [("DAQ_DAC_COMMAND", 48), ("DAQ_SD_RETRY", 4)] {
        assert_eq!(
            dropped(&canonical(name, 1, &vec![1; len])),
            Some((name, Origin::LogOnly))
        );
    }
    for (name, payload) in [
        ("ABORT", b"operator".to_vec()),
        ("FLIGHT_STATE", vec![15]),
        ("HEARTBEAT", vec![]),
        ("AV_BAY_UNDERGLOW", vec![1]),
        ("FLIGHT_BUZZER", vec![1]),
        ("DAQ_KG1000_INPUT", vec![1]),
        ("UMBILICAL_STATUS", vec![0; 2]),
    ] {
        assert_eq!(
            dropped(&canonical(name, 1, &payload)),
            None,
            "{name} is kept"
        );
    }
    // A command inside a side-transport frame is kept (template dictionary).
    let mut template = vec![9];
    template.extend(valve(4, 1));
    let full = crate::side_frame_test_support::side_frame(1, &template);
    assert!(sedsnet::side_peek::is_side_transport_frame(&full));
    assert_eq!(dropped(&full), None);
    let mut corrupt = valve(4, 1);
    *corrupt.last_mut().unwrap() ^= 0xff;
    assert_eq!(dropped(&corrupt), None, "a frame failing its CRC is kept");
    assert_eq!(dropped(&frame(7)), None);
}

#[test]
fn the_first_pass_of_an_absence_drops_commands_already_moved_and_keeps_the_order() {
    let mut backlog = WireBacklog::new(true);
    let activity = TransportTxActivity::default();
    let mut drops = AwayDrops::default();
    // An ABORT's packed bytes differ between packings: keep this copy.
    let abort = canonical("ABORT", 6, b"auto");
    let query = request("BOARD_RECOVERY_REQUEST", 1, 0, 6);
    for (priority, bytes) in [
        (200u8, valve(1, 5)),
        (255, abort.clone()),
        (200, query.clone()),
        (16, frame(3)),
    ] {
        activity
            .try_enqueue_owned(true, bytes, |owned| {
                backlog.push(priority, owned, false);
                Ok(())
            })
            .unwrap();
    }
    backlog.drop_queued_commands(None, Some(&activity), &mut drops);
    assert_eq!(
        activity.pending.load(Ordering::Acquire),
        3,
        "the dropped owner released"
    );
    let (journal, _) = drops.lines("umbilical_comms", true).unwrap();
    assert!(
        journal.contains("dropped 1 queued command (VALVE_COMMAND x1 operator)"),
        "{journal}"
    );
    let left: Vec<_> = std::iter::from_fn(|| backlog.pop().map(|(_, b)| b)).collect();
    assert_eq!(
        left,
        reference_order(&[(255, abort), (200, query), (16, frame(3)),])
    );
}

/// Review round 11: the operator ABORTs held for the return are listed (the
/// operator Abort re-send counts their write as those boards' copy); an
/// automatic ABORT and other frames are not.
#[test]
fn the_held_operator_aborts_are_listed_for_the_return() {
    crate::telemetry_schema::initialize().unwrap();
    let mut backlog = WireBacklog::new(true);
    let operator = canonical("ABORT", 7, b"operator");
    let automatic = canonical("ABORT", 8, b"SEDS_AUTO_ABORT_V1:x");
    let id = |bytes: &[u8]| serialize::unpack_packet(bytes).unwrap().packet_id();
    for (priority, bytes) in [
        (255u8, operator.clone()),
        (255, automatic),
        (200, valve(1, 5)),
        (16, frame(3)),
    ] {
        backlog.push(priority, bytes, false);
    }
    assert_eq!(backlog.held_operator_aborts(), vec![id(&operator)]);
}
