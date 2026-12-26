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
#[test]
fn an_abort_held_for_an_away_board_is_its_copy() {
    for pilot in [None, Some(0)] {
        let run = ground_board_run(5_000, None, 10_000, pilot, 1_000, true, true);
        assert_eq!(run.total, 1, "{pilot:?}: only the held press: {run:?}");
        assert_eq!(run.most, 0, "{pilot:?}: no further send: {run:?}");
        assert!(!run.armed, "{pilot:?}: {run:?}");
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
