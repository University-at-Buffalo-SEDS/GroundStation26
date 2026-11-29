use super::*;
/// Air turn-taking (profile turn_period_ms): two ASYNC modems transmitting
/// at once lose both packets, so the station writes in the gap after the
/// AV bay's transmission, once per AV-bay turn, and free-runs when the AV
/// bay is silent. ABORT is never held.
#[test]
fn station_writes_once_in_the_gap_after_av_bay_air() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    assert!(cap.turn_gated());
    // No AV-bay air heard yet: free-run at normal pacing (packet gap).
    assert!(cap.ready(wall, Some(1000)));
    cap.committed(wall, Some(1000), 40);
    assert!(
        !cap.packet_ready(wall, Some(1040)),
        "after the 30 ms burst the packet gap applies"
    );
    assert!(
        cap.ready(wall, Some(1100)),
        "no turn to wait for while RF is silent"
    );
    cap.committed(wall, Some(1500), 40);
    // AV-bay air last heard at 1650: held until 20 ms of quiet.
    cap.note_air_rx((wall, Some(1650)));
    assert!(
        !cap.ready(wall, Some(1660)),
        "the AV bay is still transmitting"
    );
    assert!(
        cap.ready(wall, Some(1670)),
        "its turn ended: the gap is ours"
    );
    cap.committed(wall, Some(1670), 40);
    assert!(!cap.ready(wall, Some(1800)), "one write per AV-bay turn");
    cap.note_air_rx((wall, Some(1850)));
    assert!(!cap.ready(wall, Some(1860)));
    assert!(cap.ready(wall, Some(1870)));
    cap.committed(wall, Some(1870), 40);
    assert!(!cap.ready(wall, Some(1950)));
    cap.set_turn_bypass(true);
    assert!(
        cap.ready(wall, Some(1950)),
        "ABORT is never held for a turn"
    );
    cap.set_turn_bypass(false);
    // AV bay silent for over 1 s: free-run again.
    assert!(!cap.ready(wall, Some(2800)));
    assert!(cap.ready(wall, Some(2860)));
    assert!(cap.hold_detail(wall, Some(2860)).contains("turn_open=true"));
}
#[test]
fn a_turn_write_ends_before_the_av_bay_next_turn() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    assert!(cap.ready(wall, Some(1020)));
    cap.committed(wall, Some(1020), 20);
    assert!(
        cap.packet_ready(wall, Some(1045)),
        "the turn's write continues for 15% of the period"
    );
    assert!(
        !cap.packet_ready(wall, Some(1055)),
        "and no longer: the AV bay turns every 200 ms"
    );
    // Without a turn period the profile burst applies unchanged.
    let mut plain = Capacity::new(64000, 100, 16);
    plain.committed(wall, Some(1020), 20);
    assert!(plain.packet_ready(wall, Some(1100)));
    assert!(!plain.turn_gated());
}
#[test]
fn ordinary_frames_do_not_join_an_out_of_turn_burst() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    // The AV bay is mid-turn: HEALTH (or ABORT) goes out of turn.
    cap.note_air_rx((wall, Some(1000)));
    assert!(!cap.packet_ready(wall, Some(1005)));
    cap.set_turn_bypass(true);
    assert!(cap.packet_ready(wall, Some(1005)));
    cap.committed(wall, Some(1005), 20);
    assert!(
        cap.packet_ready(wall, Some(1010)),
        "further bypassing frames may follow"
    );
    cap.set_turn_bypass(false);
    assert!(
        !cap.packet_ready(wall, Some(1010)),
        "ordinary frames wait for the gap"
    );
    // Out of turn it does not use the turn: in the gap after the AV
    // bay's air, ordinary frames still get it.
    cap.note_air_rx((wall, Some(1012)));
    assert!(
        cap.packet_ready(wall, Some(1100)),
        "the out-of-turn write left the turn unused"
    );
    // Started in the station's own gap, it is the turn's write: ordinary
    // frames join its burst (no extra air packet) and the turn is used.
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    cap.set_turn_bypass(true);
    cap.committed(wall, Some(1025), 20);
    cap.set_turn_bypass(false);
    assert!(
        cap.packet_ready(wall, Some(1030)),
        "ordinary frames ride the in-turn HEALTH"
    );
    assert!(
        !cap.packet_ready(wall, Some(1100)),
        "one write per AV-bay turn"
    );
    // While the AV bay is silent the station free-runs at normal pacing.
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.set_turn_bypass(true);
    cap.committed(wall, Some(5000), 20);
    cap.set_turn_bypass(false);
    assert!(cap.packet_ready(wall, Some(5100)));
    cap.committed(wall, Some(5100), 20);
    assert!(
        cap.packet_ready(wall, Some(5200)),
        "normal pacing: ready after the packet gap"
    );
}
/// Bench check R2-confirm: the station sent 6.95 air packets/s against about
/// 5 (one write per AV-bay turn). HEALTH, mesh control written alone in
/// the station's own gap, went out of turn, so the turn's frames could not
/// join it and left 13-16 ms later as a second air packet (HEALTH alone
/// 1.99/s). Started in the station's own gap, the turn's frames join its
/// burst, and the first that joins spends the turn; alone it leaves the
/// gap to the turn's write as before. Mid-turn it stays out of turn.
#[test]
fn ordinary_frames_join_a_health_started_in_the_station_own_gap() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    cap.set_turn_control_only(true);
    cap.committed(wall, Some(1005), 20);
    cap.set_turn_control_only(false);
    assert!(
        !cap.packet_ready(wall, Some(1010)),
        "ordinary frames do not join a mid-turn HEALTH"
    );
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    assert!(cap.ready(wall, Some(1040)), "the gap is the station's");
    cap.set_turn_control_only(true);
    cap.committed(wall, Some(1040), 20);
    cap.set_turn_control_only(false);
    assert!(
        cap.packet_ready(wall, Some(1045)),
        "ordinary frames ride the in-turn HEALTH"
    );
    assert!(
        cap.packet_ready(wall, Some(1150)),
        "alone, HEALTH does not spend the turn: a later frame still gets the gap"
    );
    // A frame that joins it: one air packet, and the turn is used.
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    cap.set_turn_control_only(true);
    cap.committed(wall, Some(1040), 20);
    cap.set_turn_control_only(false);
    assert!(cap.packet_ready(wall, Some(1045)));
    cap.committed(wall, Some(1045), 40);
    assert!(
        !cap.packet_ready(wall, Some(1150)),
        "one write per AV-bay turn"
    );
}
/// A standby RRLS's own frames (observe refresh, discovery) wait for
/// 20 ms of quiet air, at most 200 ms; ABORT and relayed frames never wait.
#[test]
fn a_standby_rrls_sends_its_own_frames_in_quiet_air_within_a_bound() {
    let wall = Instant::now();
    let standby = || {
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.set_turn_standby(true);
        cap
    };
    let ask = |cap: &mut Capacity, at: u64, own: bool| {
        cap.set_turn_sense(own, wall, Some(at));
        cap.packet_ready(wall, Some(at))
    };
    // Silent: at once.
    let mut cap = standby();
    assert!(ask(&mut cap, 1000, true), "no air heard: send");
    // Chatty (GS or RF bytes every 5 ms): held, then sent at the bound.
    let mut cap = standby();
    let mut sent = None;
    for at in (1000..1400).step_by(5) {
        cap.note_air_rx((wall, Some(at)));
        if ask(&mut cap, at, true) {
            sent = Some(at);
            break;
        }
    }
    assert_eq!(
        sent,
        Some(1200),
        "own frame waits at most 200 ms on busy air"
    );
    // Air stops: sent 20 ms after the last byte.
    let mut cap = standby();
    cap.note_air_rx((wall, Some(1000)));
    assert!(!ask(&mut cap, 1010, true));
    assert!(ask(&mut cap, 1020, true), "20 ms of quiet air");
    // ABORT and relayed frames never wait in standby.
    let mut cap = standby();
    cap.note_air_rx((wall, Some(1000)));
    cap.set_turn_bypass(true);
    assert!(ask(&mut cap, 1001, true), "ABORT is never held");
    cap.set_turn_bypass(false);
    assert!(
        ask(&mut cap, 1001, false),
        "relayed frames keep the RRLS pacing"
    );
    // Takeover: full turn rules, not the bounded wait.
    let mut cap = standby();
    cap.set_turn_standby(false);
    for at in (1000..1400).step_by(5) {
        cap.note_air_rx((wall, Some(at)));
        assert!(
            !ask(&mut cap, at, true),
            "in takeover the AV bay's gap is awaited at {at}"
        );
    }
}
/// One RF burst can reach the station as several modem packets with
/// output gaps up to 28 ms (faithful fullnet, S6 = 10 ms): the shipped
/// profile's quiet time is three serial breaks, so the station does not
/// open its turn inside RF's.
#[test]
fn the_quiet_time_spans_the_modem_packet_gaps_inside_one_burst() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16)
        .with_turn_period(200)
        .with_turn_quiet_from_serial_break(10);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    assert!(
        !cap.packet_ready(wall, Some(1028)),
        "a 28 ms gap inside RF's burst"
    );
    assert!(cap.packet_ready(wall, Some(1030)));
    // Never under the 20 ms default, and bounded.
    let short = Capacity::new(64000, 100, 16)
        .with_turn_period(200)
        .with_turn_quiet_from_serial_break(2);
    let long = Capacity::new(64000, 100, 16)
        .with_turn_period(200)
        .with_turn_quiet_from_serial_break(500);
    assert_eq!(short.turn.as_ref().unwrap().quiet_ms, 20);
    assert_eq!(long.turn.as_ref().unwrap().quiet_ms, 100);
}
/// A turn carries the station's queued frames together: per-frame
/// airtime debt from the first frame must not end the turn (the fullnet
/// station sent one frame per turn and starved heartbeats and time sync).
/// Free-running, normal pacing applies again.
#[test]
fn a_turn_carries_several_frames_despite_pacing_debt() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    assert!(cap.ready(wall, Some(1025)));
    cap.committed(wall, Some(1025), 200);
    assert!(cap.ready(wall, Some(1030)), "the turn's burst continues");
    cap.committed(wall, Some(1030), 100);
    assert!(
        !cap.ready(wall, Some(1060)),
        "after the burst: the next AV-bay turn"
    );
    // Silent AV bay: free-run with the pacing debt.
    let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
    cap.enable_turn_gate();
    assert!(cap.ready(wall, Some(5000)));
    cap.committed(wall, Some(5000), 200);
    assert!(!cap.ready(wall, Some(5005)), "free-running, pacing applies");
}
/// With a full ordinary backlog, an ABORT, then the Abort-confirm query
/// and the heartbeat all leave in the station's next turn.
#[test]
fn abort_query_and_heartbeat_leave_within_one_turn() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
    cap.enable_turn_gate();
    // Busy: ordinary frames have been filling every turn.
    cap.note_air_rx((wall, Some(800)));
    cap.committed(wall, Some(820), 300);
    // The AV bay's next turn ends at 1000; ABORT arrives mid-turn and goes
    // at once, out of turn.
    cap.note_air_rx((wall, Some(990)));
    cap.set_turn_bypass(true);
    assert!(cap.ready(wall, Some(995)), "ABORT is never held");
    cap.committed(wall, Some(995), 40);
    cap.set_turn_bypass(false);
    // The station's gap: the query and the heartbeat share one burst.
    cap.note_air_rx((wall, Some(1000)));
    let mut sent = Vec::new();
    for (at, bytes) in [(1020u64, 60usize), (1024, 30)] {
        let mut t = at.max(sent.last().copied().unwrap_or(0));
        while !cap.ready(wall, Some(t)) {
            t += 1;
            assert!(t < 1200, "frame of {bytes} B held past the turn");
        }
        cap.committed(wall, Some(t), bytes);
        sent.push(t);
    }
    // After the ABORT's own packet gap, both in the same burst, well
    // before the AV bay's next turn at 1200.
    assert!(
        sent[1] - sent[0] < 30 && sent[1] < 1100,
        "both inside one turn's burst: {sent:?}"
    );
}
/// While the primary relies on an RRLS relay, the RRLS forwards RF's
/// burst in the station's gap; the station free-runs at normal pacing
/// instead of writing into that gap. The gate returns with the direct path.
#[test]
fn a_relaying_primary_free_runs() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    assert!(
        !cap.packet_ready(wall, Some(1005)),
        "direct: the AV bay's turn"
    );
    cap.set_turn_relaying(true);
    assert!(cap.packet_ready(wall, Some(1005)), "relaying: free-run");
    cap.committed(wall, Some(1005), 40);
    assert!(!cap.ready(wall, Some(1010)), "with normal pacing");
    cap.set_turn_relaying(false);
    cap.note_air_rx((wall, Some(1300)));
    assert!(
        !cap.packet_ready(wall, Some(1305)),
        "direct path back: turns again"
    );
}
#[test]
fn the_gate_re_engages_at_the_first_av_bay_air_after_a_silence() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
    cap.enable_turn_gate();
    cap.note_air_rx((wall, Some(1000)));
    cap.committed(wall, Some(1030), 20);
    // Silent for over 1 s: free-run at normal pacing.
    for at in [2100, 2200, 2300] {
        assert!(cap.packet_ready(wall, Some(at)), "free-run at {at}");
        cap.committed(wall, Some(at), 20);
    }
    // The first AV-bay byte: wait for its gap again, one write per turn.
    cap.note_air_rx((wall, Some(2390)));
    assert!(
        !cap.packet_ready(wall, Some(2400)),
        "the AV bay is back: its turn first"
    );
    assert!(cap.packet_ready(wall, Some(2410)));
    cap.committed(wall, Some(2410), 20);
    assert!(
        !cap.packet_ready(wall, Some(2500)),
        "one write per AV-bay turn again"
    );
}
#[test]
fn the_declared_turn_cadence_is_part_of_the_recovery_tuple() {
    use crate::rrls::budget_negotiation::Profile;
    let mut cap = Capacity::new(30_000, 100, 16).with_turn_period(200);
    cap.packet_burst_ms = 250;
    cap.packet_gap_ms = 15;
    let tuple = Profile {
        baud: 115_200,
        usable_bps: 30_000,
        rf_share: 100,
        overhead: 16,
        burst_ms: 250,
        gap_ms: 15,
        flags: Profile::TURN_CADENCE,
    };
    assert!(cap.recovery_profile_matches(tuple));
    assert!(!cap.recovery_profile_matches(Profile { flags: 0, ..tuple }));
    let plain = Capacity { turn: None, ..cap };
    assert!(plain.recovery_profile_matches(Profile { flags: 0, ..tuple }));
    assert!(!plain.recovery_profile_matches(tuple));
}
#[test]
fn replayed_commands_wait_for_the_real_quiet_boundary_before_ordinary_service() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 35, 16);
    cap.committed_command_batch(wall, Some(35088), [55, 61], 116);
    assert!(cap.close_command_batch(wall, Some(35088), [11, 12]));
    cap.committed(wall, Some(35210), 47);
    cap.committed(wall, Some(35233), 59);
    cap.committed(wall, Some(35294), 150);
    cap.drained_virtual(35307021);
    assert!(
        cap.ready_for(wall, Some(35344), true),
        "the fresh interactive loan remains available"
    );
    assert!(
        !cap.ready_for_command(wall, Some(35344), 11, 55, true),
        "a replay must not glue retries to the current ordinary packet"
    );
    assert!(
        !cap.ready_for_command(wall, Some(35360), 11, 55, true),
        "funded airtime alone does not prove modem idle"
    );
    assert!(cap.ready_for_command(wall, Some(35363), 11, 55, true));
    assert!(
        cap.ready_for_command(wall, Some(35344), 13, 55, true),
        "new command admission is unchanged"
    );
    assert!(
        cap.ready_for_receipt(wall, Some(35344), 11, 63),
        "a returning owner receipt retains its independent permit"
    );
    cap.committed_command(wall, Some(35363), (11, 55), true, 55, true);
    cap.drained_virtual(35367775);
    assert!(
        !cap.ready_for_command(wall, Some(35390), 12, 61, true),
        "a second replay cannot extend that new physical packet either"
    );
}

#[test]
fn single_command_tail_keeps_the_unused_legacy_loan_after_the_quiet_gap() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 15, 16);
    cap.committed(wall, Some(1000), 21);
    cap.drained_virtual(1_001_824);
    assert!(cap.ready_for_command(wall, Some(1002), 1, 55, true));
    cap.committed_command(wall, Some(1002), (1, 55), true, 55, true);
    cap.drained_virtual(1_006_775);
    assert!(cap.close_packet_batch_for_contract(wall, Some(1002), Some((1, false))));
    cap.allow_single_command_tail(1, 55);
    assert!(cap.ready_for_command(wall, Some(1008), 2, 55, true));
    assert!(!cap.ready_for_command(wall, Some(1036), 2, 55, true));
    assert!(
        cap.ready_for_command(wall, Some(1063), 2, 55, true),
        "an unused short window must retain the original post-gap loan"
    );
    let boundary = cap.last_forced_boundary;
    assert!(cap.committed_command(wall, Some(1008), (2, 55), true, 55, true));
    assert_eq!(cap.last_forced_boundary, boundary);
    assert!(!cap.ready_for_command(wall, Some(1014), 3, 55, true));
}

#[test]
fn receipt_tail_preserves_debt_slot_and_command_identity() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 15, 16);
    cap.committed(wall, Some(1000), 62);
    cap.drained_virtual(1_005_400);
    assert!(cap.close_packet_batch_for_contract(wall, Some(1000), Some((10, true))));
    cap.allow_single_receipt_tail(10, 62);
    let debt = cap.next;
    assert!(cap.ready_for_receipt(wall, Some(1006), 11, 62));
    assert!(!cap.ready_for_command(wall, Some(1006), 11, 55, true));
    // Different owners may acknowledge the same logical packet. Joining
    // this one existing packet gives duplicates no additional close credit.
    assert!(cap.ready_for_receipt(wall, Some(1006), 10, 62));
    assert!(!cap.ready_for_receipt(wall, Some(1006), 11, 131));
    assert!(!cap.ready_for_receipt(wall, Some(1033), 11, 62));
    assert!(!cap.committed_receipt(wall, Some(1006), 11, 62, 0, false));
    assert!(cap.ready_for_receipt(wall, Some(1006), 11, 62));
    assert!(cap.committed_receipt(wall, Some(1006), 11, 62, 1, false));
    assert!(!cap.ready_for_receipt(wall, Some(1007), 12, 62));
    assert!(cap.next.unwrap().1.unwrap() >= debt.unwrap().1.unwrap());
}

#[test]
fn paired_receipt_and_command_share_one_existing_permit_with_distinct_dedup_bits() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    assert!(cap.close_packet_batch_for_contract(wall, Some(0), Some((1, false))));
    assert_eq!(
        cap.close_control_batch(wall, Some(60), [(1, false), (1, true)]),
        (true, true)
    );
    assert_eq!(cap.last_forced_boundary.unwrap().1, Some(60));
    assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(60));
    assert_eq!(
        cap.close_control_batch(wall, Some(100), [(2, true), (3, true)]),
        (false, false)
    );
    assert_eq!(
        cap.close_control_batch(wall, Some(216), [(1, false), (1, true)]),
        (false, false)
    );
    assert_eq!(
        cap.close_control_batch(wall, Some(216), [(2, true), (3, true)]),
        (true, true)
    );
    assert_eq!(
        cap.close_control_batch(wall, Some(400), [(2, true), (3, true)]),
        (false, false)
    );
}

#[test]
fn diagnostic_packet_deadline_snapshot_keeps_exact_admission_state() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    assert_eq!(cap.next_packet_virtual_ms(), None);
    cap.committed(wall, Some(30080), 55);
    cap.drained_virtual(30_084_775);
    assert!(cap.close_packet_batch_for_contract(wall, Some(30080), Some((1, false))));
    assert_eq!(cap.next_packet_virtual_ms(), Some(30140));
    assert_eq!(cap.next_packet_virtual_ms(), Some(30140));
    assert!(!cap.ready(wall, Some(30139)));
    assert!(cap.ready(wall, Some(30140)));
    let mut physical = Capacity::new(64_000, 35, 16);
    physical.committed(wall, None, 55);
    assert_eq!(physical.next_packet_virtual_ms(), None);
}

#[test]
fn already_queued_command_pair_uses_one_fully_charged_loan_and_one_close() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 15, 16);
    cap.committed(wall, Some(30000), 21);
    cap.drained_virtual(30_001_823);
    assert!(cap.ready_for(wall, Some(30001), true));
    cap.committed_command_batch(wall, Some(30001), [55, 61], 116);
    cap.drained_virtual(30_011_893);
    assert!(cap.close_command_batch(wall, Some(30001), [1, 2]));
    assert_eq!(cap.next.unwrap().1, Some(30156));
    assert!(cap.early_frame_outstanding);
    assert!(!cap.ready_for(wall, Some(30061), true));
    assert!(!cap.ready(wall, Some(30155)));
    assert!(cap.ready(wall, Some(30156)));
    assert!(!cap.close_packet_batch_for_contract(wall, Some(30200), Some((1, false))));
    assert!(!cap.close_packet_batch_for_contract(wall, Some(30200), Some((2, false))));
    assert!(
        cap.close_packet_batch_for_contract(wall, Some(30200), Some((2, true))),
        "receipt has independent first-return protection"
    );
}

#[test]
fn partial_command_batch_keeps_per_frame_air_charges_without_rebating_overhead() {
    let wall = Instant::now();
    for accepted in [1, 54, 55, 56, 115, 116] {
        let mut batch = Capacity::new(64_000, 15, 16);
        batch.committed_command_batch(wall, Some(0), [55, 61], accepted);
        let mut original = Capacity::new(64_000, 15, 16);
        original.committed(wall, Some(0), accepted.min(55));
        if accepted > 55 {
            original.committed(wall, Some(0), accepted - 55);
        }
        assert_eq!(
            batch.next.unwrap().1,
            original.next.unwrap().1,
            "accepted={accepted}"
        );
    }
}
#[test]
fn three_command_prefixes_charge_each_frame_and_share_only_one_close() {
    let wall = Instant::now();
    for accepted in [1, 62, 63, 64, 117, 118, 119, 172, 173] {
        let mut batch = Capacity::new(64_000, 15, 16);
        batch.committed_command_batch(wall, Some(0), [63, 55, 55], accepted);
        let mut reference = Capacity::new(64_000, 15, 16);
        let mut remaining = accepted;
        for length in [63, 55, 55] {
            let prefix = remaining.min(length);
            if prefix > 0 {
                reference.committed(wall, Some(0), prefix);
            }
            remaining -= prefix;
        }
        assert_eq!(
            batch.next.unwrap().1,
            reference.next.unwrap().1,
            "accepted={accepted}"
        );
    }
    let mut cap = Capacity::new(64_000, 15, 16);
    cap.committed(wall, Some(30_000), 21);
    cap.committed_command_batch(wall, Some(30_001), [63, 55, 55], 173);
    assert!(cap.early_frame_outstanding);
    assert!(cap.close_command_batch(wall, Some(30_001), [1, 2, 3]));
    for id in [1, 2, 3] {
        assert!(!cap.close_packet_batch_for_contract(wall, Some(30_200), Some((id, false))));
    }
    assert!(!cap.ready_for(wall, Some(30_060), true));
}

#[test]
fn accumulated_uart_stop_preserves_quiet_after_captured_75_and_55_byte_close() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    let mut wire = super::super::virtual_uart::WireDrain::default();
    for bytes in [75, 55] {
        assert!(wire.ready(9080));
        assert!(cap.ready_for(wall, Some(9080), bytes == 55));
        wire.committed(9080, bytes, 115_200);
        cap.committed(wall, Some(9080), bytes);
        cap.drained_virtual(wire.stop_us());
    }
    assert!(cap.close_packet_batch_for_contract(wall, Some(9080), Some((1, false))));
    assert_eq!(wire.stop_us(), 9_091_286);
    assert!(
        !cap.ready(wall, Some(9140)),
        "48.714ms silence would merge the command with the next modem packet"
    );
    assert!(!cap.ready(wall, Some(9146)));
    assert!(cap.ready(wall, Some(9147)));
    assert!(9_147_000 - wire.stop_us() >= 55_000);
}

#[test]
fn several_queued_uart_frames_anchor_the_final_stop_without_idle_credit() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 100, 16);
    let mut wire = super::super::virtual_uart::WireDrain::default();
    for bytes in [50, 50, 55] {
        assert!(wire.ready(9080), "bounded10ms lookahead remains available");
        wire.committed(9080, bytes, 115_200);
        cap.committed(wall, Some(9080), bytes);
        cap.drained_virtual(wire.stop_us());
    }
    assert!(wire.stop_us() > 9_093_000);
    cap.close_packet_batch(wall, Some(9080));
    assert!(!cap.ready(wall, Some(9148)));
    assert!(cap.ready(wall, Some(9149)));
    wire.committed(60_000, 55, 115_200);
    cap.committed(wall, Some(60_000), 55);
    cap.drained_virtual(wire.stop_us());
    cap.close_packet_batch(wall, Some(60_000));
    assert!(!cap.ready(wall, Some(60_059)));
    assert!(
        cap.ready(wall, Some(60_060)),
        "idle time carries no queued wire debt"
    );
}

#[test]
fn accumulated_uart_quiet_is_rounded_up_and_never_rewinds_or_forgives_debt() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 1, 16);
    cap.committed(wall, Some(100), 55);
    let debt = cap.next;
    cap.drained_virtual(120_001);
    cap.drained_virtual(110_000);
    assert_eq!(cap.next_packet.unwrap().1, Some(176));
    assert_eq!(cap.next, debt);
    assert!(
        !cap.ready(wall, Some(176)),
        "quiet does not forgive airtime debt"
    );
    let mut physical = Capacity::new(64_000, 35, 16);
    physical.committed(wall, None, 55);
    let before = physical.next_packet;
    physical.drained_virtual(1_000_000);
    assert_eq!(
        physical.next_packet, before,
        "physical tcdrain remains authoritative"
    );
}

#[test]
fn logical_command_and_receipt_each_promote_once_while_retries_keep_batching() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    cap.committed(wall, Some(30120), 55);
    cap.close_packet_batch_for_contract(wall, Some(30120), Some((11, false)));
    let first = cap.last_forced_boundary;
    for now in [30420, 30690] {
        cap.committed(wall, Some(now), 55);
        cap.close_packet_batch_for_contract(wall, Some(now), Some((11, false)));
        assert_eq!(
            cap.last_forced_boundary, first,
            "retry retains normal batching"
        );
    }
    cap.committed(wall, Some(30750), 62);
    cap.close_packet_batch_for_contract(wall, Some(30750), Some((12, false)));
    assert_eq!(cap.last_forced_boundary.unwrap().1, Some(30750));
    cap.committed(wall, Some(30800), 63);
    cap.close_packet_batch_for_contract(wall, Some(30800), Some((11, true)));
    assert_eq!(
        cap.last_forced_boundary.unwrap().1,
        Some(30800),
        "command promotion must not consume the same contract's first receipt promotion"
    );
    let receipt = cap.last_forced_boundary;
    for now in [31370, 31660] {
        cap.committed(wall, Some(now), 63);
        cap.close_packet_batch_for_contract(wall, Some(now), Some((11, true)));
        assert_eq!(
            cap.last_forced_boundary, receipt,
            "a regenerated receipt nonce does not buy another logical promotion"
        );
    }
    assert_eq!(cap.promotion_contract_count, 2);
}

#[test]
fn four_contract_history_is_bounded_and_denied_attempts_do_not_claim_it() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    cap.close_packet_batch_for_contract(wall, Some(0), Some((0, false)));
    cap.close_packet_batch_for_contract(wall, Some(1), Some((1, false)));
    assert_eq!(cap.promotion_contract_count, 1);
    for id in 1..=4 {
        cap.close_packet_batch_for_contract(wall, Some(id * 155), Some((id, false)));
    }
    assert_eq!(cap.promotion_contract_count, 4);
    assert!(!cap.promotion_contracts.contains(&0));
    cap.close_packet_batch_for_contract(wall, Some(775), Some((0, true)));
    assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(775));
    assert_eq!(cap.promotion_contract_count, 4);
    assert!(
        std::mem::size_of::<Capacity>() <= 256,
        "promotion metadata is fixed host state, never a new frame queue"
    );
}
#[test]
fn captured_return_receipt_gets_a_boundary_after_the_uplink_command() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    cap.committed(wall, Some(9290), 62);
    cap.close_packet_batch(wall, Some(9290));
    assert!(cap.ready(wall, Some(9360)));
    cap.committed(wall, Some(9360), 63);
    cap.close_packet_batch_with_receipt(wall, Some(9360), Some(1));
    assert!(
        !cap.ready(wall, Some(9410)),
        "captured ordinary9410/retry9440 must not extend the return receipt's packet"
    );
    assert!(!cap.ready(wall, Some(9420)));
    assert!(cap.ready(wall, Some(9421)));
    cap.committed(wall, Some(9421), 42);
    cap.close_packet_batch(wall, Some(9421));
    assert!(
        cap.ready(wall, Some(9442)),
        "the receipt updates the global cooldown, so later commands keep normal batching"
    );
}

#[test]
fn receipt_overrides_are_bounded_and_preserve_ordinary_progress_and_airtime() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    let mut boundaries = Vec::new();
    let mut ordinary = 0;
    for now in 0..2000 {
        let receipt = now % 3 == 0;
        if !cap.ready_for(wall, Some(now), true) {
            continue;
        }
        cap.committed(wall, Some(now), 42);
        let before = cap.last_forced_boundary;
        if now % 5 == 0 {
            ordinary += 1;
        } else {
            cap.close_packet_batch_with_receipt(wall, Some(now), receipt.then_some(now));
        }
        if before != cap.last_forced_boundary {
            boundaries.push(now);
        }
    }
    assert!(
        ordinary >= 5,
        "ordinary frames must continue to make progress"
    );
    for start in &boundaries {
        assert!(
            boundaries
                .iter()
                .filter(|at| **at >= *start && **at < *start + 155)
                .count()
                <= 2,
            "at most a command and a receipt boundary per rolling155ms: {boundaries:?}"
        );
    }
    let mut low = Capacity::new(64_000, 1, 16);
    low.committed(wall, Some(0), 42);
    low.close_packet_batch_with_receipt(wall, Some(0), Some(1));
    assert!(!low.ready_for(wall, Some(569), true));
    assert!(low.ready_for(wall, Some(570), true));
    low.committed(wall, Some(570), 42);
    low.close_packet_batch_with_receipt(wall, Some(570), Some(2));
    assert!(!low.ready_for(wall, Some(1295), true));
    assert!(
        low.ready(wall, Some(1450)),
        "receipt closing cannot forgive an unpaid loan"
    );
}

#[test]
fn receipt_cooldown_survives_virtual_wall_and_backward_clock_changes() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    cap.committed(wall, Some(0), 42);
    cap.close_packet_batch(wall, Some(0));
    cap.committed(wall + Duration::from_millis(62), Some(62), 42);
    cap.close_packet_batch_with_receipt(wall + Duration::from_millis(62), Some(62), Some(1));
    let receipt = cap.last_receipt_boundary;
    cap.close_packet_batch_with_receipt(wall + Duration::from_millis(120), None, Some(1));
    assert_eq!(cap.last_receipt_boundary, receipt);
    cap.close_packet_batch(wall + Duration::from_millis(220), None);
    cap.close_packet_batch_with_receipt(wall + Duration::from_millis(230), Some(230), Some(2));
    assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(230));
    let receipt = cap.last_receipt_boundary;
    cap.close_packet_batch_with_receipt(wall + Duration::from_millis(240), Some(200), Some(3));
    assert_eq!(
        cap.last_receipt_boundary, receipt,
        "backward time cannot create new credit"
    );
}
#[test]
fn critical_head_can_borrow_one_bounded_lead_but_must_repay_all_airtime() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 15, 16);
    cap.committed(wall, Some(8990), 204); //192-byteSDT +8RR +4UART =>184ms debt.
    assert!(!cap.ready_for(wall + Duration::from_millis(10), Some(9000), true));
    assert!(!cap.ready_for(wall + Duration::from_millis(28), Some(9018), true));
    assert!(
        cap.ready_for(wall + Duration::from_millis(29), Some(9019), true),
        "critical head may take155ms finite lead instead of waiting behind the184ms bulk debt"
    );
    assert!(!cap.ready_for(wall + Duration::from_millis(29), Some(9019), false));
    cap.committed(wall + Duration::from_millis(29), Some(9019), 42);
    cap.close_packet_batch(wall + Duration::from_millis(29), Some(9019));
    assert!(
        !cap.ready_for(wall + Duration::from_millis(80), Some(9070), true),
        "second early frame is refused until the entire loan is repaid"
    );
    assert!(!cap.ready_for(wall + Duration::from_millis(232), Some(9222), true));
    assert!(!cap.ready(wall + Duration::from_millis(232), None));
    assert!(cap.ready(wall + Duration::from_millis(233), None));
    assert!(
        cap.ready(wall, Some(9223)),
        "184+49ms airtime is paid, not overwritten by the early send"
    );
}
#[test]
fn critical_loan_respects_low_share_wire_quiet_and_clock_changes() {
    let wall = Instant::now();
    let mut low = Capacity::new(64_000, 1, 16);
    low.committed(wall, Some(0), 42); //725ms debt, not an immediate critical credit.
    assert!(!low.ready_for(wall, Some(569), true));
    assert!(low.ready_for(wall, Some(570), true));
    low.committed(wall + Duration::from_millis(570), Some(570), 42);
    assert!(!low.ready_for(wall, Some(1295), true));
    assert!(low.ready(wall, Some(1450)));

    let mut quiet = Capacity::new(64_000, 15, 16);
    quiet.packet_burst_ms = 0;
    quiet.committed(wall, Some(0), 42);
    assert!(!quiet.ready_for(wall, Some(58), true));
    assert!(quiet.ready_for(wall, Some(59), true));
    quiet.drained(wall + Duration::from_millis(100));
    assert!(!quiet.ready_for(wall + Duration::from_millis(154), None, true));
    assert!(quiet.ready_for(wall + Duration::from_millis(155), None, true));

    let mut mixed = Capacity::new(64_000, 15, 16);
    mixed.committed(wall, None, 204);
    assert!(mixed.ready_for(wall + Duration::from_millis(29), Some(9000), true));
    mixed.committed(wall + Duration::from_millis(29), Some(9000), 42);
    assert!(!mixed.ready(wall + Duration::from_millis(232), None));
    assert!(mixed.ready(wall + Duration::from_millis(233), None));
    assert!(!mixed.ready(wall, Some(9203)));
    assert!(
        mixed.ready(wall, Some(9204)),
        "translate remaining155ms wall debt before adding49ms new airtime"
    );
}

#[test]
fn interactive_completion_ends_only_this_batch_without_forgiving_airtime_debt() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 35, 16);
    for now in [0, 21, 42, 63] {
        assert!(cap.ready(wall, Some(now)));
        cap.committed(wall, Some(now), 42);
    }
    cap.close_packet_batch(wall, Some(63));
    assert!(
        !cap.ready(wall, Some(84)),
        "later bulk must leave the critical frame's stopbit +55ms quiet gap"
    );
    assert!(!cap.ready(wall, Some(121)));
    assert!(cap.ready(wall, Some(122)));
    cap.committed(wall, Some(122), 42);
    cap.close_packet_batch(wall, Some(122));
    assert!(
        cap.ready(wall, Some(143)),
        "ordinary traffic resumes unchanged100ms batches"
    );
    cap.committed(wall, Some(143), 42);
    cap.close_packet_batch(wall, Some(143));
    assert!(cap.ready(wall, Some(218)));
    cap.committed(wall, Some(218), 42);
    cap.close_packet_batch(wall, Some(218));
    assert!(
        !cap.ready(wall, Some(239)),
        "a new normal155ms cycle can promote its next critical completion"
    );
    assert!(cap.ready(wall, Some(277)));
    let mut low_share = Capacity::new(64_000, 1, 16);
    low_share.committed(wall, Some(0), 42);
    low_share.close_packet_batch(wall, Some(0));
    assert!(
        !low_share.ready(wall, Some(724)),
        "closing a batch cannot release existing airtime debt"
    );
    assert!(low_share.ready(wall, Some(725)));
}
#[test]
fn bounded_batches_keep_small_frame_throughput_without_starving_packet_flush() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 15, 16);
    for now in [0, 49, 98] {
        assert!(cap.ready(wall, Some(now)));
        cap.committed(wall, Some(now), 42);
    }
    // The airtime deadline alone is 147ms. The batch must now leave enough
    // silence for the last frame to finish and the modem to flush.
    assert!(!cap.ready(wall, Some(147)));
    assert!(!cap.ready(wall, Some(156)));
    assert!(cap.ready(wall, Some(157)));
    cap.committed(wall, Some(157), 42);
    assert!(cap.ready(wall, Some(206)));
    cap.committed(wall, Some(206), 42);
    assert!(!cap.ready(wall + Duration::from_secs(60), Some(206)));
}

#[test]
fn short_frames_leave_a_real_packet_boundary_after_uart_completion() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 15, 16);
    cap.packet_burst_ms = 0; // Exercise the boundary itself without batching.
    cap.committed(wall, Some(0), 42);
    // The old 49ms capacity-only interval never left 50ms of UART silence.
    assert!(!cap.ready(wall, Some(58)));
    assert!(cap.ready(wall, Some(59)));
    cap.drained(wall + Duration::from_millis(100));
    assert!(!cap.ready(wall + Duration::from_millis(154), None));
    assert!(cap.ready(wall + Duration::from_millis(155), None));
    // Host scheduling cannot move a virtual-time packet boundary.
    assert!(cap.ready(wall, Some(59)));
    cap.uart_baud = 9_600;
    cap.committed(wall, Some(1_000), 42);
    assert!(!cap.ready(wall, Some(1_098)));
    assert!(cap.ready(wall, Some(1_099)));
}

#[test]
fn changing_air_share_cannot_shorten_the_serial_idle_boundary() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64_000, 40, 16);
    cap.packet_burst_ms = 0;
    cap.committed(wall, Some(0), 42);
    cap.apply_recovery_share(Some(15), wall, Some(10));
    cap.apply_recovery_share(Some(35), wall, Some(20));
    assert!(!cap.ready(wall, Some(58)));
    assert!(cap.ready(wall, Some(59)));
}

#[test]
fn active_relay_budget_changes_preserve_existing_debt_and_healthy_defaults() {
    let wall = Instant::now();
    let mut physical = Capacity::new(64_000, 25, 16);
    physical.committed(wall, None, 196);
    physical.apply_recovery_share(Some(15), wall + Duration::from_millis(10), None);
    assert!(!physical.ready(wall + Duration::from_millis(169), None));
    assert!(physical.ready(wall + Duration::from_millis(170), None));
    let mut primary = Capacity::new(64_000, 25, 16);
    primary.committed(wall, Some(0), 196);
    primary.apply_recovery_share(Some(15), wall + Duration::from_millis(10), Some(10));
    assert_eq!(primary.share_percent, 15);
    assert!(!primary.ready(wall + Duration::from_secs(60), Some(169)));
    assert!(primary.ready(wall, Some(170)));
    primary.apply_recovery_share(Some(35), wall + Duration::from_millis(20), Some(20));
    assert!(
        !primary.ready(wall, Some(169)),
        "an increase cannot erase a pending reservation"
    );
    primary.committed(wall, Some(170), 196);
    assert!(!primary.ready(wall, Some(245)));
    assert!(primary.ready(wall, Some(246)));
    primary.apply_recovery_share(None, wall, Some(200));
    assert_eq!(primary.share_percent, 25);
    assert!(!primary.ready(wall, Some(264)));
    assert!(primary.ready(wall, Some(265)));
    primary.apply_recovery_share(Some(35), wall, Some(10_000));
    primary.committed(wall, Some(10_000), 196);
    assert!(
        !primary.ready(wall, Some(10_075)),
        "idle accrues no offload burst"
    );
}

#[test]
fn valid_explicit_user_share_remains_authoritative() {
    let wall = Instant::now();
    let mut configured = Capacity::new(64_000, 19, 16);
    configured.fixed_share = true;
    for requested in [Some(15), Some(35), None] {
        configured.apply_recovery_share(requested, wall, Some(0));
        assert_eq!(configured.share_percent, 19);
    }
    let mut ordinary = Capacity::new(64_000, 40, 16);
    ordinary.apply_recovery_share(None, wall, Some(0));
    assert_eq!(
        ordinary.share_percent, 40,
        "non-recovery healthy behavior is unchanged"
    );
}

#[test]
fn frozen_virtual_time_and_idle_never_earn_extra_uart_burst_credit() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 40, 16);
    assert!(cap.ready(wall, Some(0)));
    cap.committed(wall, Some(0), 196);
    assert!(!cap.ready(wall + Duration::from_secs(60), Some(66)));
    assert!(cap.ready(wall, Some(67)));
    cap.committed(wall, Some(10000), 196);
    assert!(!cap.ready(wall, Some(10000)));
    assert!(!cap.ready(wall, Some(10066)));
    assert!(cap.ready(wall, Some(10067)));
}
#[test]
fn uart_only_floods_finite_modem_but_capacity_keeps_command_in_host_queue() {
    let wall = Instant::now();
    let mut cap = Capacity::new(64000, 40, 16);
    // Shared-air receiver consumes2.8KiB/s of this sender's stream after
    // contention/overhead. UART-only115200 admission outruns that capacity.
    fn simulate(mut cap: Option<&mut Capacity>, wall: Instant) -> (usize, u64) {
        let mut modem = std::collections::VecDeque::<(u64, bool)>::new();
        let mut bulk = 1000usize;
        let mut command_pending = false;
        let mut command_sent = false;
        let mut peak = 0;
        let mut received = None;
        let mut uart_ready = 0;
        let mut air_ready = 0;
        for now in 0..2000u64 {
            if now == 500 {
                command_pending = true;
            }
            if modem.front().is_some() && now >= air_ready {
                let (_, command) = modem.pop_front().unwrap();
                air_ready = now + 70;
                if command && received.is_none() {
                    received = Some(now);
                }
            }
            let ready = cap.as_ref().is_none_or(|c| c.ready(wall, Some(now)));
            if now >= uart_ready && ready && (bulk > 0 || command_pending) {
                let command = command_pending && !command_sent;
                modem.push_back((now, command));
                if command {
                    command_pending = false;
                    command_sent = true;
                } else {
                    bulk -= 1;
                }
                uart_ready = now + 18;
                if let Some(cap) = cap.as_mut() {
                    cap.committed(wall, Some(now), 196);
                }
                peak = peak.max(modem.len() * 196);
            }
        }
        (peak, received.unwrap_or(2000).saturating_sub(500))
    }
    let flood = simulate(None, wall);
    let bounded = simulate(Some(&mut cap), wall);
    assert!(
        flood.0 > 4096 && flood.1 > 500,
        "negative control must reproduce modem backlog: {flood:?}"
    );
    assert!(
        bounded.0 <= 392 && bounded.1 <= 200,
        "keep commands before offload: {bounded:?}"
    );
}
