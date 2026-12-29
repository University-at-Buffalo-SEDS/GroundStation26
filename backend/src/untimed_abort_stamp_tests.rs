// A20: an untimed operator ABORT carries a real header stamp, taken at the
// press's first freeze and kept by every copy; a new press gets a newer one.
// The boards key an untimed ABORT on that stamp: a copy of the latching press
// only re-asserts the stop, and one stamped before a completed Reset is
// retired. A stamp that cannot be proven newer than every Reset stays 0,
// which every board acts on in full, as before.
use super::*;
use crate::network_stamp::Stamp;
use sedsnet::router::RouterConfig;
use std::sync::atomic::AtomicU64;

const T0: u64 = 1_800_000_000_000;

fn timesync_router(sender: &str, priority: u64, clock: &Arc<AtomicU64>) -> Arc<Router> {
    let input = clock.clone();
    Arc::new(Router::new_with_clock(
        RouterConfig::new([])
            .with_sender(sender)
            .with_timesync(sedsnet::timesync::TimeSyncConfig {
                role: sedsnet::timesync::TimeSyncRole::Source,
                priority,
                ..Default::default()
            }),
        Box::new(move || input.load(Ordering::SeqCst)),
    ))
}

fn set_network_time(router: &Router, ms: u64) {
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(ms))
        .unwrap();
}

fn network_stamp(router: &Router) -> Stamp {
    crate::system_clock::required_control_network_stamp(router).unwrap()
}

/// A primary station on network UTC `T0` with a healthy journal that has no
/// Reset yet.
async fn primary(clock: &Arc<AtomicU64>) -> (Arc<AppState>, Arc<Router>) {
    crate::telemetry_schema::initialize().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let journal = crate::test_tmp::file("gs-untimed-abort-stamp", "launch_history.json");
    *state.launch_history.lock().unwrap() =
        crate::launch_history::Store::open(journal, false, None, 10000, 0).unwrap();
    let router = timesync_router("GS", 50, clock);
    set_network_time(&router, T0);
    state.topology_router.set(router.clone()).unwrap();
    (state, router)
}

/// The ABORT `wire` goes out as, packed and decoded as a board reads it.
fn on_the_wire(router: &Router, wire: WirePolicy) -> sedsnet::packet::Packet {
    let packet = crate::telemetry_task::manual_abort_packet(router, wire).unwrap();
    let bytes = sedsnet::wire_format::pack_packet(&packet);
    sedsnet::wire_format::unpack_packet(&bytes).unwrap()
}

fn header_of(wire: Option<WirePolicy>) -> Stamp {
    match wire {
        Some(WirePolicy::Untimed(header)) => header,
        other => panic!("not untimed: {other:?}"),
    }
}

#[tokio::test]
async fn untimed_press_is_stamped_once_and_every_copy_carries_that_stamp() {
    let clock = Arc::new(AtomicU64::new(10_000));
    let (state, router) = primary(&clock).await;
    let pressed_at = network_stamp(&router);
    state.manual_abort_intent.request();
    let mut first = state.manual_abort_intent.try_claim().unwrap();
    // No completed recovery cohort: no known original, so untimed.
    let receipt = publish_claim_receipt(&state, &router, &mut first)
        .unwrap()
        .unwrap();
    let header = header_of(first.wire());
    assert_eq!(header, pressed_at, "the network stamp at its first freeze");
    assert_eq!(receipt.timestamp, header.ms as u64);
    assert!(receipt.is_primary_original(&state, &router));
    let packet = on_the_wire(&router, receipt.wire());
    assert_eq!(packet.payload(), MANUAL_ABORT_PREFIX_BYTES);
    assert_eq!(Stamp::of(&packet), header);
    // Refused by the SDK: the retry, 700 ms later and after a network clock
    // step back (a newer epoch), is a copy of the same press.
    drop(first);
    clock.fetch_add(700, Ordering::SeqCst);
    router.set_timesync_steps_allowed(true);
    set_network_time(&router, T0 - 3_600_000);
    assert!(router.network_time_epoch() > header.epoch, "stepped");
    let mut retry = state.manual_abort_intent.try_claim().unwrap();
    let copy = publish_claim_receipt(&state, &router, &mut retry)
        .unwrap()
        .unwrap();
    assert_eq!(copy.wire(), WirePolicy::Untimed(header));
    assert_eq!(copy.timestamp, header.ms as u64);
    retry.accepted();
    // The station's later copies (row 1 / 23 re-sends, the unrouted radio
    // injection) build from the same retained wire: same stamp and epoch.
    let resent = on_the_wire(&router, copy.wire());
    assert_eq!(Stamp::of(&resent), header);
    assert_ne!(
        resent.packet_id(),
        packet.packet_id(),
        "a copy is a new SEDSnet packet; the boards key the stamp"
    );
    // A new press, with the clock not advanced at all: a newer stamp.
    state.manual_abort_intent.request();
    let mut next = state.manual_abort_intent.try_claim().unwrap();
    publish_claim_receipt(&state, &router, &mut next)
        .unwrap()
        .unwrap();
    let newer = header_of(next.wire());
    assert!(newer > header, "{newer:?} after {header:?}");
    assert_eq!(newer, network_stamp(&router));
    next.accepted();
    state.manual_abort_intent.request();
    let mut same_tick = state.manual_abort_intent.try_claim().unwrap();
    publish_claim_receipt(&state, &router, &mut same_tick)
        .unwrap()
        .unwrap();
    assert_eq!(header_of(same_tick.wire()), newer + 1, "same tick: 1 ms on");
    same_tick.accepted();
}

const MANUAL_ABORT_PREFIX_BYTES: &[u8] = b"SEDS_MANUAL_ABORT_V1:";

#[tokio::test]
async fn secondary_origin_stop_is_stamped_at_its_first_publication() {
    let clock = Arc::new(AtomicU64::new(10_000));
    let (state, router) = primary(&clock).await;
    state.manual_abort_intent.request_untimed();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    assert_eq!(claim.wire(), Some(WirePolicy::UNTIMED));
    let receipt = publish_claim_receipt(&state, &router, &mut claim)
        .unwrap()
        .unwrap();
    let header = header_of(claim.wire());
    assert_eq!(header, network_stamp(&router));
    assert_eq!(receipt.timestamp, header.ms as u64);
    assert!(
        receipt.is_primary_original(&state, &router),
        "still this station's own Stop"
    );
    drop(claim);
    // Retried: the same stamp, not a new one.
    clock.fetch_add(250, Ordering::SeqCst);
    let mut retry = state.manual_abort_intent.try_claim().unwrap();
    publish_claim_receipt(&state, &router, &mut retry)
        .unwrap()
        .unwrap();
    assert_eq!(retry.wire(), Some(WirePolicy::Untimed(header)));
    retry.accepted();
}

#[tokio::test]
async fn without_a_provable_stamp_the_header_stays_zero() {
    // No network UTC: the Stop still goes out at once, header 0, the
    // router's own epoch, exactly as before.
    let clock = Arc::new(AtomicU64::new(10_000));
    let (state, _) = primary(&clock).await;
    let unsynced = timesync_router("GS", 50, &clock);
    assert!(untimed_header_sample(&state, &unsynced).is_none());
    state.manual_abort_intent.request();
    let mut claim = state.manual_abort_intent.try_claim().unwrap();
    let receipt = publish_claim_receipt(&state, &unsynced, &mut claim)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.wire(), WirePolicy::UNTIMED);
    assert_eq!(receipt.timestamp, 0);
    let packet = on_the_wire(&unsynced, WirePolicy::UNTIMED);
    assert_eq!(packet.timestamp(), 0);
    claim.accepted();

    // An uptime, not UTC.
    let uptime = timesync_router("GS", 50, &clock);
    set_network_time(&uptime, 86_400_000);
    assert!(untimed_header_sample(&state, &uptime).is_none());

    // No time sync on the router (no epoch to judge the stamp by).
    let plain = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        Box::new(|| 10_000),
    ));
    set_network_time(&plain, T0);
    assert!(plain.network_time_ms().is_some());
    assert!(untimed_header_sample(&state, &plain).is_none());

    // A journal that cannot be read proves nothing about the last Reset.
    let synced = timesync_router("GS", 50, &clock);
    set_network_time(&synced, T0);
    assert!(untimed_header_sample(&state, &synced).is_some());
    let held = state.launch_history.lock().unwrap();
    assert!(
        untimed_header_sample(&state, &synced).is_none(),
        "busy journal: never waits, header 0"
    );
    drop(held);
    let unhealthy = crate::state::tests::test_app_state().await;
    assert!(
        unhealthy
            .launch_history
            .lock()
            .unwrap()
            .retained_manual_utc_ceiling()
            .is_err()
    );
    assert!(untimed_header_sample(&unhealthy, &synced).is_none());
}

/// The time base judgement. An RRLS issues no Reset and is judged against
/// the station's: its stamp is used only while it follows the network's time
/// (synced, not leading, not holding). A primary may lead. Every node: UTC,
/// read in its current epoch, not behind an epoch it heard.
#[tokio::test]
async fn the_time_base_must_be_the_networks() {
    let clock = Arc::new(AtomicU64::new(10_000));
    let router = timesync_router("RRLS", 60, &clock);
    set_network_time(&router, T0);
    let stamp = network_stamp(&router);
    let leading = router.timesync_status().unwrap();
    assert!(leading.is_reference, "{leading:?}");
    // Leading on its own clock: a primary may, an RRLS may not.
    assert!(time_base_keys(&leading, stamp, false));
    assert!(!time_base_keys(&leading, stamp, true));
    let mut following = leading.clone();
    following.is_reference = false;
    following.state = sedsnet::timesync_discipline::SyncState::Locked;
    assert!(time_base_keys(&following, stamp, true));
    for state in [
        sedsnet::timesync_discipline::SyncState::Unsynced,
        sedsnet::timesync_discipline::SyncState::Acquiring,
    ] {
        let mut s = following.clone();
        s.state = state;
        assert!(!time_base_keys(&s, stamp, true), "{state:?}");
        assert!(time_base_keys(&s, stamp, false), "a primary: {state:?}");
    }
    let mut holding = following.clone();
    holding.holding = true;
    assert!(!time_base_keys(&holding, stamp, true));
    // Behind a heard epoch, or a stamp from another epoch: never.
    for rrls in [false, true] {
        let mut behind = following.clone();
        behind.newest_seen_epoch = behind.epoch + 1;
        assert!(!time_base_keys(&behind, stamp, rrls));
        assert!(!time_base_keys(&following, Stamp::new(stamp.epoch + 1, stamp.ms), rrls));
        assert!(!time_base_keys(&following, Stamp::new(stamp.epoch, 86_400_000), rrls));
    }
}
