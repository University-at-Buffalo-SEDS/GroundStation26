//! The 4096-owner limit (rows 391, 426): a full owner list never refuses
//! ABORT, the Abort's FLIGHT_STATE=15 or a safing command (the
//! `gse::abort_safe_control` directions); every other frame, ordinary
//! commands and the launch class included, is limited as before. While the
//! umbilical peer is away, queued heartbeats, time sync and discovery
//! announcements expire, so their owners cannot fill the list.
use super::peer_link_tests::{Fixture, changes};
use super::*;
use std::time::Instant;

const LIMIT: usize = 4096;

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
fn valve(byte: u8) -> Vec<u8> {
    canonical("VALVE_COMMAND", 9_000 + u64::from(byte), &[byte])
}
fn actuator(byte: u8) -> Vec<u8> {
    canonical("ACTUATOR_COMMAND", 9_000 + u64::from(byte), &[byte])
}
fn heartbeat(stamp: u64) -> Vec<u8> {
    canonical("HEARTBEAT", stamp, &[])
}
/// The router's own periodic traffic for the side (docs/picofi-ethernet.md):
/// time-sync announcements and discovery announcements.
fn time_sync(stamp: u64) -> Vec<u8> {
    sdk_frame(
        sedsnet::config::DataType::TimeSyncAnnounce,
        sedsnet::config::DataEndpoint::TimeSync,
        stamp,
        &[0; 16],
    )
}
fn discovery(stamp: u64) -> Vec<u8> {
    sdk_frame(
        sedsnet::config::DataType::DiscoveryAnnounce,
        sedsnet::config::DataEndpoint::TelemetryError,
        stamp,
        &[],
    )
}
fn sdk_frame(
    ty: sedsnet::config::DataType,
    to: sedsnet::config::DataEndpoint,
    stamp: u64,
    payload: &[u8],
) -> Vec<u8> {
    serialize::pack_packet(
        &Packet::new(ty, &[to], "GS", stamp, Arc::from(payload.to_vec())).unwrap(),
    )
    .to_vec()
}

/// The umbilical handler's enqueue (main.rs): the side's own classifier.
fn enqueue(
    activity: &TransportTxActivity,
    classifier: &RecoveryFrameClassifier,
    held: &mut Vec<Vec<u8>>,
    bytes: Vec<u8>,
) -> sedsnet::TelemetryResult<()> {
    activity.try_enqueue_owned(classifier.classify(&bytes), bytes, |owned| {
        held.push(owned);
        Ok(())
    })
}

/// An owner list at its limit, every owner a queued heartbeat.
fn full() -> (TransportTxActivity, RecoveryFrameClassifier, Vec<Vec<u8>>) {
    let activity = TransportTxActivity::default();
    let classifier = RecoveryFrameClassifier::default();
    let mut held = Vec::new();
    for n in 0..LIMIT as u64 {
        enqueue(&activity, &classifier, &mut held, heartbeat(n)).unwrap();
    }
    assert!(
        matches!(
            enqueue(&activity, &classifier, &mut held, heartbeat(LIMIT as u64)),
            Err(sedsnet::TelemetryError::Io("side owner tracking busy"))
        ),
        "the list is full"
    );
    (activity, classifier, held)
}

fn safing() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("operator ABORT", canonical("ABORT", 1, b"operator")),
        ("Abort FLIGHT_STATE=15", canonical("FLIGHT_STATE", 2, &[15])),
        ("Pilot close", valve(3)),
        ("Vent open (normally open)", valve(1)),
        ("Dump open", valve(2)),
        ("automatic Pilot close", valve(3 | 0x80)),
        ("Igniter off", actuator(11)),
        ("Nitrogen close", actuator(12)),
        ("Nitrous close", actuator(13)),
        ("automatic Nitrous close", actuator(13 | 0x80)),
        ("AB overpressure Abort", actuator(16 | 0x80)),
        ("ABORT in an SDT full frame", {
            let mut template = vec![9];
            template.extend(canonical("ABORT", 5, b"operator"));
            crate::side_frame_test_support::side_frame(1, &template)
        }),
    ]
}

#[test]
fn a_full_owner_list_still_accepts_abort_and_closes() {
    let (activity, classifier, mut held) = full();
    for (name, bytes) in safing() {
        let before = held.len();
        assert!(
            enqueue(&activity, &classifier, &mut held, bytes).is_ok(),
            "{name} refused by the owner limit"
        );
        assert_eq!(held.len(), before + 1, "{name} queued");
        assert!(activity.has_pending_control(), "{name} owned as control");
    }
    // Their owners complete like any other: the control count drains.
    for bytes in held.split_off(LIMIT) {
        activity.complete_frame(&bytes);
    }
    assert!(!activity.has_pending_control());
}

#[test]
fn an_ordinary_command_is_still_limited() {
    let (activity, classifier, mut held) = full();
    for (name, bytes) in [
        ("heartbeat", heartbeat(LIMIT as u64 + 1)),
        ("Pilot open", valve(0)),
        ("Vent close", valve(4)),
        ("Dump close", valve(5)),
        ("Nitrogen open", actuator(9)),
        ("Nitrous open", actuator(10)),
        ("Igniter on", actuator(7)),
        // Launch class: limited exactly as before (Launch is not changed).
        ("VALVE_COMMAND Sequence", valve(6)),
        ("ACTUATOR_COMMAND IgniterSequence", actuator(14)),
        ("FLIGHT_COMMAND", canonical("FLIGHT_COMMAND", 3, &[1])),
        (
            "FLIGHT_STATE other than Abort",
            canonical("FLIGHT_STATE", 4, &[3]),
        ),
    ] {
        assert!(
            matches!(
                enqueue(&activity, &classifier, &mut held, bytes),
                Err(sedsnet::TelemetryError::Io("side owner tracking busy"))
            ),
            "{name} passed the owner limit"
        );
    }
    assert_eq!(held.len(), LIMIT, "nothing refused was queued");
    assert!(!activity.has_pending_control());
}

#[tokio::test]
async fn expiry_frees_the_list_while_the_umbilical_is_away() {
    let name = "owner_limit_fixture_expiry";
    let fx = Fixture::start(name, false, false).await;
    let classifier = RecoveryFrameClassifier::default();
    let push = |bytes: Vec<u8>| {
        fx.activity
            .try_enqueue_owned(classifier.classify(&bytes), bytes, |owned| {
                fx.sender
                    .send((255, owned))
                    .map_err(|_| sedsnet::TelemetryError::HandlerError("closed"))
            })
    };
    // More than an hour of the side's periodic traffic queued while away.
    for n in 0..LIMIT as u64 + 64 {
        push(match n % 16 {
            0 => discovery(n),
            1 => heartbeat(n),
            _ => time_sync(n),
        })
        .unwrap();
        if n % 512 == 0 {
            thread::sleep(Duration::from_millis(2));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fx.activity.owners.lock().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "{} owners retained while away",
            fx.activity.owners.lock().unwrap().len()
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(!fx.activity.has_pending(), "expired owners released");
    assert_eq!(
        fx.attempts.load(Ordering::Acquire),
        0,
        "no write while away"
    );
    // ABORT is still queued while away, and the first thing written back.
    let abort = canonical("ABORT", 50_000, b"operator");
    push(abort.clone()).unwrap();
    push(heartbeat(60_000)).unwrap();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        fx.activity.owners.lock().unwrap().len(),
        1,
        "only ABORT kept"
    );
    fx.ready.store(1, Ordering::Release);
    assert_eq!(
        fx.collect(1, Duration::from_millis(500)).unwrap(),
        vec![abort]
    );
    assert!(
        fx.collect(1, Duration::from_millis(200)).is_err(),
        "an expired heartbeat was written late"
    );
    assert_eq!(changes(name), vec![false, true]);
    fx.stop();
}

#[test]
fn only_housekeeping_expires_while_away() {
    use super::away_drops::expires_while_away;
    assert!(expires_while_away(&heartbeat(1)));
    assert!(expires_while_away(&time_sync(1)));
    assert!(expires_while_away(&discovery(1)));
    for (name, bytes) in safing() {
        assert!(!expires_while_away(&bytes), "{name} expired");
    }
    for bytes in [
        canonical("FLIGHT_STATE", 5, &[3]),
        canonical("FLIGHT_COMMAND", 6, &[1]),
        valve(6),
        actuator(14),
        valve(0),
        vec![0xA5, 1, 0],
    ] {
        assert!(!expires_while_away(&bytes));
    }
}
