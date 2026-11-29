use super::*;
/// The 40-byte status a board pushes when it latches an Abort: nonce 0,
/// issuer as last seen (0 before any query), boot generation 2.
fn push(flags: u8, epoch: u32, uptime: u32) -> Packet {
    let mut wire = [0u8; 40];
    wire[0] = 1;
    wire[2] = crate::types::FlightState::Aborted as u8;
    wire[3] = STATE_VALID | flags;
    wire[12..20].copy_from_slice(&2u64.to_le_bytes());
    wire[20..24].copy_from_slice(&epoch.to_le_bytes());
    wire[24..28].copy_from_slice(&uptime.to_le_bytes());
    Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        123,
        Arc::from(wire),
    )
    .unwrap()
}
async fn verified_ab() -> Arc<AppState> {
    let state = crate::state::tests::test_app_state().await;
    let host = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let side = host.add_side_packed("umbilical", |_| Ok(()));
    for board in [Board::ActuatorBoard, Board::ValveBoard] {
        host.rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                board.sender_id(),
                1,
                &[crate::telemetry_schema::endpoint(endpoint(board))],
            )
            .unwrap(),
            side,
        )
        .unwrap();
    }
    state.topology_router.set(host).unwrap();
    state
}
const AB: usize = 3;

#[tokio::test]
async fn a_pushed_abort_latch_raises_the_abort_at_once() {
    let state = verified_ab().await;
    assert_eq!(state.board_abort.masks().0 & (1 << AB), 0);
    observe(&state, &push(1, 9, 1_000)).unwrap();
    assert_ne!(
        state.board_abort.masks().0 & (1 << AB),
        0,
        "AB reads Aborted from its push"
    );
}

#[tokio::test]
async fn a_push_is_never_readback_or_launch_and_ignition_proof() {
    let state = verified_ab().await;
    observe(&state, &push(1, 9, 1_000)).unwrap();
    let inner = state.board_recovery.inner.lock().unwrap();
    assert!(inner.values[AB].is_none(), "no readback row from a push");
    assert!(inner.queries[AB].is_none(), "no query answered by a push");
    drop(inner);
    assert_eq!(
        state.board_abort.masks().1 & (1 << AB),
        0,
        "no launch proof"
    );
    assert!(
        !state.board_abort.ignition_pair_current(),
        "no ignition-pair proof"
    );
    // A push with the latch flag that also claims healthy outputs and a
    // clear state is still only an Abort raise.
    let mut wire = push(1 | 4 | OUTPUTS_VALID | 2, 10, 2_000)
        .payload()
        .to_vec();
    wire[2] = crate::types::FlightState::Idle as u8;
    let packet = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        124,
        Arc::from(wire),
    )
    .unwrap();
    observe(&state, &packet).unwrap();
    assert!(state.board_recovery.inner.lock().unwrap().values[AB].is_none());
    assert_eq!(state.board_abort.masks().1 & (1 << AB), 0);
    assert_ne!(state.board_abort.masks().0 & (1 << AB), 0);
}

#[tokio::test]
async fn a_replayed_or_older_push_is_ignored() {
    let state = verified_ab().await;
    observe(&state, &push(1, 9, 1_000)).unwrap();
    let revision = state.board_abort.abort_revision();
    assert!(
        observe(&state, &push(1, 9, 1_000)).is_err(),
        "the same push again"
    );
    assert!(
        observe(&state, &push(1, 8, 5_000)).is_err(),
        "an older epoch"
    );
    assert!(
        observe(&state, &push(1, 9, 900)).is_err(),
        "earlier in the same epoch"
    );
    assert_eq!(
        state.board_abort.abort_revision(),
        revision,
        "a replay raises nothing"
    );
    // Older than the board's latest readback (taken after a recovery).
    state.board_recovery.inner.lock().unwrap().values[AB] = Some(Observation {
        value: Readback {
            result: 0,
            state: Some(1),
            flags: STATE_VALID,
            nonce: 5,
            boot: 2,
            epoch: 11,
            uptime: 9_000,
            outputs: 0,
            issuer: 1,
        },
        received: Stamp::now(),
        observed_after: Stamp::now(),
    });
    assert!(
        observe(&state, &push(1, 10, 8_000)).is_err(),
        "older than the latest readback"
    );
    assert_eq!(state.board_abort.abort_revision(), revision);
    // A later latch is a new Abort.
    observe(&state, &push(1, 11, 9_500)).unwrap();
    assert!(state.board_abort.abort_revision() > revision);
}

#[tokio::test]
async fn a_push_without_the_latch_flag_does_nothing() {
    let state = verified_ab().await;
    let revision = state.board_abort.abort_revision();
    assert!(observe(&state, &push(0, 9, 1_000)).is_err());
    assert_eq!(state.board_abort.masks().0 & (1 << AB), 0);
    assert_eq!(state.board_abort.abort_revision(), revision);
    assert!(state.board_recovery.inner.lock().unwrap().values[AB].is_none());
    // It never clears an Abort either.
    observe(&state, &push(1, 9, 1_000)).unwrap();
    assert!(observe(&state, &push(0, 10, 2_000)).is_err());
    assert_ne!(state.board_abort.masks().0 & (1 << AB), 0);
}

/// R3-C: after a cut longer than the route TTL, PB pushed its latch 110 ms
/// after the Abort, but the station had no fresh topology route to PB yet
/// and dropped the push as "unverified"; PB was shown 7.5 s later from a
/// readback. A push from a board the sender resolves to (compact identity)
/// raises its Abort without a fresh route: it can only raise an Abort (the
/// safe direction), and never clears one. A push without the latch flag
/// still does nothing.
#[tokio::test]
async fn a_resolved_board_push_raises_its_abort_before_its_topology() {
    let state = verified_ab().await;
    const PB: usize = 2;
    let mut wire = push(1, 9, 1_000).payload().to_vec();
    wire[20] = 9;
    let pb = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "PB",
        125,
        Arc::from(wire.clone()),
    )
    .unwrap();
    assert_eq!(state.board_abort.masks().0 & (1 << PB), 0);
    observe(&state, &pb).unwrap();
    assert_ne!(
        state.board_abort.masks().0 & (1 << PB),
        0,
        "PB is shown Aborted from its push at once"
    );
    // Never a clear, and a push without the latch flag raises nothing.
    let mut clear = wire.clone();
    clear[3] &= !1;
    clear[24..28].copy_from_slice(&2_000u32.to_le_bytes());
    let pb_clear = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "PB",
        126,
        Arc::from(clear),
    )
    .unwrap();
    assert!(observe(&state, &pb_clear).is_err());
    assert_ne!(state.board_abort.masks().0 & (1 << PB), 0, "still Aborted");
    // An unknown sender is never a board.
    let stranger = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "XYZ",
        127,
        Arc::from(wire),
    )
    .unwrap();
    assert!(observe(&state, &stranger).is_err());
}
