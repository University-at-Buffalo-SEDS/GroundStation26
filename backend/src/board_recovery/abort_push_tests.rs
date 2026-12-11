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

/// A push whose nonce echoes the stamp of one of this Abort's own writes.
fn stamped_push(nonce: u64, flags: u8, state: crate::types::FlightState) -> Packet {
    let mut wire = push(flags, 9, 1_000).payload().to_vec();
    wire[2] = state as u8;
    wire[4..12].copy_from_slice(&nonce.to_le_bytes());
    Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        125,
        Arc::from(wire),
    )
    .unwrap()
}

#[tokio::test]
async fn a_push_echoing_this_aborts_stamp_confirms_it_and_nothing_else_does() {
    let state = verified_ab().await;
    crate::abort_progress::begin_at_for_test(4, crate::telemetry_task::get_current_timestamp_ms());
    crate::abort_progress::note_token(0x5eed_0001);
    let stage = || {
        crate::abort_progress::snapshot(1 << AB).unwrap().boards[0]
            .stage
            .clone()
    };
    // A plain push (nonce 0): acknowledged, not confirmed.
    observe(&state, &push(1, 9, 1_000)).unwrap();
    assert_eq!(stage(), "acknowledged");
    // A stamp this Abort never wrote (an older Abort's): not a confirmation
    // and no readback; it shows the latch as a plain push does, and this one
    // repeats the epoch and uptime already seen, so it is a replay.
    assert!(
        observe(
            &state,
            &stamped_push(0x5eed_0000, 1, crate::types::FlightState::Aborted)
        )
        .is_err()
    );
    assert_eq!(stage(), "acknowledged");
    // This Abort's stamp but not reading the Abort: not a confirmation.
    assert!(
        observe(
            &state,
            &stamped_push(0x5eed_0001, 0, crate::types::FlightState::Idle)
        )
        .is_err()
    );
    assert_eq!(stage(), "acknowledged");
    // This Abort's stamp, reading Aborted: confirmed by the board's report.
    observe(
        &state,
        &stamped_push(0x5eed_0001, 0, crate::types::FlightState::Aborted),
    )
    .unwrap();
    let row = crate::abort_progress::snapshot(1 << AB).unwrap().boards[0].clone();
    assert_eq!(row.stage, "confirmed");
    assert_eq!(row.confirmed_by.as_deref(), Some("board_report"));
    // Still never a readback row, nor launch proof.
    assert!(state.board_recovery.inner.lock().unwrap().values[AB].is_none());
    assert_eq!(state.board_abort.masks().1 & (1 << AB), 0);
    assert_ne!(state.board_abort.masks().0 & (1 << AB), 0);
    // A new press: the old stamp confirms nothing.
    crate::abort_progress::begin_at_for_test(5, crate::telemetry_task::get_current_timestamp_ms());
    assert!(
        observe(
            &state,
            &stamped_push(0x5eed_0001, 1, crate::types::FlightState::Aborted)
        )
        .is_err()
    );
    assert_eq!(stage(), "sent");
    // A later latch of the same board stamped by another Abort still shows it.
    let mut later = stamped_push(0x5eed_0002, 1, crate::types::FlightState::Aborted)
        .payload()
        .to_vec();
    later[20..24].copy_from_slice(&10u32.to_le_bytes());
    let later = Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        127,
        Arc::from(later),
    )
    .unwrap();
    observe(&state, &later).unwrap();
    assert_eq!(stage(), "acknowledged");
}

/// A reply that reads the Abort confirms it only for a query asked after the
/// press: the board's state as of an earlier query says nothing about this
/// Abort.
#[tokio::test]
async fn only_a_reply_to_a_query_asked_after_the_press_confirms() {
    let fixture = crate::board_recovery::tests::http_fixture().await;
    let state = fixture.state.clone();
    let host = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let side = host.add_side_packed("wire", |_| Ok(()));
    host.rx_from_side(
        &sedsnet::discovery::build_discovery_announce(
            "AB",
            1,
            &[crate::telemetry_schema::endpoint(endpoint(
                Board::ActuatorBoard,
            ))],
        )
        .unwrap(),
        side,
    )
    .unwrap();
    state.topology_router.set(host).unwrap();
    let identity = issuer(&state.board_recovery.identity.unwrap());
    let reply = |nonce: u64| {
        let mut wire = [0u8; 40];
        wire[0] = 1;
        wire[2] = crate::types::FlightState::Aborted as u8;
        wire[3] = STATE_VALID | 1;
        wire[4..12].copy_from_slice(&nonce.to_le_bytes());
        wire[12..20].copy_from_slice(&2u64.to_le_bytes());
        wire[20..24].copy_from_slice(&3u32.to_le_bytes());
        wire[24..28].copy_from_slice(&99u32.to_le_bytes());
        wire[32..40].copy_from_slice(&identity.to_le_bytes());
        Packet::new(
            crate::telemetry_schema::data_type(STATUS_TYPE),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            126,
            Arc::from(wire),
        )
        .unwrap()
    };
    let stage = || {
        crate::abort_progress::snapshot(1 << AB).unwrap().boards[0]
            .stage
            .clone()
    };
    // Asked 2 s before the press, answered after it: not a confirmation.
    let now_ms = crate::telemetry_task::get_current_timestamp_ms();
    crate::abort_progress::begin_at_for_test(6, now_ms.saturating_sub(1_000));
    state.board_recovery.inner.lock().unwrap().queries[AB] = Some(Query {
        abort_revision: 0,
        nonce: 41,
        sent: Stamp::now() - Duration::from_millis(2_000),
        received: false,
    });
    observe(&state, &reply(41)).unwrap();
    assert_eq!(stage(), "sent");
    // Asked after the press: its reply reading the Abort confirms it.
    state.board_recovery.inner.lock().unwrap().queries[AB] = Some(Query {
        abort_revision: 0,
        nonce: 42,
        sent: Stamp::now(),
        received: false,
    });
    observe(&state, &reply(42)).unwrap();
    let row = crate::abort_progress::snapshot(1 << AB).unwrap().boards[0].clone();
    assert_eq!(row.stage, "confirmed");
    assert_eq!(row.confirmed_by.as_deref(), Some("readback"));
}

/// Only the PENDING reply to the running recover request, at the request's
/// boot and abort epoch, is progress. Any other latched status is an Abort.
#[tokio::test]
async fn only_the_running_requests_own_pending_is_not_an_abort() {
    // (result, nonce, boot, epoch) against the request (77, 2, 9).
    for (result, nonce, boot, epoch, aborts) in [
        (1u8, 77u64, 2u64, 9u32, false),
        (1, 78, 2, 9, true),
        (1, 77, 3, 9, true),
        (1, 77, 2, 10, true),
        (7, 77, 2, 9, true),
        (1, 0, 2, 9, true),
    ] {
        let state = verified_ab().await;
        state
            .board_recovery
            .coordinator
            .note_request(Board::ActuatorBoard, 77, 2, 9);
        let mut wire = push(1 | 4, epoch, 1_000).payload().to_vec();
        wire[1] = result;
        wire[4..12].copy_from_slice(&nonce.to_le_bytes());
        wire[12..20].copy_from_slice(&boot.to_le_bytes());
        wire[32..40].copy_from_slice(&5u64.to_le_bytes());
        let packet = Packet::new(
            crate::telemetry_schema::data_type(STATUS_TYPE),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            125,
            Arc::from(wire),
        )
        .unwrap();
        observe(&state, &packet).unwrap();
        assert_eq!(
            state.board_abort.masks().0 & (1 << AB) != 0,
            aborts,
            "result {result} nonce {nonce} boot {boot} epoch {epoch}"
        );
    }
}
