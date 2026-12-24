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
        ("Vent open", valve(1)),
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

/// Corrupt the trailing CRC of a canonical frame.
fn bad_crc(mut bytes: Vec<u8>) -> Vec<u8> {
    *bytes.last_mut().unwrap() ^= 0xff;
    bytes
}

#[test]
fn abort_is_known_by_its_header_and_sdt_compact_or_chunked_frames_are_limited() {
    let (activity, classifier, mut held) = full();
    // An ABORT whose payload does not decode still passes the limit.
    let abort = bad_crc(canonical("ABORT", 7, b"operator"));
    assert!(serialize::unpack_packet(&abort).is_err());
    assert!(enqueue(&activity, &classifier, &mut held, abort).is_ok());
    // FLIGHT_STATE and the commands need their payload: refused undecoded.
    for (name, bytes) in [
        ("undecodable Pilot close", bad_crc(valve(3))),
        (
            "undecodable FLIGHT_STATE=15",
            bad_crc(canonical("FLIGHT_STATE", 8, &[15])),
        ),
        // The side's classifier calls both of these control (unknown
        // template, orphan chunk); neither is ever a safing frame.
        (
            "compact SDT, unknown template",
            crate::side_frame_test_support::side_frame(2, &[0, 77, 1, 2, 3]),
        ),
        (
            "orphan SDT chunk",
            crate::side_frame_test_support::chunk_of_len(5, 1, 3, 32),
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
    assert_eq!(held.len(), LIMIT + 1);
}

/// Why compact and chunked SDT frames are never safing: every safing type is
/// a reliable SDK type (FLIGHT_STATE, a managed variable, is sent by the
/// router's managed delivery), and the SDK encodes reliable frames canonical.
#[test]
fn safing_types_are_reliable_so_never_templated() {
    crate::telemetry_schema::initialize().unwrap();
    for name in ["ABORT", "VALVE_COMMAND", "ACTUATOR_COMMAND"] {
        assert!(
            sedsnet::is_reliable_type(crate::telemetry_schema::data_type(name)),
            "{name}"
        );
    }
}

/// Ten minutes of umbilical absence with an ABORT and a FLIGHT_STATE=15
/// queued every `abort_every` / `state_every` 50 ms steps through the station
/// router: the owners per minute, and the kinds of the frames held (owned)
/// for the absent side.
fn absence(abort_every: u32, state_every: u32) -> (Vec<usize>, Vec<(String, usize)>) {
    use sedsnet::router::{EndpointHandler, RouterConfig, RouterSideOptions};
    use std::sync::atomic::AtomicU64;
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            |_| Ok(()),
        )])
        .with_sender("GS"),
        clock(&now),
    ));
    let vb = Arc::new(Router::new_with_clock(
        RouterConfig::new(["VALVE_BOARD", "ABORT", "FLIGHT_STATE"].map(|name| {
            EndpointHandler::new_packet_handler(crate::telemetry_schema::endpoint(name), |_| Ok(()))
        }))
        .with_sender("VB"),
        clock(&now),
    ));
    // The umbilical side as main.rs adds it, with its owner bookkeeping.
    let activity = Arc::new(TransportTxActivity::default());
    let up: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let opts = RouterSideOptions {
        reliable_enabled: false,
        ..Default::default()
    }
    .with_small_packet_transport(1024);
    let gs_side = {
        let (activity, up) = (activity.clone(), up.clone());
        let classifier = RecoveryFrameClassifier::default();
        gs.add_side_packed_with_priority_and_options(
            "umbilical_comms",
            move |pkt, _| {
                activity.try_enqueue_owned(classifier.classify(pkt), pkt.to_vec(), |owned| {
                    up.lock().unwrap().push(owned);
                    Ok(())
                })
            },
            opts.clone(),
        )
    };
    let back: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let vb_side = {
        let back = back.clone();
        vb.add_side_packed_with_options(
            "umbilical",
            move |x| {
                back.lock().unwrap().push(x.to_vec());
                Ok(())
            },
            opts,
        )
    };
    // The worker: written while present; while away, frames are held with
    // their owners, housekeeping expires and commands are dropped
    // (away_drops), as in move_queue_while_away.
    let mut retained: Vec<Vec<u8>> = Vec::new();
    let mut step = |away: bool| {
        now.fetch_add(50, Ordering::Relaxed);
        for r in [&gs, &vb] {
            let _ = r.poll_discovery();
            let _ = r.process_all_queues();
        }
        let back_frames = std::mem::take(&mut *back.lock().unwrap());
        for frame in std::mem::take(&mut *up.lock().unwrap()) {
            if !away {
                let _ = vb.rx_packed_from_side(&frame, vb_side);
                activity.complete_frame(&frame);
            } else if super::away_drops::expires_while_away(&frame)
                || super::away_drops::classify(&frame).is_some()
            {
                activity.complete_frame(&frame);
            } else {
                retained.push(frame);
            }
        }
        if !away {
            for frame in back_frames {
                let _ = gs.rx_packed_from_side(&frame, gs_side);
            }
        }
    };
    gs.announce_discovery().unwrap();
    vb.announce_discovery().unwrap();
    for _ in 0..100 {
        step(false);
    }
    assert_eq!(
        activity.owners.lock().unwrap().len(),
        0,
        "present: all written"
    );
    let mut owners_at = Vec::new();
    // Ten minutes away, 50 ms steps.
    for n in 0..12_000u32 {
        if abort_every > 0 && n % abort_every == 0 {
            crate::telemetry_task::queue_manual_abort_wire_receipted(
                &gs,
                crate::manual_abort_intent::WirePolicy::Untimed,
            )
            .unwrap();
        }
        if state_every > 0 && n % state_every == 0 {
            gs.tx_queue(
                Packet::new(
                    crate::telemetry_schema::data_type("FLIGHT_STATE"),
                    &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                    "GS",
                    now.load(Ordering::Relaxed),
                    Arc::from([15u8]),
                )
                .unwrap(),
            )
            .unwrap();
        }
        step(true);
        if n % 1_200 == 1_199 {
            owners_at.push(activity.owners.lock().unwrap().len());
        }
    }
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for f in &retained {
        let k = serialize::peek_frame_info_unchecked(f)
            .map(|i| format!("{:?}", i.envelope.ty))
            .unwrap_or_else(|_| format!("opaque {:02x}", f[0]));
        *kinds.entry(k).or_default() += 1;
    }
    (owners_at, kinds.into_iter().collect())
}

#[test]
fn a_long_absence_with_abort_resends_keeps_the_owner_count_bounded() {
    // One ABORT and one FLIGHT_STATE=15: their retries stop once the side's
    // route lapses, and the count stops growing.
    let (owners, kinds) = absence(12_001, 12_001);
    eprintln!("single: owners per minute away {owners:?}, held {kinds:?}");
    assert!(owners[0] <= 32, "{owners:?}");
    assert!(owners.iter().all(|n| *n == owners[0]), "{owners:?}");
    // Re-sent every 5 s, the fastest steady cadence of manual_abort_resend
    // (one copy at a time, after the last ran out of retries, 4.8 s): each
    // send adds at most two owners, and nothing else grows.
    let (owners, kinds) = absence(100, 100);
    eprintln!("every 5 s: owners per minute away {owners:?}, held {kinds:?}");
    let sends_per_minute = 2 * 12;
    for pair in owners.windows(2) {
        let growth = pair[1] - pair[0];
        assert!(growth <= 2 * sends_per_minute, "{owners:?}");
    }
    // At that rate the limit is hours away: more than 2.5 h of continuous
    // re-sending with the umbilical out.
    let per_minute = (owners[9] - owners[1]) / 8;
    assert!((LIMIT - owners[9]) / per_minute.max(1) > 150, "{owners:?}");
    let other: usize = kinds
        .iter()
        .filter(|(k, _)| k != "ABORT" && k != "FLIGHT_STATE")
        .map(|(_, n)| n)
        .sum();
    assert!(
        other <= 16,
        "only ABORT and FLIGHT_STATE accumulate: {kinds:?}"
    );
}
