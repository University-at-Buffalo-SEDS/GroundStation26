// A seeded FC post-launch hold (station start after a restart mid-flight,
// `fc_phase::seed`) and Reset all boards through its real admission path:
// prepare, confirm, terminal.

fn fc_hold_model(f: &Fixture) -> Arc<Mutex<Model>> {
    f.models
        .iter()
        .find(|(b, _)| *b == Board::FlightComputer)
        .unwrap()
        .1
        .clone()
}
/// The app's Reset all request: no optional proof targets (the app sends no
/// `boards`), so it covers whichever boards are on the network.
async fn fc_hold_prepare_all(f: &Fixture) -> (StatusCode, Value) {
    let state = f.state();
    let response = super::super::tests::http(
        state.clone(),
        "POST",
        "/api/board-recovery/prepare",
        Some("operator"),
        json!({"action":"reset_startup","board":null,"mode":null,
            "backend_instance":hex(&state.board_recovery.identity.unwrap()),
            "reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))}),
    )
    .await;
    let status = response.status();
    (status, body(response).await)
}
fn fc_hold_seed(state: &Arc<AppState>) {
    state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(state));
    assert!(state.fc_phase.post_launch_hold(crate::gse::automatic_generation(state)));
}

/// The FC reports In flight (its peer reads back In flight). Reset all is
/// admitted and completes; the hold ends with it.
#[tokio::test]
async fn reset_all_ends_a_seeded_fc_hold_with_the_fc_reporting_post_launch() {
    // Test fire has no Flight Computer and no seeded hold.
    crate::mode_suite!(Normal, Testing, Hitl);
    if isolated("reset_all_ends_a_seeded_fc_hold_with_the_fc_reporting_post_launch") {
        return;
    }
    let f = Fixture::new().await;
    let state = f.state();
    *state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    fc_hold_model(&f).lock().unwrap().state = crate::types::FlightState::InFlight as u8;
    fc_hold_seed(&state);
    crate::fc_phase::observe(
        &state,
        crate::types::FlightState::InFlight as u8,
        crate::fc_phase::Source::FcFlightState,
        1,
    );
    for board in BOARDS {
        f.query(board).await;
    }
    let (status, ticket) = fc_hold_prepare_all(&f).await;
    eprintln!("FC_HOLD_RESET post_launch prepare={status} {ticket}");
    assert_eq!(status, StatusCode::OK, "{ticket}");
    assert_eq!(f.confirm(&ticket).await.status(), StatusCode::OK);
    let op = f.terminal().await;
    eprintln!("FC_HOLD_RESET post_launch terminal={op}");
    assert_eq!(op["success"], true, "{op}");
    assert!(!state.fc_phase.post_launch_hold(crate::gse::automatic_generation(&state)));
}

/// The FC is not on the network. Reset all is admitted and completes for the
/// boards that are; the hold ends with it.
#[tokio::test]
async fn reset_all_ends_a_seeded_fc_hold_with_the_fc_absent() {
    // Test fire has no Flight Computer and no seeded hold.
    crate::mode_suite!(Normal, Testing, Hitl);
    if isolated("reset_all_ends_a_seeded_fc_hold_with_the_fc_absent") {
        return;
    }
    let f = Fixture::new().await;
    let state = f.state();
    *state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    fc_hold_model(&f).lock().unwrap().offline = true;
    fc_hold_seed(&state);
    tokio::time::sleep(Duration::from_millis(
        crate::state::BOARD_SEEN_TIMEOUT_MS + 500,
    ))
    .await;
    for board in BOARDS {
        if board != Board::FlightComputer {
            f.query(board).await;
        }
    }
    let (status, ticket) = fc_hold_prepare_all(&f).await;
    eprintln!("FC_HOLD_RESET absent prepare={status} {ticket}");
    assert_eq!(status, StatusCode::OK, "{ticket}");
    assert_eq!(f.confirm(&ticket).await.status(), StatusCode::OK);
    let op = f.terminal().await;
    eprintln!("FC_HOLD_RESET absent terminal={op}");
    assert_eq!(op["success"], true, "{op}");
    assert!(!state.fc_phase.post_launch_hold(crate::gse::automatic_generation(&state)));
}
