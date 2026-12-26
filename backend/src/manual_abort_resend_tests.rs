use super::*;
use sedsnet::router::{EndpointHandler, RouterConfig};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// GS and RF on one radio side, on a shared stepped clock and the station's
/// delivery tuning. RF's radio is deaf (modem in command mode) from the
/// Abort until `deaf_ms`. Returns the ms after the Abort at which RF first
/// received an ABORT (None: never within `run_ms`), and the ABORT packets the
/// station re-sent.
fn abort_across_a_deaf_rf(resend: bool, deaf_ms: u64, run_ms: u64) -> (Option<u64>, u64) {
    abort_across_rf(resend, deaf_ms, run_ms, false)
}

fn abort_across_rf(
    resend: bool,
    deaf_ms: u64,
    run_ms: u64,
    readback_never: bool,
) -> (Option<u64>, u64) {
    abort_across_rf_until_pilot(resend, deaf_ms, run_ms, readback_never, None)
}

/// `readback_never`: the AV bay never reads back Aborted (its readback is
/// stuck elsewhere) even though RF acknowledged the ABORT. `pilot_due_ms`:
/// PILOT is open from this long after the Abort (abort_after_pilot).
fn abort_across_rf_until_pilot(
    resend: bool,
    deaf_ms: u64,
    run_ms: u64,
    readback_never: bool,
    pilot_due_ms: Option<u64>,
) -> (Option<u64>, u64) {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    let got = Arc::new(Mutex::new(None::<u64>));
    let (seen, at) = (got.clone(), now.clone());
    let rf = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            move |p| {
                if p.data_type() == crate::telemetry_schema::data_type("ABORT") {
                    seen.lock()
                        .unwrap()
                        .get_or_insert(at.load(Ordering::Relaxed));
                }
                Ok(())
            },
        )])
        .with_sender("RF"),
        clock(&now),
    ));
    let (to_rf, to_gs): (Arc<Mutex<Vec<Vec<u8>>>>, Arc<Mutex<Vec<Vec<u8>>>>) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let w = to_rf.clone();
    let gs_side = gs.add_side_packed_with_options(
        "rocket_comms",
        move |b| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    let w = to_gs.clone();
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        move |b| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    let deaf_until = Arc::new(AtomicU64::new(0));
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let _ = gs.process_all_queues();
            let _ = rf.process_all_queues();
            let deaf = now.load(Ordering::Relaxed) < deaf_until.load(Ordering::Relaxed);
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if !deaf {
                    let _ = rf.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *to_gs.lock().unwrap()) {
                if !deaf {
                    let _ = gs.rx_packed_from_side(&b, gs_side);
                }
            }
        }
    };
    gs.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    pump(100);
    let abort_at = now.load(Ordering::Relaxed);
    deaf_until.store(abort_at + deaf_ms, Ordering::Relaxed);
    let resender = AbortResend::default();
    crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    resender.arm(
        1,
        WirePolicy::Untimed,
        None,
        SendMark {
            av_bay_routed: av_bay_abort_route(&gs),
            routed_boards: routed_av_bay_boards(&gs),
            ..SendMark::default()
        },
    );
    let mut sent = 0u64;
    while now.load(Ordering::Relaxed) < abort_at + run_ms {
        pump(5);
        let owed = if got.lock().unwrap().is_some() && !readback_never {
            0
        } else {
            0b111
        };
        if resend
            && resender
                .step(
                    &gs,
                    Observation {
                        now_ms: now.load(Ordering::Relaxed),
                        epoch: 1,
                        station_aborted: true,
                        recovery: None,
                        owed,
                        unheard: 0,
                        pilot_due: pilot_due_ms
                            .is_some_and(|due| now.load(Ordering::Relaxed) >= abort_at + due),
                    },
                )
                .is_some()
        {
            sent += 1;
        }
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let latched = got.lock().unwrap().map(|t| t - abort_at);
    (latched, sent)
}

/// RF's modem check holds the radio for 10 s across an operator Abort. The
/// ABORT's 4.8 s delivery window runs out while RF is deaf. FC and PB (behind
/// RF) must still get the Abort within the hold plus about one retry
/// interval, not only when a later recovery query reaches them.
#[test]
fn operator_abort_reaches_the_av_bay_after_a_ten_second_rf_hold() {
    let retry = u64::from(crate::network_delivery_tuning().reliable_retransmit_ms);
    let (latched, sent) = abort_across_a_deaf_rf(true, 10_000, 20_000);
    eprintln!("ABORT_ACROSS_RF_HOLD latched_ms={latched:?} resends={sent}");
    let ms = latched.unwrap_or_else(|| panic!("the Abort never reached RF ({sent} sent)"));
    assert!(
        ms <= 10_000 + 2 * retry,
        "Abort reached RF {ms} ms after it was sent"
    );
    // One in flight at a time: a re-send only when the previous one's 4.8 s
    // window has run out (at about 4.8 s and 9.6 s here).
    assert!(
        (1..=2).contains(&sent),
        "no stacking: {sent} re-sends in 20 s"
    );
}

/// Without the re-send the same Abort is lost for good.
#[test]
fn without_a_resend_the_abort_is_lost_across_the_hold() {
    let (latched, _) = abort_across_a_deaf_rf(false, 10_000, 20_000);
    assert_eq!(latched, None);
}

/// Once every AV-bay board reads Aborted, or the station leaves Aborted, or a
/// recovery starts, nothing more is sent.
#[test]
fn resend_stops_on_readback_reset_or_recovery() {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let seen = |owed, station_aborted, recovery: Option<&str>| Observation {
        now_ms: 100_000,
        epoch: 1,
        station_aborted,
        recovery: recovery.map(str::to_string),
        owed,
        unheard: 0,
        pilot_due: false,
    };
    for (owed, aborted, recovery) in [
        (0u8, true, None),
        (0b010, false, None),
        (0b010, true, Some("operation 7")),
    ] {
        let resender = AbortResend::default();
        resender.arm(1, WirePolicy::Untimed, None, routed_mark());
        assert_eq!(resender.step(&gs, seen(owed, aborted, recovery)), None);
        assert_eq!(
            resender.active_resends(),
            None,
            "disarmed for ({owed:#b}, {aborted}, {recovery:?})"
        );
    }
    // A newer operator Abort epoch also disarms the old one.
    let resender = AbortResend::default();
    resender.arm(1, WirePolicy::Untimed, None, routed_mark());
    assert_eq!(
        resender.step(
            &gs,
            Observation {
                epoch: 2,
                ..seen(0b010, true, None)
            }
        ),
        None
    );
    assert_eq!(resender.active_resends(), None);
    // Umbilical-only owed boards never trigger an AV-bay re-send. Each is
    // owed the one further send of an operator press, but only once an
    // ABORT would be addressed to it (none here: no topology). Real rows:
    // a_ground_board_through_real_pending_rows_gets_one_copy_when_back.
    let resender = AbortResend::default();
    resender.arm(1, WirePolicy::Untimed, None, routed_mark());
    assert_eq!(resender.step(&gs, seen(0b1111000, true, None)), None);
    assert!(!crate::comms::abort_sticky_owed(), "no AV-bay copies");
    let later = |dt| Observation {
        now_ms: 100_000 + dt,
        ..seen(0b1111000, true, None)
    };
    assert_eq!(resender.step(&gs, later(readback_resend_ms())), None);
    assert_eq!(resender.active_resends(), Some(0), "owed, not sent");
}

/// deploy-hitl-a1: the ABORT reached and was acknowledged by the AV bay at
/// once, but RF and PB read back late (their readback queries waited on the
/// radio). The re-send fired every second for 20 s; each copy re-latched the
/// umbilical boards and held the radio's capacity. An acknowledged ABORT is
/// never re-sent, however late the readback.
#[test]
fn an_acknowledged_abort_is_not_resent_for_a_late_readback() {
    let (latched, sent) = abort_across_rf(true, 0, 20_000, true);
    assert!(
        latched.is_some_and(|ms| ms < 500),
        "RF got it at once: {latched:?}"
    );
    assert_eq!(sent, 0, "no re-send of an acknowledged ABORT");
}

/// The station on two sides: the radio to the AV bay ("RF", which owns the
/// ABORT endpoint here) and the umbilical ("GB"). The radio is dead from the
/// start of the run for `outage_ms` (longer than the 30 s discovery TTL, as in
/// a takeover or any long radio outage). The operator Aborts `abort_after_ms`
/// into the outage. `unheard_until_ms` (after the Abort): the AV bay is not
/// heard, so it neither owes nor confirms the Abort. Returns when, after the
/// Abort, RF and GB first received an ABORT.
fn abort_across_a_radio_outage(
    outage_ms: u64,
    abort_after_ms: u64,
    unheard_until_ms: u64,
    run_ms: u64,
) -> (Option<u64>, Option<u64>) {
    abort_across_a_radio_outage_until_pilot(
        outage_ms,
        abort_after_ms,
        unheard_until_ms,
        run_ms,
        None,
    )
}

/// `pilot_due_ms`: PILOT is open from this long after the Abort.
fn abort_across_a_radio_outage_until_pilot(
    outage_ms: u64,
    abort_after_ms: u64,
    unheard_until_ms: u64,
    run_ms: u64,
    pilot_due_ms: Option<u64>,
) -> (Option<u64>, Option<u64>) {
    let run = abort_across_a_radio_outage_counted(
        outage_ms,
        abort_after_ms,
        unheard_until_ms,
        run_ms,
        pilot_due_ms,
    );
    (run.rf, run.gb)
}

/// What `abort_across_a_radio_outage_counted` saw.
#[derive(Debug)]
struct OutageRun {
    /// When RF and GB first got an ABORT, after the press (ms).
    rf: Option<u64>,
    gb: Option<u64>,
    /// Distinct ABORT packets RF received.
    rf_aborts: usize,
    /// Most re-sends the station counted while armed.
    max_resends: u32,
    /// Still armed at the end.
    armed_at_end: bool,
}

fn abort_across_a_radio_outage_counted(
    outage_ms: u64,
    abort_after_ms: u64,
    unheard_until_ms: u64,
    run_ms: u64,
    pilot_due_ms: Option<u64>,
) -> OutageRun {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let abort = crate::telemetry_schema::data_type("ABORT");
    let board = |name: &str,
                 got: &Arc<Mutex<Option<u64>>>,
                 ids: &Arc<Mutex<std::collections::BTreeSet<u64>>>| {
        let (seen, at, ids) = (got.clone(), now.clone(), ids.clone());
        Arc::new(Router::new_with_clock(
            RouterConfig::new([EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("ABORT"),
                move |p| {
                    if p.data_type() == abort {
                        seen.lock()
                            .unwrap()
                            .get_or_insert(at.load(Ordering::Relaxed));
                        ids.lock().unwrap().insert(p.packet_id());
                    }
                    Ok(())
                },
            )])
            .with_sender(name),
            clock(&now),
        ))
    };
    let (rf_got, gb_got) = (
        Arc::new(Mutex::new(None::<u64>)),
        Arc::new(Mutex::new(None::<u64>)),
    );
    let (rf_ids, gb_ids): (Arc<Mutex<std::collections::BTreeSet<u64>>>, _) =
        (Default::default(), Arc::new(Mutex::new(Default::default())));
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    let (rf, gb) = (board("RF", &rf_got, &rf_ids), board("GB", &gb_got, &gb_ids));
    type Wire = Arc<Mutex<Vec<Vec<u8>>>>;
    let (to_rf, rf_to_gs, to_gb, gb_to_gs): (Wire, Wire, Wire, Wire) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let tx = |w: &Wire| {
        let w = w.clone();
        move |b: &[u8]| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        }
    };
    let gs_radio = gs.add_side_packed_with_options(
        "rocket_comms",
        tx(&to_rf),
        crate::rocket_router_side_options(&link, false),
    );
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        tx(&rf_to_gs),
        crate::rocket_router_side_options(&link, false),
    );
    let gs_umbilical = gs.add_side_packed("umbilical_comms", tx(&to_gb));
    let gb_side = gb.add_side_packed("umbilical", tx(&gb_to_gs));
    let start = now.load(Ordering::Relaxed);
    let abort_at = start + 1_000 + abort_after_ms;
    let radio_back = start + 1_000 + outage_ms;
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let t = now.load(Ordering::Relaxed);
            let radio = t < start + 1_000 || t >= radio_back;
            for r in [&gs, &rf, &gb] {
                let _ = r.poll_discovery();
                let _ = r.process_all_queues();
            }
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if radio {
                    let _ = rf.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *rf_to_gs.lock().unwrap()) {
                if radio {
                    let _ = gs.rx_packed_from_side(&b, gs_radio);
                }
            }
            for b in std::mem::take(&mut *to_gb.lock().unwrap()) {
                let _ = gb.rx_packed_from_side(&b, gb_side);
            }
            for b in std::mem::take(&mut *gb_to_gs.lock().unwrap()) {
                let _ = gs.rx_packed_from_side(&b, gs_umbilical);
            }
        }
    };
    for r in [&gs, &rf, &gb] {
        r.announce_discovery().unwrap();
    }
    pump(100);
    while now.load(Ordering::Relaxed) < abort_at {
        pump(10);
    }
    let resender = AbortResend::default();
    let routed = av_bay_routed_now(&gs);
    crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    arm_now(&resender, routed);
    let mut max_resends = 0;
    while now.load(Ordering::Relaxed) < abort_at + run_ms {
        pump(5);
        let t = now.load(Ordering::Relaxed);
        let heard = t >= abort_at + unheard_until_ms;
        let aborted = rf_got.lock().unwrap().is_some();
        let (owed, unheard) = match (aborted, heard) {
            (true, _) => (0, 0),
            (false, true) => (0b111, 0),
            (false, false) => (0, 0b111),
        };
        resender.step(
            &gs,
            Observation {
                pilot_due: pilot_due_ms.is_some_and(|due| t >= abort_at + due),
                ..observation(t, owed, unheard)
            },
        );
        max_resends = max_resends.max(resender.active_resends().unwrap_or(0));
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let since = |got: &Arc<Mutex<Option<u64>>>| got.lock().unwrap().map(|t| t - abort_at);
    let rf_aborts = rf_ids.lock().unwrap().len();
    OutageRun {
        rf: since(&rf_got),
        gb: since(&gb_got),
        rf_aborts,
        max_resends,
        armed_at_end: resender.active_resends().is_some(),
    }
}

/// rrls_takeover on GS fc0de4d: the radio was out 40 s, the Abort came 0.4 s
/// after it returned, and the station's radio route to the AV bay had aged
/// out (no AV-bay discovery frame heard yet). The SDK routed the ABORT to the
/// umbilical only, the re-send never fired (no AV-bay board ever owed it in
/// flight), and the AV bay never got the Abort. It must get it once the AV
/// bay is reachable again.
#[test]
fn an_abort_sent_while_the_radio_route_is_expired_reaches_the_av_bay() {
    let (rf, gb) = abort_across_a_radio_outage(40_000, 39_500, 0, 20_000);
    eprintln!("ABORT_AFTER_ROUTE_EXPIRY rf={rf:?} gb={gb:?}");
    assert!(
        gb.is_some_and(|ms| ms < 500),
        "the umbilical got it at once: {gb:?}"
    );
    let ms = rf.unwrap_or_else(|| panic!("the AV bay never got the Abort"));
    // Radio back 0.5 s after the Abort; rediscovery takes a topology request.
    assert!(
        ms <= 500 + 2 * TOPOLOGY_REQUEST_MS_FOR_TEST + 1_000,
        "AV bay got it {ms} ms after the Abort"
    );
}

/// The same outage, with the Abort pressed while the AV bay is unheard: it
/// neither owes nor confirms the Abort, which must not end the re-send.
#[test]
fn an_abort_pressed_while_the_av_bay_is_unheard_reaches_it_when_heard_again() {
    let (rf, gb) = abort_across_a_radio_outage(40_000, 35_000, 6_000, 20_000);
    eprintln!("ABORT_WHILE_UNHEARD rf={rf:?} gb={gb:?}");
    assert!(
        gb.is_some_and(|ms| ms < 500),
        "the umbilical got it at once: {gb:?}"
    );
    let ms = rf.unwrap_or_else(|| panic!("the AV bay never got the Abort"));
    assert!(
        ms <= 6_000 + 2 * TOPOLOGY_REQUEST_MS_FOR_TEST + 1_000,
        "AV bay got it {ms} ms after the Abort"
    );
}

const TOPOLOGY_REQUEST_MS_FOR_TEST: u64 = TOPOLOGY_REQUEST_MS;
fn av_bay_routed_now(router: &Router) -> SendMark {
    send_mark(router)
}
fn arm_now(resender: &AbortResend, mark: SendMark) {
    resender.arm(1, WirePolicy::Untimed, None, mark);
}
fn routed_mark() -> SendMark {
    SendMark {
        av_bay_routed: true,
        routed_boards: AV_BAY_MASK,
        ..SendMark::default()
    }
}
fn observation(now_ms: u64, owed: u8, unheard: u8) -> Observation {
    Observation {
        now_ms,
        epoch: 1,
        station_aborted: true,
        recovery: None,
        owed,
        unheard,
        pilot_due: false,
    }
}

/// The station's own Aborted FLIGHT_STATE rides every ABORT gap copy while it
/// is owed (comms::set_abort_gap_flight_state), and from own_network_variable
/// only: it stops once every AV-bay board reads Aborted, on Reset (the
/// station leaves Aborted), and when the re-send is disarmed for a recovery.
#[test]
fn the_owed_aborted_flight_state_rides_abort_gap_copies_until_readback_or_reset() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    gs.enable_network_variable(ty, sedsnet::router::NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let own = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        1_767_225_600_000,
        Arc::from([15u8]),
    )
    .unwrap();
    gs.set_network_variable(own).unwrap();
    let id = gs
        .own_network_variable(ty)
        .expect("the station's own write")
        .packet_id();
    let seen = |owed, station_aborted| Observation {
        now_ms: 100_000,
        epoch: 1,
        station_aborted,
        recovery: None,
        owed,
        unheard: 0,
        pilot_due: false,
    };
    let resender = AbortResend::default();
    resender.arm(1, WirePolicy::Untimed, None, routed_mark());
    resender.step(&gs, seen(0b100, true));
    assert_eq!(
        crate::comms::abort_gap_flight_state_for_test(),
        Some(id),
        "owed: PB does not read Aborted yet"
    );
    resender.step(&gs, seen(0, true));
    assert_eq!(
        crate::comms::abort_gap_flight_state_for_test(),
        None,
        "every AV-bay board reads Aborted"
    );
    let resender = AbortResend::default();
    resender.arm(1, WirePolicy::Untimed, None, routed_mark());
    resender.step(&gs, seen(0b100, true));
    assert_eq!(crate::comms::abort_gap_flight_state_for_test(), Some(id));
    resender.step(&gs, seen(0b100, false));
    assert_eq!(
        crate::comms::abort_gap_flight_state_for_test(),
        None,
        "Reset: the station left Aborted"
    );
    let resender = AbortResend::default();
    resender.arm(1, WirePolicy::Untimed, None, routed_mark());
    resender.step(&gs, seen(0b100, true));
    resender.disarm("recovery prepared");
    assert_eq!(
        crate::comms::abort_gap_flight_state_for_test(),
        None,
        "disarmed for a recovery"
    );
}

/// R3-C hand-back: RF's announcer was fresh but the station's route to FC had
/// aged out (RF's topology naming FC was lost), so the SDK put the operator's
/// ABORT on no radio frame for 5.6 s and FC latched at 6.1 s. An Abort is
/// never held for want of a route: an owed AV-bay board without a route of its
/// own gets the ABORT and the Aborted FLIGHT_STATE written straight onto the
/// radio side at once (end to end: GS writer -> radio -> RF router -> CAN ->
/// FC router, with RF holding no station-side owner row for it), and the
/// station asks for topology on each held re-send.
#[test]
fn an_abort_with_no_route_to_fc_still_reaches_fc_and_rf_at_once() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let abort = crate::telemetry_schema::data_type("ABORT");
    let fstate = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let fc_got = Arc::new(Mutex::new(None::<u64>));
    let (seen, at) = (fc_got.clone(), now.clone());
    let fc = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            move |p| {
                if p.data_type() == abort {
                    seen.lock()
                        .unwrap()
                        .get_or_insert(at.load(Ordering::Relaxed));
                }
                Ok(())
            },
        )])
        .with_sender("FC"),
        clock(&now),
    ));
    let rf_fs = Arc::new(Mutex::new(None::<(u64, u8)>));
    let rf = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("RF"),
        clock(&now),
    ));
    rf.enable_network_variable(
        fstate,
        sedsnet::router::NetworkVariablePermissions::READ_ONLY,
    )
    .unwrap();
    let (seen, at) = (rf_fs.clone(), now.clone());
    rf.on_network_variable_update(fstate, move |p| {
        if p.payload() == [15] {
            seen.lock()
                .unwrap()
                .get_or_insert((at.load(Ordering::Relaxed), 15));
        }
        Ok(())
    })
    .unwrap();
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    gs.enable_network_variable(
        fstate,
        sedsnet::router::NetworkVariablePermissions::READ_WRITE,
    )
    .unwrap();
    type Wire = Arc<Mutex<Vec<Vec<u8>>>>;
    let (to_rf, rf_to_gs, rf_to_fc, fc_to_rf): (Wire, Wire, Wire, Wire) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let tx = |w: &Wire| {
        let w = w.clone();
        move |b: &[u8]| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        }
    };
    let gs_radio = gs.add_side_packed_with_options(
        "rocket_comms",
        tx(&to_rf),
        crate::rocket_router_side_options(&link, false),
    );
    let rf_radio = rf.add_side_packed_with_options(
        "radio",
        tx(&rf_to_gs),
        crate::rocket_router_side_options(&link, false),
    );
    let rf_can = rf.add_side_packed("can", tx(&rf_to_fc));
    let fc_can = fc.add_side_packed("can", tx(&fc_to_rf));
    // The station's radio writer: a frame injected here goes on the radio next.
    let injected = to_rf.clone();
    set_radio_injector(Some(Box::new(move |bytes: Vec<u8>| {
        injected.lock().unwrap().push(bytes);
        true
    })));
    let can_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let topology_to_gs = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            for r in [&gs, &rf, &fc] {
                let _ = r.poll_discovery();
                let _ = r.process_all_queues();
            }
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                let _ = rf.rx_packed_from_side(&b, rf_radio);
            }
            for b in std::mem::take(&mut *rf_to_gs.lock().unwrap()) {
                // Phase 2 drops RF's discovery frames to the station (lost on
                // air, as RF's topology naming FC was in R3-C); data still flows.
                let topology = sedsnet::wire_format::peek_frame_info(&b)
                    .is_ok_and(|f| sedsnet::discovery::is_discovery_type(f.envelope.ty));
                if !topology || topology_to_gs.load(Ordering::Relaxed) {
                    let _ = gs.rx_packed_from_side(&b, gs_radio);
                }
            }
            if can_up.load(Ordering::Relaxed) {
                for b in std::mem::take(&mut *rf_to_fc.lock().unwrap()) {
                    let _ = fc.rx_packed_from_side(&b, fc_can);
                }
                for b in std::mem::take(&mut *fc_to_rf.lock().unwrap()) {
                    let _ = rf.rx_packed_from_side(&b, rf_can);
                }
            } else {
                rf_to_fc.lock().unwrap().clear();
                fc_to_rf.lock().unwrap().clear();
            }
        }
    };
    // The station knows RF, but RF's topology naming FC never reaches it.
    gs.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    pump(100);
    topology_to_gs.store(false, Ordering::Relaxed);
    can_up.store(true, Ordering::Relaxed);
    fc.announce_discovery().unwrap();
    pump(100);
    assert_eq!(
        routed_av_bay_boards(&gs) & 0b010,
        0,
        "the station has no route to FC"
    );
    // The operator Abort, with the station's Aborted FLIGHT_STATE.
    let own = sedsnet::packet::Packet::new(
        fstate,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        now.load(Ordering::Relaxed),
        Arc::from([15u8]),
    )
    .unwrap();
    gs.set_network_variable(own).unwrap();
    let resender = AbortResend::default();
    let mark = send_mark(&gs);
    crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    resender.arm(1, WirePolicy::Untimed, None, mark);
    let pressed = now.load(Ordering::Relaxed);
    while now.load(Ordering::Relaxed) < pressed + 2_000 {
        let t = now.load(Ordering::Relaxed);
        let owed = if fc_got.lock().unwrap().is_some() {
            0
        } else {
            0b010
        };
        resender.step(&gs, observation(t, owed, 0));
        pump(10);
    }
    set_radio_injector(None);
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let fc_ms = fc_got.lock().unwrap().map(|t| t - pressed);
    let rf_ms = rf_fs.lock().unwrap().map(|(t, _)| t - pressed);
    eprintln!("UNROUTED_ABORT fc={fc_ms:?} rf_fstate={rf_ms:?}");
    assert!(
        fc_ms.is_some_and(|ms| ms <= 200),
        "FC got the ABORT {fc_ms:?} ms after the press (one turn: 200 ms)"
    );
    assert!(
        rf_ms.is_some_and(|ms| ms <= 200),
        "RF applied the Aborted FLIGHT_STATE {rf_ms:?} ms after the press"
    );
}

// --- No ABORT repeats once PILOT is open (to-do 774/358) ---
// Rylan: "once pilot triggers it should drop pending aborts since the motor
// will keep burning once pilot opens and aborting will only cause the fc to
// not trigger chutes." `Observation::pilot_due` comes from
// crate::abort_after_pilot (the launch clock past T0).

/// Row 1: the re-send of an ABORT that ran out of retries. Once PILOT is
/// due it stops repeating: an operator press still reaches a board whose
/// retries ran out, with exactly one further send (review round 5 BLOCKER).
/// With PILOT due from the press that is the only send after it; with PILOT
/// due at 7 s, the re-send at about 4.8 s still goes, then at most the one
/// further send. Before PILOT nothing changes.
#[test]
fn row1_no_abort_is_resent_once_pilot_is_due() {
    let (latched, sent) = abort_across_rf_until_pilot(true, 10_000, 30_000, false, Some(0));
    assert_eq!(
        sent, 1,
        "PILOT due from the press: one further send, no repeats"
    );
    assert!(
        latched.is_some(),
        "and the operator ABORT reaches RF after its hold"
    );
    let (latched, sent) = abort_across_rf_until_pilot(true, 10_000, 30_000, false, Some(7_000));
    assert!(
        (1..=2).contains(&sent),
        "the re-send before PILOT, then at most one: {sent}"
    );
    assert!(latched.is_some());
    // PILOT due only after the run: exactly as before.
    let (latched, sent) = abort_across_rf_until_pilot(true, 10_000, 20_000, false, Some(30_000));
    assert!(
        latched.is_some() && (1..=2).contains(&sent),
        "{latched:?} {sent}"
    );
}

/// Rows 2 and 3: the ABORT sent again to an AV-bay board that had no route
/// when it was pressed, once the route is back. Once PILOT is open this is
/// the one further send of an operator press (no repeats); the umbilical
/// gets the press itself at once.
#[test]
fn rows2_3_no_abort_is_sent_to_a_returning_av_bay_once_pilot_is_due() {
    let (rf, gb) = abort_across_a_radio_outage_until_pilot(40_000, 39_500, 0, 20_000, Some(0));
    assert!(gb.is_some_and(|ms| ms < 500), "the press is sent: {gb:?}");
    assert!(rf.is_some(), "route expired: sent once more after PILOT");
    let (rf, gb) = abort_across_a_radio_outage_until_pilot(40_000, 35_000, 6_000, 20_000, Some(0));
    assert!(gb.is_some_and(|ms| ms < 500), "the press is sent: {gb:?}");
    assert!(
        rf.is_some(),
        "unheard AV bay: sent once on its return after PILOT"
    );
    // PILOT due only after the run: the AV bay gets it, as before.
    let (rf, _) = abort_across_a_radio_outage_until_pilot(40_000, 39_500, 0, 20_000, Some(30_000));
    assert!(rf.is_some(), "before PILOT the re-send still reaches RF");
}

/// Review SHOULD 6 under Rylan's rule ("manual abort should always get sent
/// to all boards in any state"): a press made while PILOT is open still
/// reaches an AV-bay board that had no route when it was pressed, once its
/// route appears: one delivery, no repeat after it. The radio was out 40 s
/// and the press came 0.5 s before it returned (route expired).
#[test]
fn a_press_after_pilot_reaches_a_returning_av_bay_once() {
    const NAME: &str =
        "manual_abort_resend::tests::a_press_after_pilot_reaches_a_returning_av_bay_once";
    if !crate::abort_after_pilot::tests::in_child(NAME) {
        return;
    }
    crate::abort_after_pilot::set_ended_for_test(true);
    let run = abort_across_a_radio_outage_counted(40_000, 39_500, 0, 20_000, Some(0));
    assert!(
        run.gb.is_some_and(|ms| ms < 500),
        "the press is sent: {:?}",
        run.gb
    );
    assert!(run.rf.is_some(), "RF gets the press once its route appears");
    assert_eq!(run.rf_aborts, 1, "one delivery to RF");
    assert!(
        run.max_resends <= 1,
        "one follow-up send at most: {}",
        run.max_resends
    );
    assert!(!run.armed_at_end, "nothing left to repeat");
    assert!(!crate::comms::abort_sticky_owed(), "no sticky radio copies");
}

/// Row 4: the raw ABORT (and Aborted FLIGHT_STATE) written straight onto the
/// radio every second for an AV-bay board without a route. None once PILOT
/// is due; the re-send stops.
#[test]
fn row4_no_raw_radio_abort_once_pilot_is_due() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let written = Arc::new(Mutex::new(0usize));
    let count = written.clone();
    set_radio_injector(Some(Box::new(move |_bytes: Vec<u8>| {
        *count.lock().unwrap() += 1;
        true
    })));
    let run = |pilot_due: bool| {
        *written.lock().unwrap() = 0;
        let resender = AbortResend::default();
        // No route to the AV bay when it was pressed, and none now.
        arm_now(&resender, SendMark::default());
        for k in 0..30u64 {
            resender.step(
                &gs,
                Observation {
                    pilot_due,
                    ..observation(100_000 + k * 100, 0b111, 0)
                },
            );
        }
        (*written.lock().unwrap(), resender.active_resends())
    };
    let (before, armed) = run(false);
    let (after, stopped) = run(true);
    set_radio_injector(None);
    assert!(
        before >= 3 && armed.is_some(),
        "before PILOT: {before} raw writes"
    );
    assert_eq!(after, 0, "after PILOT: no raw radio ABORT");
    assert_eq!(stopped, Some(0), "no re-send in the window");
}

/// Row 5: the station's Aborted FLIGHT_STATE sent again while an AV-bay board
/// still does not read Aborted. Not once PILOT is open.
#[test]
fn row5_no_aborted_flight_state_resend_once_pilot_is_due() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let run = |pilot_due: bool| {
        let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
        gs.enable_network_variable(ty, sedsnet::router::NetworkVariablePermissions::READ_WRITE)
            .unwrap();
        let own = sedsnet::packet::Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            1_767_225_600_000,
            Arc::from([15u8]),
        )
        .unwrap();
        gs.set_network_variable(own).unwrap();
        let first = gs.own_network_variable(ty).unwrap().packet_id();
        let resender = AbortResend::default();
        // An Abort pressed with no route to the AV bay: its Aborted
        // FLIGHT_STATE is owed again once the AV bay is routed.
        arm_now(&resender, SendMark::default());
        // PB does not read Aborted, from the press on, past the readback
        // re-send time.
        for at in [100_000, 100_000 + readback_resend_ms()] {
            resender.step(
                &gs,
                Observation {
                    pilot_due,
                    ..observation(at, 0b100, 0)
                },
            );
        }
        let resent = gs.own_network_variable(ty).unwrap().packet_id() != first;
        (resent, gs, first)
    };
    let (resent, gs, first) = run(true);
    assert!(!resent, "after PILOT: not sent again");
    assert_eq!(
        resender_owed_flight_state(),
        None,
        "nothing owed on the radio"
    );
    // The same write is sent again by the re-send's own call, before PILOT.
    assert!(crate::network_variables::resend_aborted_flight_state(&gs).unwrap());
    assert_ne!(gs.own_network_variable(ty).unwrap().packet_id(), first);
}
fn resender_owed_flight_state() -> Option<u64> {
    crate::comms::abort_gap_flight_state_for_test()
}

/// Every station repeat ends when PILOT becomes due, also one a recovery
/// paused. The paused press is not dropped (Rylan msg450: "a manual abort
/// should always go through"): if the recovery resets nothing it resumes as
/// a post-PILOT press, with no repeats and no sticky copies; a board that
/// never got it is owed one copy (none sent here: no topology).
#[test]
fn a_paused_press_resumes_after_pilot_without_repeats() {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    resender.disarm("recovery prepared");
    resender.end_after_pilot();
    resender.resume();
    assert_eq!(resender.active_resends(), Some(0), "the press is kept");
    assert!(
        resender.armed.lock().unwrap().as_ref().unwrap().post_pilot,
        "as a post-PILOT press"
    );
    for t in (100_000..120_000).step_by(100) {
        assert_eq!(
            resender.step(
                &gs,
                Observation {
                    pilot_due: true,
                    ..observation(t, 0b111, 0)
                }
            ),
            None,
            "no repeats at {t}"
        );
    }
    assert!(!crate::comms::abort_sticky_owed(), "no sticky copies");
}

/// Review row 803 (Rylan msg445 and msg450): a manual ABORT pressed before
/// PILOT that has not reached a board when PILOT opens is still delivered
/// after PILOT, once per board that never got it, stopping at the ack: the
/// AV bay (RF, its radio route aged out at the press) and a ground board
/// (GB, away past SEDSnet's 4.8 s), through real pending rows.
#[test]
fn a_press_before_pilot_undelivered_at_pilot_reaches_every_board_once() {
    let run = abort_across_a_radio_outage_counted(40_000, 39_500, 0, 20_000, Some(1_000));
    assert!(run.rf.is_some(), "RF gets it after PILOT: {run:?}");
    assert!(
        run.rf.is_some_and(|ms| ms >= 1_000),
        "and it had not reached RF by PILOT: {run:?}"
    );
    assert!(run.max_resends <= 1, "no repeats: {run:?}");
    assert!(!run.armed_at_end, "stops at the ack: {run:?}");
    let (after, most, armed) =
        ground_board_beside_another_abort(28_500, None, 10_000, Some(1_000), 0);
    assert!(after >= 1, "GB gets it once back, after PILOT ({after})");
    assert_eq!(most, 1, "with exactly one further send");
    assert!(!armed, "stops at the ack");
}

/// Review round 5 BLOCKER: a manual ABORT pressed after PILOT is delivered
/// to a board whose SEDSnet retries ran out. Press in Descent with the AV
/// bay routed; the RF link fades for 10 s (past SEDSnet's 4.8 s), then
/// returns: the operator ABORT reaches it, with exactly one further send.
/// The same over 30 s with a board that never reads Aborted: one send, no
/// repeats.
#[test]
fn a_press_after_pilot_reaches_a_board_whose_retries_ran_out_once() {
    let (latched, sent) = abort_across_rf_until_pilot(true, 10_000, 30_000, false, Some(0));
    assert!(latched.is_some(), "the operator ABORT reaches RF");
    assert_eq!(sent, 1, "with exactly one further send");
    let (latched, sent) = abort_across_rf_until_pilot(true, 10_000, 30_000, true, Some(0));
    assert!(latched.is_some());
    assert_eq!(sent, 1, "never reads Aborted for 30 s: still one send");
}

/// Review round 5 SHOULD 1: a manual press made shortly before PILOT that
/// had not reached a board (the AV bay unrouted at T-0.5, its radio route
/// aged out) is not dropped when PILOT opens: its repeats stop, and the AV
/// bay gets it once its route is back.
#[test]
fn a_press_just_before_pilot_still_reaches_the_av_bay_once() {
    let run = abort_across_a_radio_outage_counted(40_000, 39_500, 0, 20_000, Some(500));
    assert!(
        run.gb.is_some_and(|ms| ms < 500),
        "the press is sent: {:?}",
        run.gb
    );
    assert!(run.rf.is_some(), "the AV bay gets it after PILOT: {run:?}");
    assert!(run.max_resends <= 1, "no repeats: {run:?}");
    assert!(!run.armed_at_end, "then nothing left: {run:?}");
    assert!(!crate::comms::abort_sticky_owed(), "no sticky copies");
}

/// How the second ABORT of `ground_board_beside_another_abort` is owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Second {
    /// Another ABORT (an automatic one): not this press's.
    Other,
    /// A re-queue of this press (as `send_to_unaddressed` makes), frozen
    /// without the away board.
    Own,
}

/// Real pending rows: GS with RF on the radio and the Gateway Board (a
/// ground board) on the umbilical. GB goes silent `gb_silent_before_ms`
/// before the press (its route then ages out of the 30 s TTL during the
/// press's span), RF goes silent at the press. `second` queues another ABORT
/// `second_at_ms` after the press (None: no second ABORT). GB is heard again
/// `gb_back_ms` after the press (0: never silent). PILOT is due from
/// `pilot_due_ms` after the press. RF reads Aborted throughout; GB reads
/// Aborted `readback_ms` after it first got an ABORT. Returns (the ABORTs GB
/// got after it came back, the most re-sends counted, still armed at the
/// end).
fn ground_board_beside_another_abort(
    gb_silent_before_ms: u64,
    second: Option<(Second, u64)>,
    gb_back_ms: u64,
    pilot_due_ms: Option<u64>,
    readback_ms: u64,
) -> (usize, u32, bool) {
    let run = ground_board_run(
        gb_silent_before_ms,
        second,
        gb_back_ms,
        pilot_due_ms,
        readback_ms,
        false,
        false,
    );
    (run.after, run.most, run.armed)
}

/// What `ground_board_run` saw.
#[derive(Debug)]
struct GbRun {
    /// ABORTs (distinct packet ids) GB got after it came back.
    after: usize,
    /// ABORTs (distinct packet ids) GB got in all.
    total: usize,
    /// The most re-sends counted.
    most: u32,
    /// Still armed at the end.
    armed: bool,
}

/// `ground_board_beside_another_abort`; with `hold_abort` GB's umbilical
/// side holds the newest ABORT queued while GB is away and writes it on
/// GB's return, as the radio worker's away handling does
/// (telemetry_task/radio_io/away_drops.rs). With `link_presence` GB counts
/// as present while its link is up (its own telemetry), not only while the
/// station holds a fresh discovery route to it. `readback_ms` u64::MAX: GB
/// never reads back Aborted.
fn ground_board_run(
    gb_silent_before_ms: u64,
    second: Option<(Second, u64)>,
    gb_back_ms: u64,
    pilot_due_ms: Option<u64>,
    readback_ms: u64,
    hold_abort: bool,
    link_presence: bool,
) -> GbRun {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let abort = crate::telemetry_schema::data_type("ABORT");
    let gb_got: Arc<Mutex<Vec<(u64, u64)>>> = Default::default();
    let board = |name: &str, got: Option<Arc<Mutex<Vec<(u64, u64)>>>>| {
        let at = now.clone();
        Arc::new(Router::new_with_clock(
            RouterConfig::new([EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("ABORT"),
                move |p| {
                    if let Some(got) = got.as_ref()
                        && p.data_type() == abort
                    {
                        got.lock()
                            .unwrap()
                            .push((at.load(Ordering::Relaxed), p.packet_id()));
                    }
                    Ok(())
                },
            )])
            .with_sender(name),
            clock(&now),
        ))
    };
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    let (rf, gb) = (board("RF", None), board("GB", Some(gb_got.clone())));
    type Wire = Arc<Mutex<Vec<Vec<u8>>>>;
    let (to_rf, rf_to_gs, to_gb, gb_to_gs): (Wire, Wire, Wire, Wire) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let tx = |w: &Wire| {
        let w = w.clone();
        move |b: &[u8]| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        }
    };
    let gs_radio = gs.add_side_packed_with_options(
        "rocket_comms",
        tx(&to_rf),
        crate::rocket_router_side_options(&link, false),
    );
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        tx(&rf_to_gs),
        crate::rocket_router_side_options(&link, false),
    );
    let gs_umbilical = gs.add_side_packed("umbilical_comms", tx(&to_gb));
    let gb_side = gb.add_side_packed("umbilical", tx(&gb_to_gs));
    let start = now.load(Ordering::Relaxed);
    let press_at = start + 2_000 + gb_silent_before_ms;
    let gb_silent = (start + 2_000, press_at + gb_back_ms);
    let held: Mutex<Option<Vec<u8>>> = Mutex::new(None);
    let is_abort = |b: &[u8]| {
        sedsnet::wire_format::unpack_packet(b).is_ok_and(|packet| packet.data_type() == abort)
    };
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let t = now.load(Ordering::Relaxed);
            let rf_up = t < press_at;
            let gb_up = t < gb_silent.0 || t >= gb_silent.1;
            for r in [&gs, &rf, &gb] {
                let _ = r.poll_discovery();
                let _ = r.process_all_queues();
            }
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if rf_up {
                    let _ = rf.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *rf_to_gs.lock().unwrap()) {
                if rf_up {
                    let _ = gs.rx_packed_from_side(&b, gs_radio);
                }
            }
            if gb_up && let Some(b) = held.lock().unwrap().take() {
                let _ = gb.rx_packed_from_side(&b, gb_side);
            }
            for b in std::mem::take(&mut *to_gb.lock().unwrap()) {
                if gb_up {
                    let _ = gb.rx_packed_from_side(&b, gb_side);
                } else if hold_abort && is_abort(&b) {
                    *held.lock().unwrap() = Some(b);
                }
            }
            for b in std::mem::take(&mut *gb_to_gs.lock().unwrap()) {
                if gb_up {
                    let _ = gs.rx_packed_from_side(&b, gs_umbilical);
                }
            }
        }
    };
    // GB counts as present only while the station hears it (a fresh route).
    let gb_heard = |router: &Router| {
        let ttl = sedsnet::discovery::DISCOVERY_ROUTE_TTL_MS;
        router.export_topology().routes.iter().any(|route| {
            route.age_ms <= ttl
                && route
                    .announcers
                    .iter()
                    .any(|peer| peer.age_ms <= ttl && peer.sender_id == "GB")
        })
    };
    for r in [&gs, &rf, &gb] {
        r.announce_discovery().unwrap();
    }
    pump(100);
    while now.load(Ordering::Relaxed) < press_at {
        pump(10);
    }
    const GB_BIT: u8 = 0b10_0000;
    let resender = AbortResend::default();
    let mark = av_bay_routed_now(&gs);
    let (press, _, _) =
        crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    // As the publisher: transmitted, its owners read, then armed and noted.
    let _ = gs.process_all_queues();
    let sent = |id: u64| crate::manual_abort_utc::PressSent {
        packet_id: id,
        owners: gs
            .export_reliable_pending_stats()
            .iter()
            .find(|row| row.packet_id == id)
            .map(|row| row.pending_destinations.clone()),
    };
    let press_sent = sent(press);
    arm_now(&resender, mark);
    resender.note_press_packet(1, &gs, &press_sent);
    let mut second = second;
    let mut most = 0;
    while now.load(Ordering::Relaxed) < press_at + gb_back_ms + 15_000 {
        pump(5);
        let t = now.load(Ordering::Relaxed);
        if let Some((owner, at)) = second
            && t >= press_at + at
        {
            second = None;
            let (id, _, _) =
                crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed)
                    .unwrap();
            let _ = gs.process_all_queues();
            if owner == Second::Own {
                resender.note_press_packet(1, &gs, &sent(id));
            }
        }
        let got = gb_got
            .lock()
            .unwrap()
            .first()
            .is_some_and(|(at, _)| t >= at.saturating_add(readback_ms));
        let heard = if link_presence {
            t < gb_silent.0 || t >= gb_silent.1
        } else {
            gb_heard(&gs)
        };
        let (owed, unheard) = match (got, heard) {
            (true, _) => (0, 0),
            (false, true) => (GB_BIT, 0),
            (false, false) => (0, GB_BIT),
        };
        resender.step(
            &gs,
            Observation {
                pilot_due: pilot_due_ms.is_some_and(|due| t >= press_at + due),
                ..observation(t, owed, unheard)
            },
        );
        most = most.max(resender.active_resends().unwrap_or(0));
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let back = press_at + gb_back_ms;
    let got = gb_got.lock().unwrap();
    let ids = |from: u64| {
        got.iter()
            .filter(|(at, _)| *at >= from)
            .map(|(_, id)| *id)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    GbRun {
        after: ids(back),
        total: ids(0),
        most,
        armed: resender.active_resends().is_some(),
    }
}

/// Review round 6 BLOCKER 1: an acknowledgement is read only from this
/// press's own pending rows. GB is away (its route ages out during the
/// press's span); another ABORT queued meanwhile does not name it; the
/// press's row then runs out with GB still on it and is removed whole. GB
/// did not acknowledge it: once it is back it gets the ABORT, with exactly
/// one further send. The same when the second ABORT is this press's own
/// re-queue frozen without GB (`send_to_unaddressed`). Before and after
/// PILOT.
#[test]
fn a_ground_board_left_off_another_abort_row_still_gets_the_press() {
    for second in [Second::Other, Second::Own] {
        for pilot in [None, Some(0)] {
            let (after, most, armed) =
                ground_board_beside_another_abort(28_500, Some((second, 2_000)), 10_000, pilot, 0);
            assert!(
                after >= 1,
                "{second:?} {pilot:?}: GB gets the ABORT once back ({after}, {most})"
            );
            assert_eq!(most, 1, "{second:?} {pilot:?}: exactly one further send");
            assert!(!armed, "{second:?} {pilot:?}: then nothing left");
        }
    }
}

/// Real pending rows, no second ABORT: GB away past SEDSnet's 4.8 s at the
/// press gets it once when it returns, before and after PILOT.
#[test]
fn a_ground_board_through_real_pending_rows_gets_one_copy_when_back() {
    for pilot in [None, Some(0)] {
        let (after, most, armed) =
            ground_board_beside_another_abort(28_500, None, 10_000, pilot, 0);
        assert!(after >= 1, "{pilot:?}: away, then back: gets it ({after})");
        assert_eq!(most, 1, "{pilot:?}: one further send");
        assert!(!armed);
    }
}

/// Review round 6 LOW: GB was there and acknowledged the press at once, but
/// its readback is slow. PILOT opens half a second later: the
/// acknowledgement seen before PILOT carries over, so it is sent nothing
/// more.
#[test]
fn an_acknowledgement_before_pilot_carries_over() {
    let (_, most, armed) = ground_board_beside_another_abort(0, None, 0, Some(500), 20_000);
    assert_eq!(most, 0, "acknowledged: no further send");
    assert!(!armed, "nothing owed");
}

/// Review round 7 SHOULD: an extra send counts for a board only on this
/// press's own evidence. After PILOT an extra send for FC went out but
/// SEDSnet froze its row without FC; meanwhile another ABORT keeps retrying
/// on the same radio side toward RF. That traffic does not count as
/// reaching FC: FC is still owed its copy.
#[test]
fn another_aborts_traffic_does_not_count_as_reaching_a_board() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let gs = Router::new_with_clock(RouterConfig::new([]).with_sender("GS"), clock(&now));
    let rf = Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            |_| Ok(()),
        )])
        .with_sender("RF"),
        clock(&now),
    );
    let (to_rf, to_gs): (Arc<Mutex<Vec<Vec<u8>>>>, Arc<Mutex<Vec<Vec<u8>>>>) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let w = to_rf.clone();
    let gs_side = gs.add_side_packed_with_options(
        "rocket_comms",
        move |b| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    let w = to_gs.clone();
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        move |b| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    let deaf = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let _ = gs.process_all_queues();
            let _ = rf.process_all_queues();
            let up = !deaf.load(Ordering::Relaxed);
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if up {
                    let _ = rf.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *to_gs.lock().unwrap()) {
                if up {
                    let _ = gs.rx_packed_from_side(&b, gs_side);
                }
            }
        }
    };
    gs.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    pump(100);
    assert!(av_bay_abort_route(&gs), "the radio side reaches the AV bay");
    // RF goes quiet: another ABORT keeps retrying toward it on the radio.
    deaf.store(true, Ordering::Relaxed);
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    const FC: u8 = 0b10;
    let t0 = now.load(Ordering::Relaxed);
    resender.step(
        &gs,
        Observation {
            pilot_due: true,
            ..observation(t0, FC, 0)
        },
    );
    // The extra send for FC went out, frozen without FC.
    {
        let mut armed = resender.armed.lock().unwrap();
        let armed = armed.as_mut().unwrap();
        armed.extra_sent |= FC;
        armed.extra_verify = Some((FC, t0));
    }
    crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    while now.load(Ordering::Relaxed) < t0 + 1_500 {
        pump(10);
        resender.step(
            &gs,
            Observation {
                pilot_due: true,
                ..observation(now.load(Ordering::Relaxed), FC, 0)
            },
        );
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let armed = resender.armed.lock().unwrap();
    let armed = armed.as_ref().expect("FC is still owed its copy");
    assert_eq!(armed.extra_sent & FC, 0, "FC's copy is owed again");
}

#[path = "manual_abort_resend_once_tests.rs"]
mod once;
