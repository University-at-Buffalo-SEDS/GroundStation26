// AB, VB and FC hold their Abort latch while they apply a recovery and say so
// in their PENDING reply. Peers are bounded fixtures over the actual SDK.
async fn idle_fixture() -> Fixture {
    let fixture = Fixture::new().await;
    *fixture.state().state.lock().unwrap() = crate::types::FlightState::Idle;
    for (board, model) in &fixture.models {
        let mut model = model.lock().unwrap();
        model.state = 1;
        model.latched_progress = matches!(
            board,
            Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
        );
    }
    for board in BOARDS {
        fixture.query(board).await;
    }
    fixture
}
/// Wait until the board has `request`, the running operation's own.
async fn recover_request(model: &Arc<Mutex<Model>>) -> Packet {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let found = model
                .lock()
                .unwrap()
                .requests
                .iter()
                .find(|p| p.payload()[1] == OP_RECOVER)
                .cloned();
            if let Some(found) = found {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}
/// A latched VB status answering `request`, `ahead` abort epochs later.
fn latched_reply(request: &Packet, result: u8, ahead: u32, uptime: u32) -> Packet {
    let request = request.payload();
    let mut wire = [0u8; 40];
    wire[0] = 1;
    wire[1] = result;
    wire[2] = 1;
    wire[3] = 0x3f;
    wire[4..12].copy_from_slice(&request[4..12]);
    wire[12..20].copy_from_slice(&request[12..20]);
    let epoch = u32::from_le_bytes(request[20..24].try_into().unwrap()) + ahead;
    wire[20..24].copy_from_slice(&epoch.to_le_bytes());
    wire[24..28].copy_from_slice(&uptime.to_le_bytes());
    wire[28..32].copy_from_slice(&6u32.to_le_bytes());
    wire[32..40].copy_from_slice(&request[24..32]);
    Packet::new(
        crate::telemetry_schema::data_type(STATUS_TYPE),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "VB",
        1,
        Arc::from(wire),
    )
    .unwrap()
}
const VB_BIT: u8 = 1 << 4;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_without_an_abort_is_not_failed_by_the_boards_own_latched_pending() {
    if isolated("reset_without_an_abort_is_not_failed_by_the_boards_own_latched_pending") {
        return;
    }
    let fixture = idle_fixture().await;
    let state = fixture.state();
    let revision = state.board_abort.query_revision(Board::ValveBoard);
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let result = fixture.terminal().await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(state.board_abort.masks().0, 0, "no board aborted");
    assert_eq!(
        state.board_abort.query_revision(Board::ValveBoard),
        revision,
        "and no Abort was raised on the way"
    );
}

/// Firmware: an Abort that interrupts a recovery advances the abort epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abort_during_the_exchange_is_shown_and_ends_the_reset() {
    if isolated("an_abort_during_the_exchange_is_shown_and_ends_the_reset") {
        return;
    }
    for ending in ["board_pending", "board_stale", "operator"] {
        let fixture = idle_fixture().await;
        let state = fixture.state();
        let model = model_of(&fixture, Board::ValveBoard);
        model.lock().unwrap().pending_only = true;
        let ticket = fixture.prepare("reset_startup", None).await;
        assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
        let request = recover_request(&model).await;
        // The outstanding PENDING itself, again: still no Abort.
        receive_status(&state, &latched_reply(&request, 1, 0, 10));
        assert_eq!(state.board_abort.masks().0 & VB_BIT, 0, "{ending}");
        match ending {
            "board_pending" => receive_status(&state, &latched_reply(&request, 1, 1, 20)),
            "board_stale" => receive_status(&state, &latched_reply(&request, 4, 1, 20)),
            _ => {
                state.manual_abort_intent.request();
            }
        }
        if ending != "operator" {
            assert_ne!(state.board_abort.masks().0 & VB_BIT, 0, "{ending}: shown at once");
        }
        let result = fixture.terminal().await;
        assert_eq!(result["success"], false, "{ending}: {result}");
        assert_ne!(
            state.operator_admission_barrier.load(Ordering::Acquire),
            0,
            "{ending}: the station stays closed"
        );
        // The request has ended: its latched PENDING counts as an Abort again.
        let before = state.board_abort.query_revision(Board::ValveBoard);
        receive_status(&state, &latched_reply(&request, 1, 1, 30));
        receive_status(&state, &latched_reply(&request, 1, 0, 40));
        assert!(
            state.board_abort.query_revision(Board::ValveBoard) > before,
            "{ending}"
        );
        assert_ne!(state.board_abort.masks().0 & VB_BIT, 0, "{ending}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_that_aborts_after_its_terminal_reply_fails_the_final_proof() {
    if isolated("a_board_that_aborts_after_its_terminal_reply_fails_the_final_proof") {
        return;
    }
    let fixture = idle_fixture().await;
    let state = fixture.state();
    let model = model_of(&fixture, Board::ValveBoard);
    model.lock().unwrap().abort_after_apply = true;
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let result = fixture.terminal().await;
    assert_eq!(model.lock().unwrap().applied, 1);
    assert_eq!(result["success"], false, "{result}");
    assert_ne!(state.board_abort.masks().0 & VB_BIT, 0, "VB shows its Abort");
    assert_ne!(state.operator_admission_barrier.load(Ordering::Acquire), 0);
}
