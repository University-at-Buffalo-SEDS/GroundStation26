//! Exactly one further copy per board (review round 10): a slow or missing
//! readback, an ABORT held for an away board, a board no ABORT reaches, and
//! PB's Aborted FLIGHT_STATE after PILOT.
use super::*;

/// Review round 10 BLOCKER 1: a board that acknowledges at once (the
/// umbilical) is seen leaving this press's own row, whatever its readback
/// does. GB away at the press, back at +10 s: it gets exactly one copy with
/// a slow (1.5, 4, 9 s) or no readback, before and after PILOT. GB there at
/// the press with a slow or no readback: the press is its only copy.
#[test]
fn an_acknowledging_board_with_a_slow_or_no_readback_gets_one_copy() {
    for readback in [1_500, 4_000, 9_000, u64::MAX] {
        for pilot in [None, Some(0)] {
            let run = ground_board_run(28_500, None, 10_000, pilot, readback, false, false);
            assert_eq!(run.total, 1, "away, readback {readback} {pilot:?}: {run:?}");
            assert_eq!(run.most, 1, "readback {readback} {pilot:?}: {run:?}");
            assert!(!run.armed, "readback {readback} {pilot:?}: {run:?}");
            let run = ground_board_run(0, None, 0, pilot, readback, false, false);
            assert_eq!(
                run.total, 1,
                "there, readback {readback} {pilot:?}: {run:?}"
            );
            assert_eq!(run.most, 0, "readback {readback} {pilot:?}: {run:?}");
        }
    }
}

/// Review round 10 SHOULD: GB away (15 s, so its route stays fresh) when the
/// press went out on its side; the side holds the ABORT and writes it on
/// GB's return, after the press's row ran out. That held copy is GB's copy:
/// GB reads back Aborted within one readback round of its return, and
/// nothing more is sent to it.
///
/// Review round 11 SHOULD: also with a readback slower than the 3 s return
/// wait, or none: the write itself is credited (the radio worker reports
/// the held operator ABORTs it writes on the return).
#[test]
fn an_abort_held_for_an_away_board_is_its_copy() {
    for readback in [1_000, 3_500, 4_000, 9_000, u64::MAX] {
        for pilot in [None, Some(0)] {
            let run = ground_board_run(5_000, None, 10_000, pilot, readback, true, true);
            assert_eq!(
                run.total, 1,
                "{readback} {pilot:?}: only the held press: {run:?}"
            );
            assert_eq!(
                run.most, 0,
                "{readback} {pilot:?}: no further send: {run:?}"
            );
        }
    }
}

/// Review round 10 LOW: a present board owed its copy that no ABORT is ever
/// addressed to (no ABORT endpoint in the topology) is given up after a
/// discovery route's lifetime, with nothing sent; the press then ends.
#[test]
fn a_board_no_abort_is_ever_addressed_to_is_given_up() {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    const GW: u8 = 0b10_0000;
    for t in (100_000..129_000).step_by(100) {
        assert_eq!(resender.step(&gs, observation(t, GW, 0)), None);
    }
    assert!(
        resender.active_resends().is_some(),
        "still owed before 30 s"
    );
    for t in (129_000..132_000).step_by(100) {
        assert_eq!(resender.step(&gs, observation(t, GW, 0)), None);
    }
    assert_eq!(resender.active_resends(), None, "given up, press ended");
}

/// Review round 10 BLOCKER 2: once PILOT is open (ENDED), the operator
/// press's Aborted FLIGHT_STATE follow-up still goes; every other Aborted
/// re-send stays dropped. PB on its own (RF and FC acknowledged, PB still
/// not reading Aborted) gets its one copy, the Aborted FLIGHT_STATE, and
/// nothing more.
#[test]
fn after_pilot_pb_alone_gets_its_aborted_flight_state_once() {
    const NAME: &str =
        "manual_abort_resend::tests::once::after_pilot_pb_alone_gets_its_aborted_flight_state_once";
    if !crate::abort_after_pilot::tests::in_child(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    crate::abort_after_pilot::set_ended_for_test(true);
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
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
    let id = || gs.own_network_variable(ty).unwrap().packet_id();
    let first = id();
    assert!(
        !crate::network_variables::resend_aborted_flight_state(&gs).unwrap(),
        "an automatic Aborted re-send stays dropped after PILOT"
    );
    assert_eq!(id(), first);
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    let mut ids = std::collections::BTreeSet::from([first]);
    for t in (100_000..120_000).step_by(100) {
        resender.step(
            &gs,
            Observation {
                pilot_due: true,
                ..observation(t, PB_MASK, 0)
            },
        );
        ids.insert(id());
    }
    assert_eq!(ids.len(), 2, "PB's one Aborted FLIGHT_STATE copy");
    assert_eq!(resender.active_resends(), None, "then nothing owed");
}

const GW: u8 = 0b10_0000;
const VB: u8 = 0b1_0000;
const FC: u8 = 0b010;

fn known(now_ms: u64, owed: u8, unheard: u8, pilot_due: bool, presence_known: bool) -> Observation {
    Observation {
        pilot_due,
        presence_known,
        ..observation(now_ms, owed, unheard)
    }
}

/// Review round 11 BLOCKER: the give-up of a board no ABORT is addressed to
/// counts only 30 s of continuous known presence. Time away does not count:
/// present one pass, away 100 s, then back, it is given up 30 s after its
/// return, not at once. GW before PILOT, FC after.
#[test]
fn time_away_does_not_count_toward_the_unaddressable_give_up() {
    crate::telemetry_schema::initialize().unwrap();
    for (bit, pilot) in [(GW, false), (FC, true)] {
        let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
        let resender = AbortResend::default();
        arm_now(&resender, routed_mark());
        resender.step(&gs, known(100_000, bit, 0, pilot, true));
        for t in (100_100..200_000).step_by(100) {
            resender.step(&gs, known(t, 0, bit, pilot, true));
        }
        for t in (200_000..229_000).step_by(100) {
            resender.step(&gs, known(t, bit, 0, pilot, true));
        }
        assert!(
            resender.active_resends().is_some(),
            "{bit:#b}: time away does not count"
        );
        for t in (229_000..231_000).step_by(100) {
            resender.step(&gs, known(t, bit, 0, pilot, true));
        }
        assert_eq!(resender.active_resends(), None, "{bit:#b}: 30 s back");
    }
}

/// Review round 11 BLOCKER: a busy status read (every board reads present,
/// presence unknown) neither starts nor continues the give-up: an away
/// board with two such passes 31 s apart is never given up.
#[test]
fn busy_presence_reads_give_up_no_away_board() {
    crate::telemetry_schema::initialize().unwrap();
    for (bit, pilot) in [(GW, false), (FC, true)] {
        let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
        let resender = AbortResend::default();
        arm_now(&resender, routed_mark());
        for t in (100_000..300_000).step_by(100) {
            let busy = t == 150_000 || t == 181_000;
            if busy {
                resender.step(&gs, known(t, bit, 0, pilot, false));
            } else {
                resender.step(&gs, known(t, 0, bit, pilot, true));
            }
        }
        assert!(
            resender.active_resends().is_some(),
            "{bit:#b}: busy reads of an away board give nothing up"
        );
    }
}

/// Review round 11 BLOCKER: on an RRLS presence is never known (every board
/// reads present): a board out of route is never given up.
#[test]
fn an_rrls_gives_up_no_board() {
    crate::telemetry_schema::initialize().unwrap();
    for (bit, pilot) in [(GW, false), (FC, true)] {
        let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
        let resender = AbortResend::default();
        arm_now(&resender, routed_mark());
        for t in (100_000..300_000).step_by(100) {
            resender.step(&gs, known(t, bit, 0, pilot, false));
        }
        assert!(
            resender.active_resends().is_some(),
            "{bit:#b}: presence never known (RRLS): nothing given up"
        );
    }
}

/// Review round 11: a board given up is owed again once it is heard after
/// being away (its bounds start fresh). VB away keeps the press armed.
#[test]
fn a_given_up_board_is_owed_again_after_it_returns() {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    for t in (100_000..131_000).step_by(100) {
        resender.step(&gs, observation(t, GW, VB));
    }
    for t in (131_000..141_000).step_by(100) {
        resender.step(&gs, observation(t, 0, GW | VB));
    }
    // VB now reads Aborted: only GW, owed again, keeps the press.
    for t in (141_000..170_000).step_by(100) {
        resender.step(&gs, observation(t, GW, 0));
    }
    assert!(resender.active_resends().is_some(), "GW owed again");
    for t in (170_000..172_000).step_by(100) {
        resender.step(&gs, observation(t, GW, 0));
    }
    assert_eq!(resender.active_resends(), None, "given up again after 30 s");
}

/// Review round 11: "once" means once delivered (resend only after SEDSnet
/// gave up or the board was away; stop at the ack). GB away at the press,
/// back at +10 s: its one send at about +13 s names it, but frames to GB
/// are lost (GB still heard) until +19 s, so SEDSnet's retries run out. It
/// is sent once more, and that copy is delivered. When every copy is lost,
/// also across a later absence, still only that one more send.
#[test]
fn a_send_whose_retries_ran_out_goes_once_more() {
    for pilot in [None, Some(0)] {
        let case = GbCase {
            silent_before_ms: 5_000,
            back_ms: 10_000,
            pilot_due_ms: pilot,
            readback_ms: u64::MAX,
            link_presence: true,
            deaf: Some((9_000, 19_000)),
            ..GbCase::default()
        };
        let run = gb_case(case.clone());
        assert_eq!(
            run.total, 1,
            "{pilot:?}: the second send is delivered: {run:?}"
        );
        assert_eq!(run.most, 2, "{pilot:?}: {run:?}");
        assert!(!run.armed, "{pilot:?}: acknowledged, done: {run:?}");
        let run = gb_case(GbCase {
            away: vec![(30_000, 35_000)],
            deaf: Some((9_000, 60_000)),
            ..case
        });
        assert_eq!(run.total, 0, "{pilot:?}: {run:?}");
        assert_eq!(run.most, 2, "{pilot:?}: never a third send: {run:?}");
    }
}

/// Review round 11: PB's copy counts only when the Aborted FLIGHT_STATE was
/// actually sent. With no Aborted value of the station's to send, nothing
/// is counted as PB's copy; once there is one and PB is heard again after
/// being away, PB gets it. VB away keeps the press armed.
#[test]
fn pb_gets_its_copy_only_from_a_flight_state_actually_sent() {
    const NAME: &str =
        "manual_abort_resend::tests::once::pb_gets_its_copy_only_from_a_flight_state_actually_sent";
    if !crate::abort_after_pilot::tests::in_child(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    crate::abort_after_pilot::set_ended_for_test(true);
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    gs.enable_network_variable(ty, sedsnet::router::NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    let o = |t, owed, unheard| known(t, owed, unheard, true, true);
    for t in (100_000..110_000).step_by(100) {
        resender.step(&gs, o(t, PB_MASK, VB));
    }
    assert!(gs.own_network_variable(ty).is_none(), "nothing to send yet");
    let own = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        1_767_225_600_000,
        Arc::from([15u8]),
    )
    .unwrap();
    gs.set_network_variable(own).unwrap();
    let id = || gs.own_network_variable(ty).unwrap().packet_id();
    let first = id();
    for t in (110_000..115_000).step_by(100) {
        resender.step(&gs, o(t, 0, PB_MASK | VB));
    }
    let mut ids = std::collections::BTreeSet::from([first]);
    for t in (115_000..135_000).step_by(100) {
        resender.step(&gs, o(t, PB_MASK, VB));
        ids.insert(id());
    }
    assert_eq!(ids.len(), 2, "PB's one copy once there is one to send");
}

/// Rylan msg472 (row 842): the station's own "Launch only partly delivered"
/// Abort is tagged automatic. Before PILOT it is delivered and repeated
/// exactly as an operator press; once PILOT is open it gets no further copy,
/// while an operator press still reaches each board once. GB away at the
/// press, back at +10 s.
#[test]
fn a_station_abort_gets_no_further_copy_after_pilot() {
    let case = |pilot, automatic| GbCase {
        silent_before_ms: 28_500,
        back_ms: 10_000,
        pilot_due_ms: pilot,
        automatic,
        ..GbCase::default()
    };
    assert_eq!(
        gb_case(case(None, true)),
        gb_case(case(None, false)),
        "before PILOT: unchanged"
    );
    let operator = gb_case(case(Some(0), false));
    assert_eq!(
        operator.after, 1,
        "an operator press reaches GB once: {operator:?}"
    );
    let station = gb_case(case(Some(0), true));
    assert_eq!(station.after, 0, "no further copy: {station:?}");
    assert_eq!(station.most, 0, "{station:?}");
    assert!(!station.armed, "{station:?}");
}

/// Rylan msg472: a station-generated Stop armed or paused when PILOT opens
/// is dropped (no post-PILOT press); an operator press is kept.
#[test]
fn pilot_drops_a_station_abort_and_keeps_an_operator_press() {
    for paused in [false, true] {
        for automatic in [false, true] {
            let resender = AbortResend::default();
            arm_now(&resender, routed_mark());
            if automatic {
                resender.mark_automatic(1);
            }
            if paused {
                resender.disarm("recovery prepared");
            }
            resender.end_after_pilot();
            if paused {
                resender.resume();
            }
            assert_eq!(
                resender.active_resends().is_some(),
                !automatic,
                "paused {paused} automatic {automatic}"
            );
        }
    }
}

/// Review round 12 LOW1: the FLIGHT_STATE re-send also answers Ok(false)
/// when a FLIGHT_STATE row is pending, which may have been queued after the
/// pass looked. That is retried, never PB's give-up; only "no Aborted value
/// to send" (nothing pending) is.
#[test]
fn a_pending_flight_state_row_is_retried_not_pb_given_up() {
    let (gs, _id, _pump) = crate::abort_after_pilot::tests::pending_aborted_flight_state();
    assert_eq!(
        super::super::pb_send_outcome(&gs, Ok(false)),
        super::super::PbSend::Retry
    );
    assert_eq!(
        super::super::pb_send_outcome(&gs, Ok(true)),
        super::super::PbSend::Sent
    );
    let idle = Router::new(RouterConfig::new([]).with_sender("GS"));
    assert_eq!(
        super::super::pb_send_outcome(&idle, Ok(false)),
        super::super::PbSend::Nothing
    );
    assert_eq!(
        super::super::pb_send_outcome(&idle, Err(anyhow::anyhow!("refused"))),
        super::super::PbSend::Refused("refused".to_string())
    );
}

/// Row 857 / Mac L1: PB's FLIGHT_STATE refused every time is retried at
/// most once a second and given up 30 s after the first refusal; the press
/// then ends.
#[test]
fn a_pb_copy_refused_for_30_s_is_given_up() {
    crate::telemetry_schema::initialize().unwrap();
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(true));
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    // PB is first tried once settled: 6.8 s after the press (100 s).
    let o = |t| known(t, PB_MASK, 0, true, true);
    for t in (100_000..135_000).step_by(100) {
        resender.step(&gs, o(t));
    }
    assert!(
        resender.active_resends().is_some(),
        "still retried before 30 s"
    );
    for t in (135_000..140_000).step_by(100) {
        resender.step(&gs, o(t));
    }
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(false));
    assert_eq!(resender.active_resends(), None, "given up, press ended");
}

/// Review LOW: PB's time away does not count toward its refusal bound. The
/// 30 s start again with the first refusal after it is back.
#[test]
fn pb_away_restarts_its_refusal_bound() {
    crate::telemetry_schema::initialize().unwrap();
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(true));
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    // Refused from 106.8 s; away 120-125 s; refused again from ~128 s.
    for t in (100_000..165_000).step_by(100) {
        let unheard = if (120_000..125_000).contains(&t) {
            PB_MASK
        } else {
            0
        };
        resender.step(&gs, known(t, PB_MASK, unheard, true, true));
        if t == 145_000 {
            assert!(
                resender.active_resends().is_some(),
                "30 s from the first refusal before PB went away, not since its return"
            );
        }
    }
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(false));
    assert_eq!(
        resender.active_resends(),
        None,
        "given up 30 s after its return"
    );
}

/// Review LOW: a PB that keeps flapping away and back restarts every
/// refusal streak, but the press still ends: 120 s after its first refusal.
#[test]
fn a_flapping_pb_still_ends_the_press() {
    crate::telemetry_schema::initialize().unwrap();
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(true));
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    // Refused from ~106.9 s; away 5 s of every 20 s from 120 s to 245 s, so
    // no streak reaches 30 s (the last would end at ~278 s); the first
    // refusal after 226.9 s gives up.
    for t in (100_000..255_000).step_by(100) {
        let flapping = (120_000..250_000).contains(&t) && (t - 120_000) % 20_000 < 5_000;
        let unheard = if flapping { PB_MASK } else { 0 };
        resender.step(&gs, known(t, PB_MASK, unheard, true, true));
        if t == 200_000 {
            assert!(resender.active_resends().is_some(), "within 120 s");
        }
    }
    super::super::PB_REFUSE_FOR_TEST.with(|refuse| refuse.set(false));
    assert_eq!(
        resender.active_resends(),
        None,
        "ended 120 s after the first refusal"
    );
}

/// Row 857: the step path with a FLIGHT_STATE row pending. PB's copy waits
/// while it is pending, then goes exactly once when it clears (its retries
/// ran out), and never again.
#[test]
fn pb_waits_for_a_pending_flight_state_row_then_gets_one_copy() {
    const NAME: &str = "manual_abort_resend::tests::once::pb_waits_for_a_pending_flight_state_row_then_gets_one_copy";
    if !crate::abort_after_pilot::tests::in_child(NAME) {
        return;
    }
    crate::abort_after_pilot::set_ended_for_test(true);
    let (gs, first, pump) = crate::abort_after_pilot::tests::pending_aborted_flight_state();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let id = || gs.own_network_variable(ty).unwrap().packet_id();
    let pending = || {
        gs.export_reliable_pending_stats()
            .iter()
            .any(|row| row.data_type == ty)
    };
    assert!(pending(), "the row is pending");
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    let mut t = 100_000;
    // PB is ready (settled) from 6.8 s; the row is still pending then.
    while t < 108_000 {
        resender.step(&gs, known(t, PB_MASK, 0, true, true));
        t += 100;
    }
    assert!(pending());
    assert_eq!(id(), first, "nothing sent while the row is pending");
    // RF stays deaf: the row runs out of retries and clears.
    let mut cleared = false;
    for _ in 0..1_000 {
        pump(1);
        if !pending() {
            cleared = true;
            break;
        }
    }
    assert!(cleared, "the row runs out");
    let mut ids = std::collections::BTreeSet::from([first]);
    while t < 130_000 {
        resender.step(&gs, known(t, PB_MASK, 0, true, true));
        ids.insert(id());
        pump(1);
        t += 100;
    }
    assert_eq!(ids.len(), 2, "one copy once the row cleared, never again");
}

/// Mac L3: PB named by one of the press's ABORT rows that ran out is not
/// re-delivered: its one copy (the Aborted FLIGHT_STATE) stays its only one.
#[test]
fn pb_is_never_re_delivered_after_an_abort_run_out() {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    let resender = AbortResend::default();
    arm_now(&resender, routed_mark());
    resender.step(&gs, known(100_000, PB_MASK | FC, 0, true, true));
    let mut guard = resender.armed.lock().unwrap();
    let armed = guard.as_mut().expect("still armed: FC is owed");
    assert!(armed.post_pilot);
    // PB's copy was sent; an ABORT row that named PB and FC ran out.
    armed.extra_sent |= PB_MASK | FC;
    armed.ran_out |= PB_MASK | FC;
    AbortResend::note_presence(armed, &known(100_100, PB_MASK | FC, 0, true, true), 0x7f);
    assert_eq!(armed.redelivered & PB_MASK, 0, "no re-delivery for PB");
    assert_ne!(armed.extra_sent & PB_MASK, 0, "its one copy stays counted");
    assert_ne!(armed.redelivered & FC, 0, "FC is still owed once more");
}
