use super::*;
fn example() -> Observation {
    Observation {
        flags: 3,
        enabled: 5,
        slow: 1,
        fast: 4,
        valve_known: 31,
        valve_open: 10,
        valve_ages: [0, 1, 1499, 1500, 65534],
        board_ages: [1, 2, 3, UNKNOWN],
        cpu: 4532,
        cpu_age: 5000,
        edges: 513,
        phase: 20,
        step_bits: 50.0f32.to_bits(),
        board_guard: None,
        launch_revision: None,
        safety: None,
        board_proof_policy: None,
        board_proof_test_fire: false,
        netvar: None,
        hitl_launch_reset: None,
    }
}
#[test]
fn bounded_roundtrip_and_malformed_rejection() {
    let value = example();
    let bytes = value.encode();
    assert_eq!(bytes.len(), LEN);
    const {
        assert!(LEN <= 96);
    }
    assert_eq!(Observation::decode(&bytes), Some(value));
    for len in 0..LEN {
        assert!(Observation::decode(&bytes[..len]).is_none());
    }
    for (at, bad) in [(0, 2), (1, 128), (26, 128), (27, 128), (51, 128), (52, 255)] {
        let mut badbytes = bytes.clone();
        badbytes[at] = bad;
        assert!(Observation::decode(&badbytes).is_none());
    }
}
#[test]
fn board_abort_signed_safety87_preserves_legacy_prefix_and_rejects_unknown_policy_or_timer() {
    let old = example();
    let legacy = old.encode();
    let mut value = old.clone();
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    let bytes = value.encode();
    assert_eq!(bytes.len(), 87);
    assert_eq!(&bytes[..57], &legacy);
    assert_eq!(Observation::decode(&bytes), Some(value.clone()));
    assert_eq!(legacy_observation(&bytes), legacy);
    let mut old83 = value.clone();
    old83.safety = None;
    let old83 = old83.encode();
    assert_eq!(old83.len(), 83);
    assert!(Observation::decode(&old83).unwrap().safety.is_none());
    let mut old75 = value.clone();
    old75.safety = None;
    old75.launch_revision = None;
    let old75 = old75.encode();
    assert_eq!(old75.len(), 75);
    assert!(
        Observation::decode(&old75)
            .unwrap()
            .launch_revision
            .is_none()
    );
    for length in [58, 74, 76, 82, 84, 85, 86] {
        assert!(Observation::decode(&bytes[..length]).is_none());
    }
    for (at, byte) in [(57, 3), (83, 0x80), (83, 1), (84, 7), (85, 46)] {
        let mut invalid = bytes.clone();
        invalid[at] = byte;
        assert!(
            Observation::decode(&invalid).is_none(),
            "offset{at} value{byte}"
        );
    }
    let mut invalid = bytes.clone();
    invalid[85..87].copy_from_slice(&UNKNOWN.to_le_bytes());
    assert!(Observation::decode(&invalid).is_none());
    let mut invalid = bytes.clone();
    invalid[84] = 5;
    invalid[85] = 1;
    invalid[86] = 0;
    assert!(Observation::decode(&invalid).is_none());
    let mut invalid = bytes;
    invalid.push(0);
    assert!(Observation::decode(&invalid).is_none());
}
#[test]
fn board_abort_proof_policy88_preserves_legacy_and_rejects_unknown_authority() {
    let mut value = example();
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    let old87 = value.encode();
    assert_eq!(old87.len(), 87);
    assert_eq!(
        Observation::decode(&old87).unwrap().board_proof_policy,
        None
    );
    for enabled in [false, true] {
        value.board_proof_policy = Some(enabled);
        let bytes = value.encode();
        assert_eq!(bytes.len(), 88);
        assert_eq!(&bytes[..57], &old87[..57]);
        assert_eq!(bytes[57], 5);
        assert_eq!(bytes[87], 2 | u8::from(enabled));
        assert_eq!(Observation::decode(&bytes), Some(value.clone()));
        assert_eq!(legacy_observation(&bytes), example().encode());
        for test_fire in [false, true] {
            let mut scoped = value.clone();
            scoped.board_proof_test_fire = test_fire;
            let scoped_bytes = scoped.encode();
            assert_eq!(
                scoped_bytes[87],
                2 | u8::from(enabled) | (u8::from(test_fire) << 2)
            );
            assert_eq!(Observation::decode(&scoped_bytes), Some(scoped));
        }
        for bad in [1, 4, 5, 8, 128, 255] {
            let mut invalid = bytes.clone();
            invalid[87] = bad;
            assert!(Observation::decode(&invalid).is_none());
        }
        let mut unknown = bytes.clone();
        unknown[87] = 0;
        assert_eq!(
            Observation::decode(&unknown).unwrap().board_proof_policy,
            None
        );
        let mut too_long = bytes;
        too_long.push(0);
        assert!(Observation::decode(&too_long).is_none());
    }
}
#[tokio::test]
async fn board_abort_signed_history_scope_table_and_context_revocation() {
    let state = crate::state::tests::test_app_state().await;
    let mut value = example();
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    for (enforced, test_fire, expected) in [
        (true, false, 0x7f),
        (true, true, 0x78),
        (false, false, 0),
        (false, true, 0),
    ] {
        value.board_proof_policy = Some(enforced);
        value.board_proof_test_fire = test_fire;
        assert!(accept_control_observation_with_context(
            &state,
            &value.encode(),
            0,
            [9; 16],
            23
        ));
        assert_eq!(board_state_proof_policy(&state), Some(enforced));
        assert_eq!(board_history_required_scope(&state), Some(expected));
        assert!(accept_control_observation_with_context(
            &state,
            &value.encode(),
            SOURCE_FRESH_MS + 1,
            [9; 16],
            23
        ));
        assert_eq!(board_history_required_scope(&state), None);
        assert!(accept_control_observation_with_context(
            &state,
            &value.encode(),
            0,
            [0; 16],
            23
        ));
        assert_eq!(board_history_required_scope(&state), None);
    }
    value.board_proof_policy = None;
    value.board_proof_test_fire = false;
    assert_eq!(value.encode().len(), 87);
    assert!(accept_control_observation_with_context(
        &state,
        &value.encode(),
        0,
        [9; 16],
        23
    ));
    assert_eq!(board_history_required_scope(&state), None);
    invalidate_control_observation(&state);
    assert_eq!(board_history_required_scope(&state), None);
}
#[tokio::test]
async fn board_abort_versioned_mirror_preserves_old_bytes_and_requires_later_actual_proof() {
    let state = crate::state::tests::test_app_state().await;
    let original = example();
    let legacy = original.encode();
    assert_eq!(legacy.len(), 57);
    assert!(!launch_provenance_current(&state));
    assert!(accept_control_observation(&state, &legacy, 0));
    assert!(
        !launch_provenance_current(&state),
        "old57 is unknown, not a non-Abort proof"
    );
    let mut extended = original.clone();
    extended.board_guard = Some((1 << 3, 1 << 3, 0, [UNKNOWN; 7]));
    let wire = extended.encode();
    assert_eq!(wire.len(), 75);
    assert_eq!(&wire[..57], legacy.as_slice());
    assert_eq!(Observation::decode(&wire), Some(extended.clone()));
    let mut bad = wire.clone();
    bad[58] |= 128;
    assert!(Observation::decode(&bad).is_none());
    let mut bad = wire.clone();
    bad[60] |= 1 << 3;
    assert!(
        Observation::decode(&bad).is_none(),
        "Abort and proven non-Abort cannot overlap"
    );
    assert!(accept_control_observation(&state, &wire, 0));
    assert!(crate::board_abort::blocked_message(&state).is_some());
    // An authenticated primary clear can retire a mirror-only condition.
    extended.board_guard = Some((0, 1 << 3, 1 << 3, [0; 7]));
    assert!(accept_control_observation(&state, &extended.encode(), 0));
    assert!(crate::board_abort::blocked_message(&state).is_none());
    // A separately observed local Abort needs actual later query provenance.
    state
        .board_abort
        .observe_abort(Board::ActuatorBoard, Instant::now(), 100);
    assert!(accept_control_observation(&state, &extended.encode(), 2001));
    assert!(crate::board_abort::blocked_message(&state).is_some());
    assert!(!launch_provenance_current(&state));
    assert!(accept_control_observation(&state, &legacy, 0));
    assert!(crate::board_abort::blocked_message(&state).is_some());
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    assert!(accept_control_observation(&state, &extended.encode(), 0));
    assert!(crate::board_abort::blocked_message(&state).is_none());
    assert!(
        !launch_provenance_current(&state),
        "presentation-only v2 lacks primary boot/session/revision authority"
    );
}

/// Bench 2026-11-11: the RRLS showed underglow and buzzer as "Requested:
/// unknown; Unconfirmed" while the primary showed them confirmed. The
/// RRLS cannot know the request; the primary's view now rides in the
/// observation, and an older 88-byte observation still decodes unchanged.
#[test]
fn netvar89_carries_the_primarys_request_and_confirmation() {
    use crate::network_variables::NetworkOutputView as V;
    let mut value = example();
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    value.board_proof_policy = Some(true);
    let old88 = value.encode();
    assert_eq!(old88.len(), 88);
    let byte = netvar_byte([
        V {
            requested: true,
            confirmed: Some(true),
            readback_seen: true,
        },
        V {
            requested: false,
            confirmed: None,
            readback_seen: false,
        },
    ]);
    assert_eq!(byte, 0b000_111);
    value.netvar = Some(byte);
    let bytes = value.encode();
    assert_eq!(bytes.len(), NETVAR_LEN);
    assert_eq!(&bytes[58..88], &old88[58..88]);
    assert_eq!(bytes[57], 6);
    assert_eq!(Observation::decode(&bytes), Some(value.clone()));
    assert_eq!(Observation::decode(&old88).unwrap().netvar, None);
    for bad in [0x40, 0x80, 0b010, 0b010_000] {
        let mut invalid = bytes.clone();
        invalid[88] = bad;
        assert!(Observation::decode(&invalid).is_none(), "{bad:#x}");
    }
    let mut too_long = bytes.clone();
    too_long.push(0);
    assert!(Observation::decode(&too_long).is_none());
    // A confirmation the primary has not seen is never synthesized.
    assert_eq!(
        netvar_byte(
            [V {
                requested: true,
                confirmed: None,
                readback_seen: true
            }; 2]
        ),
        0b101_101
    );
}
#[tokio::test]
async fn rrls_rows_show_the_primarys_network_variable_state() {
    let _serial = relayed_outputs::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    relayed_outputs::reset_for_test();
    let state = crate::state::tests::test_app_state().await;
    let mut value = example();
    value.enabled = u64::MAX;
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    value.board_proof_policy = Some(true);
    let row = |policy: &ActionPolicyMsg, cmd: &str| {
        let c = policy.controls.iter().find(|c| c.cmd == cmd).unwrap();
        (c.requested, c.actuated, c.network_note.clone())
    };
    // An older primary sends no network-variable byte: unknown, as before.
    assert!(accept_control_observation(&state, &value.encode(), 10));
    let policy = action_policy(&state).unwrap();
    assert_eq!(row(&policy, "ToggleAvBayUnderglow"), (None, None, None));
    // Underglow On and confirmed; buzzer Off with no network value yet.
    value.netvar = Some(0b000_111);
    assert!(accept_control_observation(&state, &value.encode(), 10));
    let policy = action_policy(&state).unwrap();
    assert_eq!(
        row(&policy, "ToggleAvBayUnderglow"),
        (Some(true), Some(true), None)
    );
    assert_eq!(
        row(&policy, "ToggleFlightBuzzer"),
        (
            Some(false),
            None,
            Some(crate::sequences::WAITING_FOR_NETWORK.to_string())
        )
    );
    // A stale observation shows no confirmation, like every other row.
    assert!(accept_control_observation(
        &state,
        &value.encode(),
        POLICY_FRESH_MS + 100
    ));
    let policy = action_policy(&state).unwrap();
    assert_eq!(row(&policy, "ToggleAvBayUnderglow"), (None, None, None));
}
fn relayed(
    ty: &str,
    endpoint: &str,
    sender: &str,
    timestamp: u64,
    payload: Vec<u8>,
) -> sedsnet::packet::Packet {
    crate::telemetry_schema::initialize().unwrap();
    sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type(ty),
        &[crate::telemetry_schema::endpoint(endpoint)],
        sender,
        timestamp,
        payload.into(),
    )
    .unwrap()
}
fn ack(sender: &str, timestamp: u64, id: u64) -> sedsnet::packet::Packet {
    sedsnet::packet::Packet::new(
        sedsnet::config::DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        sender,
        timestamp,
        id.to_le_bytes().to_vec().into(),
    )
    .unwrap()
}
/// Bench 2026-11-17 (relay mode): after an underglow toggle the RRLS kept
/// "requested Off, confirmed" for 15-20 s while the lights had changed. A
/// relaying RRLS sends no observe refresh, so the primary's view reached it
/// only with a later exchange. The write and the readback it relays now
/// update the rows as they pass, and a newer observation still wins.
#[tokio::test]
async fn a_relaying_rrls_shows_a_toggle_from_the_frames_it_relays() {
    let _serial = relayed_outputs::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    relayed_outputs::reset_for_test();
    let state = crate::state::tests::test_app_state().await;
    let mut value = example();
    value.enabled = u64::MAX;
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    value.board_proof_policy = Some(true);
    let row = |cmd: &str| {
        let policy = action_policy(&state).unwrap();
        let c = policy.controls.iter().find(|c| c.cmd == cmd).unwrap();
        (c.requested, c.actuated)
    };
    // The primary's last observation: underglow Off, confirmed.
    value.netvar = Some(0b000_110);
    assert!(accept_control_observation(&state, &value.encode(), 10));
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(false), Some(false)));
    std::thread::sleep(std::time::Duration::from_millis(2));
    let gs = crate::types::Board::GroundStation.sender_id();
    // The primary's write On crosses the relay: requested On, unconfirmed.
    let on = relayed(
        "AV_BAY_UNDERGLOW",
        "AV_BAY_UNDERGLOW_OWNER",
        gs,
        1_000,
        vec![1],
    );
    relayed_outputs::observe_packet_for_test(&on, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), None));
    // The FC's BOARD_HEALTH readback On: confirmed.
    relayed_outputs::readback_for_test(0, true, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), Some(true)));
    // Off: the owner's acknowledgement of the write is its readback.
    let off = relayed(
        "AV_BAY_UNDERGLOW",
        "AV_BAY_UNDERGLOW_OWNER",
        gs,
        2_000,
        vec![0],
    );
    relayed_outputs::observe_packet_for_test(&off, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(false), None));
    let receipt = ack("RF", 2_001, off.packet_id());
    relayed_outputs::observe_packet_for_test(&receipt, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(false), Some(false)));
    // A buzzer acknowledgement is not a readback.
    let buzz = relayed("FLIGHT_BUZZER", "FLIGHT_CONTROLLER", gs, 3_000, vec![1]);
    relayed_outputs::observe_packet_for_test(&buzz, std::time::Instant::now());
    let receipt = ack("FC", 3_001, buzz.packet_id());
    relayed_outputs::observe_packet_for_test(&receipt, std::time::Instant::now());
    assert_eq!(row("ToggleFlightBuzzer"), (Some(true), None));
    // A newer observation from the primary wins over older relayed frames.
    std::thread::sleep(std::time::Duration::from_millis(2));
    value.netvar = Some(0b000_111);
    assert!(accept_control_observation(&state, &value.encode(), 10));
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), Some(true)));
    relayed_outputs::reset_for_test();
}
/// The relayed write or its readback may be compact side-transport frames
/// the decoder skips; the primary's station-state broadcast carries its
/// own view of both rows within a second, and a newer source still wins.
#[tokio::test]
async fn an_rrls_shows_a_toggle_from_the_primarys_station_state_broadcast() {
    let _serial = relayed_outputs::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    relayed_outputs::reset_for_test();
    let state = crate::state::tests::test_app_state().await;
    let mut value = example();
    value.enabled = u64::MAX;
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    value.board_proof_policy = Some(true);
    let row = |cmd: &str| {
        let policy = action_policy(&state).unwrap();
        let c = policy.controls.iter().find(|c| c.cmd == cmd).unwrap();
        (c.requested, c.actuated)
    };
    // The last observation: underglow and buzzer Off, confirmed.
    value.netvar = Some(0b110_110);
    assert!(accept_control_observation(&state, &value.encode(), 10));
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(false), Some(false)));
    std::thread::sleep(std::time::Duration::from_millis(2));
    // The broadcast: underglow On requested, not yet confirmed.
    relayed_outputs::primary_view_for_test(0b110_101, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), None));
    assert_eq!(row("ToggleFlightBuzzer"), (Some(false), Some(false)));
    // A repeat of the same view keeps it; then the primary confirms it.
    relayed_outputs::primary_view_for_test(0b110_101, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), None));
    relayed_outputs::primary_view_for_test(0b110_111, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), Some(true)));
    // A relayed write after it (Off) is newer still.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let gs = crate::types::Board::GroundStation.sender_id();
    let off = relayed(
        "AV_BAY_UNDERGLOW",
        "AV_BAY_UNDERGLOW_OWNER",
        gs,
        5_000,
        vec![0],
    );
    relayed_outputs::observe_packet_for_test(&off, std::time::Instant::now());
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(false), None));
    // A newer observation wins over both.
    std::thread::sleep(std::time::Duration::from_millis(2));
    value.netvar = Some(0b110_111);
    assert!(accept_control_observation(&state, &value.encode(), 10));
    assert_eq!(row("ToggleAvBayUnderglow"), (Some(true), Some(true)));
    relayed_outputs::reset_for_test();
}
#[tokio::test]
async fn delayed_source_reports_expire_without_confirming_command_intent() {
    // The relayed underglow/buzzer rows are process-wide; other tests
    // write them. Expired controls must show no actuation of their own.
    let _serial = relayed_outputs::TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    relayed_outputs::reset_for_test();
    let state = crate::state::tests::test_app_state().await;
    let mut snapshot = example();
    snapshot.valve_ages = [0, 1499, UNKNOWN, 0, 0];
    snapshot.valve_known = 31;
    snapshot.valve_open = 31;
    assert!(accept_control_observation(&state, &snapshot.encode(), 10));
    let policy = action_policy(&state).unwrap();
    let valve = |name: &str| {
        policy
            .controls
            .iter()
            .find(|c| c.cmd == name)
            .unwrap()
            .actuated
    };
    assert_eq!(valve("Pilot"), Some(true));
    assert_eq!(valve("Nitrogen"), Some(true));
    // Unknown ages are not refreshed by a valid authenticated envelope.
    assert_eq!(valve("Dump"), None);
    assert!(!accept_control_observation(&state, &[1], 0));
    assert!(
        action_policy(&state).is_some(),
        "malformed optional observation cannot erase prior evidence"
    );
    state.set_umbilical_valve_state(0, false);
    assert_ne!(
        Observation::decode(&encode_control_observation(&state, 96))
            .unwrap()
            .valve_known
            & 1,
        0
    );
    note_command_outcome(&state);
    assert_eq!(
        Observation::decode(&encode_control_observation(&state, 96))
            .unwrap()
            .valve_known
            & 1,
        0,
        "channel admission cannot reuse a still-fresh previous report"
    );
    state.set_umbilical_valve_state(0, false);
    let next = Observation::decode(&encode_control_observation(&state, 96)).unwrap();
    assert_ne!(
        next.valve_known & 1,
        0,
        "a new actual OFF report restores known OFF, independently of desired state"
    );
    assert_eq!(next.valve_open & 1, 0);
    assert_eq!(
        action_policy(&state)
            .unwrap()
            .controls
            .iter()
            .find(|c| c.cmd == "Dump")
            .unwrap()
            .actuated,
        None
    );
    // A relayed round trip of 3 s still follows the primary's action enable,
    // and so does an observation one refresh old (between refreshes).
    assert!(accept_control_observation(&state, &snapshot.encode(), 3000));
    assert!(action_policy(&state).unwrap().software_buttons_enabled);
    assert!(accept_control_observation(
        &state,
        &snapshot.encode(),
        crate::command_proxy::OBSERVE_REFRESH_MS + 3000
    ));
    assert_eq!(
        action_policy(&state).unwrap().software_buttons_enabled,
        snapshot.flags & 2 != 0
    );
    assert!(
        snapshot.flags & 2 != 0,
        "fixture has software buttons enabled"
    );
    assert!(accept_control_observation(
        &state,
        &snapshot.encode(),
        POLICY_FRESH_MS + 100
    ));
    let expired = action_policy(&state).unwrap();
    assert!(
        gse_status(&state).is_none(),
        "expired primary phase must not masquerade as local GSE status"
    );
    assert!(!expired.software_buttons_enabled);
    assert!(
        expired
            .controls
            .iter()
            .all(|c| !c.enabled && c.actuated.is_none())
    );
    invalidate_control_observation(&state);
    assert!(action_policy(&state).is_none());
}
#[test]
fn five_second_health_reports_keep_twelve_second_liveness_and_fifteen_second_cpu_age() {
    use crate::types::{BoardStatusEntry, BoardStatusMsg, NetworkTopologyMsg};
    let mut snapshot = example();
    snapshot.valve_ages = [0; 5];
    snapshot.valve_open = 1;
    assert_eq!(valve_observation(&snapshot, 0, 1500), Some(true));
    assert_eq!(
        valve_observation(&snapshot, 0, 1501),
        None,
        "health cadence must never extend actual valve-state confirmation"
    );
    snapshot.board_ages = [5000, 5000, 5000, UNKNOWN];
    snapshot.cpu_age = 5000;
    snapshot.edges = 1; // Only the actually observed GS-to-gateway link.
    let project = |elapsed| {
        let mut boards = BoardStatusMsg {
            boards: FILL
                .iter()
                .map(|board| BoardStatusEntry {
                    board: *board,
                    board_label: board.as_str().into(),
                    sender_id: board.sender_id().into(),
                    seen: false,
                    packet_count: 0,
                    last_seen_ms: None,
                    age_ms: None,
                })
                .collect(),
        };
        let mut topology = NetworkTopologyMsg {
            generated_ms: 30_000,
            ..Default::default()
        };
        project_board_observation(&snapshot, elapsed, &mut boards, 30_000);
        project_topology_observation(&snapshot, elapsed, &mut topology);
        (boards, topology)
    };
    // The sample was already five seconds old at the primary; include the
    // full request RTT instead of requiring a new health packet every1.5s.
    let (boards, graph) = project(600);
    assert!(
        boards.boards[..3]
            .iter()
            .all(|row| row.seen && row.age_ms == Some(5600))
    );
    assert!(
        graph
            .nodes
            .iter()
            .filter(|node| node.sender_id.as_deref() != Some("GS"))
            .all(|node| node.status == NetworkTopologyStatus::Online && node.age_ms == Some(5600))
    );
    assert!(
        graph
            .nodes
            .iter()
            .all(|node| node.sender_id.as_deref() != Some("DAQ")),
        "absent board evidence must not create a node"
    );
    assert_eq!(graph.links.len(), 1);
    assert_eq!(graph.links[0].status, NetworkTopologyStatus::Online);
    assert_eq!(graph.health[0].cpu_temperature_centi_c, Some(4532));
    assert_eq!(graph.health[0].cpu_temperature_age_ms, 5600);
    // Source age keeps advancing even if the same observation is inspected again.
    let (boards, graph) = project(7000);
    assert!(
        boards.boards[..3]
            .iter()
            .all(|row| row.seen && row.age_ms == Some(12000))
    );
    assert_eq!(graph.links[0].status, NetworkTopologyStatus::Online);
    let (boards, graph) = project(7001);
    assert!(
        boards.boards[..3]
            .iter()
            .all(|row| !row.seen && row.age_ms == Some(12001))
    );
    assert_eq!(graph.links[0].status, NetworkTopologyStatus::Offline);
    assert_eq!(graph.health[0].cpu_temperature_centi_c, Some(4532));
    let (_, graph) = project(10_000);
    assert_eq!(graph.health[0].cpu_temperature_centi_c, Some(4532));
    assert_eq!(graph.health[0].cpu_temperature_age_ms, 15000);
    let (_, graph) = project(10_001);
    assert_eq!(graph.health[0].cpu_temperature_centi_c, None);
    assert_eq!(graph.health[0].cpu_temperature_age_ms, 15001);
    assert!(
        graph.health[0].healthy,
        "unsupported/stale temperature is not evidence that the primary disconnected"
    );
    let (_, graph) = project(12_001);
    assert!(!graph.health[0].healthy);
    assert!(
        graph
            .nodes
            .iter()
            .all(|node| node.status == NetworkTopologyStatus::Offline)
    );
}
#[test]
fn age_is_conservative_unknown_and_overflow_stay_expired() {
    assert_eq!(aged(UNKNOWN, 0), None);
    assert_eq!(aged(1499, 2), Some(1501));
    assert_eq!(aged(1, u64::MAX), Some(u64::MAX));
    assert_eq!(age(Some(u64::MAX)), UNKNOWN);
    assert_eq!(age(Some(65534)), 65534);
    assert_eq!(age(Some(65535)), UNKNOWN);
}
/// The 89-byte observation with every earlier tier present.
fn with_netvar() -> Observation {
    let mut value = example();
    value.board_guard = Some((0, 0, 0, [UNKNOWN; 7]));
    value.launch_revision = Some(8);
    value.safety = Some((0b111101, 4, 45));
    value.board_proof_policy = Some(true);
    value.netvar = Some(0);
    value
}
#[test]
fn hitl95_carries_the_primarys_warning_time_and_nothing_without_one() {
    let mut value = with_netvar();
    let old89 = value.encode();
    assert_eq!(old89.len(), NETVAR_LEN);
    // No warning: the 89 bytes as before, nothing extra on the air.
    assert_eq!(Observation::decode(&old89).unwrap().hitl_launch_reset, None);
    value.hitl_launch_reset = Some(1_765_800_000_123);
    let bytes = value.encode();
    assert_eq!(bytes.len(), HITL_LEN);
    const {
        assert!(HITL_LEN <= 96);
    }
    assert_eq!(bytes[57], 7);
    assert_eq!(&bytes[58..89], &old89[58..89]);
    assert_eq!(Observation::decode(&bytes), Some(value.clone()));
    // The tier tag must match the length.
    let mut bad = bytes.clone();
    bad[57] = 6;
    assert!(Observation::decode(&bad).is_none());
    let mut too_long = bytes.clone();
    too_long.push(0);
    assert!(Observation::decode(&too_long).is_none());
    // A Query (older-peer) reply never carries it.
    assert_eq!(legacy_observation(&bytes).len(), LEN);
    // Without the network-variable byte there is no room for it.
    value.netvar = None;
    assert_eq!(value.encode().len(), PROOF_POLICY_LEN);
    // Out-of-range times are clamped, never wrapped.
    value.netvar = Some(0);
    value.hitl_launch_reset = Some(-5);
    assert_eq!(
        Observation::decode(&value.encode())
            .unwrap()
            .hitl_launch_reset,
        Some(0)
    );
    value.hitl_launch_reset = Some(i64::MAX);
    assert_eq!(
        Observation::decode(&value.encode())
            .unwrap()
            .hitl_launch_reset,
        Some(HITL_MAX_MS)
    );
}
#[tokio::test]
async fn rrls_mirror_carries_the_primarys_hitl_valve_warning_as_reported() {
    use crate::types::FlightState;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let primary = crate::state::tests::test_app_state().await;
    let rrls = crate::state::tests::test_app_state().await;
    // The primary has no warning: none mirrored, and the 89-byte observation.
    let bytes = encode_control_observation(&primary, 96);
    assert_eq!(bytes.len(), NETVAR_LEN);
    assert!(accept_control_observation(&rrls, &bytes, 10));
    assert_eq!(action_policy(&rrls).unwrap().hitl_launch_reset, None);
    // The primary sees a Launch in HITL: the RRLS shows exactly its warning.
    assert!(
        primary
            .hitl_launch_watch
            .observe(true, true, FlightState::Launch, 1_765_800_000_123)
    );
    let warning = primary.action_policy_snapshot().hitl_launch_reset;
    assert!(warning.is_some());
    let bytes = encode_control_observation(&primary, 96);
    assert_eq!(bytes.len(), HITL_LEN);
    assert!(accept_control_observation(&rrls, &bytes, 10));
    let mirrored = action_policy(&rrls).unwrap();
    assert_eq!(mirrored.hitl_launch_reset, warning);
    assert_eq!(
        serde_json::to_value(&mirrored).unwrap()["hitl_launch_reset"],
        serde_json::to_value(&primary.action_policy_snapshot()).unwrap()["hitl_launch_reset"]
    );
    // Display only: the mirrored enables are those without the warning.
    let without = {
        let mut value = Observation::decode(&bytes).unwrap();
        value.hitl_launch_reset = None;
        value.encode()
    };
    assert!(accept_control_observation(&rrls, &without, 10));
    let plain = action_policy(&rrls).unwrap();
    assert_eq!(plain.controls, mirrored.controls);
    assert_eq!(plain.key_enabled, mirrored.key_enabled);
    assert_eq!(
        plain.software_buttons_enabled,
        mirrored.software_buttons_enabled
    );
    // A stale observation keeps the primary's last reported warning (a
    // caution only the primary clears); stale enables still drop as before.
    assert!(accept_control_observation(
        &rrls,
        &bytes,
        POLICY_FRESH_MS + 100
    ));
    let stale = action_policy(&rrls).unwrap();
    assert_eq!(stale.hitl_launch_reset, warning);
    assert!(!stale.key_enabled && !stale.software_buttons_enabled);
    // Without a primary observation there is no mirrored policy at all.
    invalidate_control_observation(&rrls);
    assert!(action_policy(&rrls).is_none());
    // Reset all boards at the primary clears it on the RRLS too.
    crate::hitl_launch_watch::reset_all_completed(&primary);
    let bytes = encode_control_observation(&primary, 96);
    assert_eq!(bytes.len(), NETVAR_LEN);
    assert!(accept_control_observation(&rrls, &bytes, 10));
    assert_eq!(action_policy(&rrls).unwrap().hitl_launch_reset, None);
}
#[tokio::test]
async fn a_primary_outside_hitl_sends_no_warning() {
    use crate::types::FlightState;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
    let primary = crate::state::tests::test_app_state().await;
    primary
        .hitl_launch_watch
        .observe(true, true, FlightState::Launch, 9);
    let bytes = encode_control_observation(&primary, 96);
    assert_eq!(bytes.len(), NETVAR_LEN);
    assert_eq!(Observation::decode(&bytes).unwrap().hitl_launch_reset, None);
}

const RRLS_CHILD: &str = "GS_PRIMARY_MIRROR_RRLS_TEST_CHILD";
/// Runs `name` again in a child process as an RRLS (the role is read from
/// the environment, which in-process tests cannot change). False in the child.
fn in_rrls_child(name: &str) -> bool {
    if std::env::var_os(RRLS_CHILD).is_some() {
        assert!(crate::rrls::is_rrls());
        return false;
    }
    let case = format!("primary_mirror::tests::{name}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &case, "--nocapture", "--test-threads=1"])
        .env(RRLS_CHILD, "1")
        .env("GS_RRLS_ROLE", "rrls")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
#[tokio::test]
async fn an_rrls_policy_shows_the_primarys_warning_and_none_in_takeover() {
    if in_rrls_child("an_rrls_policy_shows_the_primarys_warning_and_none_in_takeover") {
        return;
    }
    let rrls = crate::state::tests::test_app_state().await;
    let mut value = with_netvar();
    // The primary reports no warning: none.
    assert!(accept_control_observation(&rrls, &value.encode(), 10));
    assert_eq!(rrls.action_policy_snapshot().hitl_launch_reset, None);
    // The primary reports one: the RRLS's own policy (what the app reads) has it.
    value.hitl_launch_reset = Some(1_765_800_000_123);
    assert!(accept_control_observation(&rrls, &value.encode(), 10));
    assert_eq!(
        rrls.action_policy_snapshot().hitl_launch_reset,
        Some(crate::hitl_launch_watch::Warning::seen_at(
            1_765_800_000_123
        ))
    );
    // In takeover the RRLS's own policy applies (fill-system valves need
    // the primary there and are disabled): no primary warning is shown.
    crate::rrls::set_takeover_for_test(true);
    let takeover = rrls.action_policy_snapshot();
    crate::rrls::set_takeover_for_test(false);
    assert_eq!(takeover.hitl_launch_reset, None);
    for cmd in crate::hitl_launch_watch::VALVE_COMMANDS {
        assert!(
            takeover.controls.iter().all(|c| c.cmd != cmd || !c.enabled),
            "{cmd}"
        );
    }
    // No primary observation at all: none.
    invalidate_control_observation(&rrls);
    assert_eq!(rrls.action_policy_snapshot().hitl_launch_reset, None);
}

/// A press that needs a confirmation (`confirm`) is mirrored to the RRLS as
/// disabled: the proxy carries no confirmation and the primary would refuse
/// it, so the RRLS never shows a dialog that ends in a refusal.
#[tokio::test]
async fn a_control_needing_a_confirmation_is_mirrored_disabled() {
    let state = crate::state::tests::test_app_state().await;
    let control = |cmd: &str, confirm: bool| ActionControl {
        attempt_message: None,
        confirm: confirm.then(crate::gse::overpressure::supply_open_confirmation),
        disabled_reason: None,
        requested: None,
        network_note: None,
        progress: None,
        cmd: cmd.into(),
        enabled: true,
        blink: BlinkMode::None,
        actuated: None,
    };
    let bits = |confirm: bool| {
        let mut policy = crate::sequences::default_action_policy();
        policy
            .controls
            .retain(|c| c.cmd != "Nitrogen" && c.cmd != "Nitrous");
        policy.controls.push(control("Nitrogen", confirm));
        policy.controls.push(control("Nitrous", false));
        state.set_action_policy(policy);
        let enabled = Observation::decode(&encode_control_observation(&state, 96))
            .unwrap()
            .enabled;
        let bit = |name: &str| {
            let index = crate::command_proxy::command_catalog()
                .iter()
                .position(|c| *c == name)
                .unwrap();
            enabled & (1 << index) != 0
        };
        (bit("Nitrogen"), bit("Nitrous"))
    };
    let (nitrogen, nitrous) = bits(false);
    assert_eq!(nitrogen, nitrous, "the same control, the same bit");
    // Whatever the station's other gates decide, a confirmation disables it.
    assert_eq!(bits(true), (false, nitrous));
    // The rule itself, whatever the other gates decide here.
    assert!(mirrored_enabled(&control("Nitrogen", false)));
    assert!(!mirrored_enabled(&control("Nitrogen", true)));
}

/// ABORT is always offered on an RRLS (Rylan, 2026-12-29), whatever the
/// primary's observation says, and when it is stale or absent: the RRLS keeps
/// its own stop and forwards the Abort (command_proxy::submit). Also in a
/// takeover.
#[tokio::test]
async fn an_rrls_always_offers_abort() {
    if in_rrls_child("an_rrls_always_offers_abort") {
        return;
    }
    use crate::sequences::abort_offered_tests::assert_abort_offered;
    let rrls = crate::state::tests::test_app_state().await;
    // No primary observation at all.
    assert!(action_policy(&rrls).is_none());
    assert_abort_offered(&rrls.action_policy_snapshot(), "no observation");
    // A fresh observation that enables nothing, keys and software off.
    let mut value = with_netvar();
    value.enabled = 0;
    value.flags = 0;
    assert!(accept_control_observation(&rrls, &value.encode(), 10));
    let raw = action_policy(&rrls).unwrap();
    assert!(raw.controls.iter().any(|c| c.cmd == "Abort" && !c.enabled));
    assert_abort_offered(&rrls.action_policy_snapshot(), "fresh, nothing enabled");
    // A stale observation that enabled everything.
    value.enabled = u64::MAX;
    value.flags = 3;
    assert!(accept_control_observation(
        &rrls,
        &value.encode(),
        POLICY_FRESH_MS + 100
    ));
    let stale = rrls.action_policy_snapshot();
    assert!(!stale.key_enabled && !stale.software_buttons_enabled);
    assert_abort_offered(&stale, "stale");
    // Takeover.
    crate::rrls::set_takeover_for_test(true);
    let takeover = rrls.action_policy_snapshot();
    crate::rrls::set_takeover_for_test(false);
    assert_abort_offered(&takeover, "takeover");
    invalidate_control_observation(&rrls);
    assert_abort_offered(&rrls.action_policy_snapshot(), "invalidated");
}
