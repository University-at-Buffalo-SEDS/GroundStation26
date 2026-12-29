// A20: an untimed operator ABORT's header stamp, without a completed
// recovery cohort. The boards key an untimed ABORT on its header stamp and
// retire one stamped below the floor of the Reset they completed; only this
// station's own cohort and its live proof show that floor
// (`board_recovery::coordinator` tests cover the stamped cases). Without
// them the header stays 0, which every board acts on in full, as before.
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

/// A primary station on network UTC `T0` with a fresh, healthy journal
/// that holds no Reset: a first start, or a journal lost or replaced.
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

/// The boards may hold a floor from a Reset this journal does not know
/// (it was lost, or another station issued it) and the clock may be behind
/// it: no stamp is provable, so every press goes out at once with header 0
/// and the router's own epoch, exactly as before A20.
#[tokio::test]
async fn a_fresh_journal_proves_no_stamp_and_the_header_stays_zero() {
    let clock = Arc::new(AtomicU64::new(10_000));
    let (state, router) = primary(&clock).await;
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .retained_manual_utc_ceiling()
            .is_ok(),
        "a healthy journal"
    );
    assert!(untimed_header_sample(&state, &router).is_none());
    for secondary_origin in [false, true] {
        if secondary_origin {
            state.manual_abort_intent.request_untimed();
        } else {
            state.manual_abort_intent.request();
        }
        let mut claim = state.manual_abort_intent.try_claim().unwrap();
        let receipt = publish_claim_receipt(&state, &router, &mut claim)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.wire(), WirePolicy::UNTIMED);
        assert_eq!(receipt.timestamp, 0);
        assert!(receipt.is_primary_original(&state, &router));
        let packet = on_the_wire(&router, receipt.wire());
        assert_eq!(packet.payload(), MANUAL_ABORT_PREFIX_BYTES);
        assert_eq!(packet.timestamp(), 0);
        assert_eq!(packet.time_epoch(), router.network_time_epoch());
        claim.accepted();
    }
}

const MANUAL_ABORT_PREFIX_BYTES: &[u8] = b"SEDS_MANUAL_ABORT_V1:";

/// The time base judgement: UTC, read in the router's current epoch, which
/// is not behind an epoch it heard. A primary may lead the network's time.
#[tokio::test]
async fn the_time_base_must_be_the_networks() {
    let clock = Arc::new(AtomicU64::new(10_000));
    let router = timesync_router("GS", 50, &clock);
    set_network_time(&router, T0);
    let stamp = network_stamp(&router);
    let status = router.timesync_status().unwrap();
    assert!(status.is_reference, "{status:?}");
    assert!(time_base_keys(&status, stamp));
    let mut behind = status.clone();
    behind.newest_seen_epoch = behind.epoch + 1;
    assert!(!time_base_keys(&behind, stamp));
    assert!(!time_base_keys(&status, Stamp::new(stamp.epoch + 1, stamp.ms)));
    assert!(!time_base_keys(&status, Stamp::new(stamp.epoch, 86_400_000)));
}
