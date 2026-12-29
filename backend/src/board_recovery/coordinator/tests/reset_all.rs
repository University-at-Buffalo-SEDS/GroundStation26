// Reset-all reporting, retries and refusals.

/// A late Abort copy moves one board's abort epoch after Reset all is
/// confirmed. The other boards are reset and that one refuses. The result
/// must say exactly that (never "No reset applied"), and the next Reset
/// all must finish the remaining board without the reset ones blocking it.
#[tokio::test]
async fn partial_reset_all_reports_each_board_and_a_retry_finishes_it() {
    if isolated("partial_reset_all_reports_each_board_and_a_retry_finishes_it") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    let late = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ValveBoard)
        .unwrap()
        .1
        .clone();
    late.lock().unwrap().epoch += 1; // the delayed ABORT copy lands at VB
    let recoveries = crate::launch_lock::valve_board_recoveries_for_test(&fixture.http.state);
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    // The Valve Board refused this reset: its sequence was not ended, so
    // the launch lock does not end either.
    assert_eq!(
        crate::launch_lock::valve_board_recoveries_for_test(&fixture.http.state),
        recoveries
    );
    let applied = |f: &Fixture| {
        f.models
            .iter()
            .map(|(b, m)| (*b, m.lock().unwrap().applied))
            .collect::<Vec<_>>()
    };
    eprintln!(
        "PARTIAL_RESET first={operation} applied={:?}",
        applied(&fixture)
    );
    assert_eq!(operation["success"], false, "{operation}");
    let message = operation["message"].as_str().unwrap();
    assert!(
        !message.contains("No reset applied") && !message.contains("no reset applied"),
        "{message}"
    );
    assert!(
        message.contains("VB") && message.contains("STALE"),
        "names the refusing board and why: {message}"
    );
    assert!(
        message.contains("RF") && message.contains("DAQ"),
        "names the boards that were reset: {message}"
    );
    let results = operation["board_results"]
        .as_array()
        .expect("per-board results");
    assert_eq!(results.len(), BOARDS.len(), "{operation}");
    // Retry: the reset boards must not block it, and VB is finished.
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    eprintln!(
        "PARTIAL_RESET retry={operation} applied={:?}",
        applied(&fixture)
    );
    assert_eq!(operation["success"], true, "{operation}");
    assert!(
        late.lock().unwrap().applied >= 1,
        "VB finished by the retry"
    );
    // Now the Valve Board was reset: that ends the launch lock.
    assert_eq!(
        crate::launch_lock::valve_board_recoveries_for_test(&fixture.http.state),
        recoveries + 1
    );
}
/// cohortE-hitl-36ad0bc cycle 1: every board applied Reset all, but one
/// board's final proof reply was lost over the radio, so the operation
/// failed and RF and FC had to be recovered one by one. A lost proof
/// reply is asked again; Reset all then succeeds.
#[tokio::test]
async fn reset_all_asks_again_for_a_lost_final_proof_reply() {
    if isolated("reset_all_asks_again_for_a_lost_final_proof_reply") {
        return;
    }
    super::DEDICATED_QUERY_WAIT_MS.store(1_500, Ordering::Relaxed);
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    let rf = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::RFBoard)
        .unwrap()
        .1
        .clone();
    rf.lock().unwrap().lose_proof_replies = 1;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    eprintln!("LOST_PROOF operation={operation}");
    assert_eq!(operation["success"], true, "{operation}");
    assert_eq!(
        rf.lock().unwrap().lose_proof_replies,
        0,
        "RF's first proof reply was lost"
    );
}
/// A proof asked again can take long enough that the boards which
/// answered first are no longer fresh at finalization: those are asked
/// once more. The operation shows which proof it is waiting for.
#[tokio::test]
async fn reset_all_refreshes_proofs_that_aged_while_one_was_asked_again() {
    if isolated("reset_all_refreshes_proofs_that_aged_while_one_was_asked_again") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    // A lost RF proof costs one 2 s wait; proofs stay fresh for 1.8 s.
    super::DEDICATED_QUERY_WAIT_MS.store(2_000, Ordering::Relaxed);
    super::super::READBACK_TTL_MS.store(1_800, Ordering::Relaxed);
    let rf = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::RFBoard)
        .unwrap()
        .1
        .clone();
    rf.lock().unwrap().lose_proof_replies = 1;
    let ab = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ActuatorBoard)
        .unwrap()
        .1
        .clone();
    let queries = |m: &std::sync::Mutex<Model>| {
        m.lock()
            .unwrap()
            .requests
            .iter()
            .filter(|p| {
                p.data_type() == crate::telemetry_schema::data_type(QUERY_TYPE)
                    && p.payload().get(1) == Some(&0)
            })
            .count()
    };
    let before = queries(&ab);
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let state = fixture.state();
    let mut progress = None;
    for _ in 0..400 {
        let message = state
            .board_recovery
            .coordinator
            .operation()
            .and_then(|op| op["message"].as_str().map(str::to_owned));
        if message
            .as_deref()
            .is_some_and(|m| m.starts_with("Waiting for RF proof"))
        {
            progress = message;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        progress.as_deref(),
        Some("Waiting for RF proof (query 2 of 3)")
    );
    let operation = fixture.terminal().await;
    eprintln!(
        "AGED_PROOFS operation={operation} ab_final_queries={}",
        queries(&ab) - before
    );
    assert_eq!(operation["success"], true, "{operation}");
    assert_eq!(
        queries(&ab) - before,
        2,
        "AB's final proof aged while RF was asked again: asked once more"
    );
}
/// G-relaycut-5afc836: two recoveries were refused with "Tare
/// capture/commit is busy" because a tare sample held auto_zero for a
/// moment. A recovery waits such a moment out.
#[tokio::test]
async fn reset_all_waits_out_a_briefly_busy_tare_owner() {
    if isolated("reset_all_waits_out_a_briefly_busy_tare_owner") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    let state = fixture.state();
    let held = std::sync::mpsc::channel::<()>();
    let holder = {
        let state = state.clone();
        let tx = held.0;
        std::thread::spawn(move || {
            let _tare = state.auto_zero.lock().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
        })
    };
    held.1.recv().unwrap();
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    holder.join().unwrap();
    eprintln!("TARE_BUSY operation={operation}");
    assert_eq!(operation["success"], true, "{operation}");
}
/// A tare owner that never lets go still ends the recovery with a clear
/// refusal, not a hang, and before any board was sent anything.
#[tokio::test]
async fn reset_all_refuses_clearly_when_the_tare_owner_stays_busy() {
    if isolated("reset_all_refuses_clearly_when_the_tare_owner_stays_busy") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    let state = fixture.state();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let holder = {
        let (state, stop) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            let _tare = state.auto_zero.lock().unwrap();
            tx.send(()).unwrap();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    rx.recv().unwrap();
    let started = std::time::Instant::now();
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    let took = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    holder.join().unwrap();
    eprintln!("TARE_STUCK took={took:?} operation={operation}");
    assert_eq!(operation["success"], false, "{operation}");
    let message = operation["message"].as_str().unwrap();
    assert!(
        message.contains("Tare capture/commit is busy for 500 ms")
            && message.contains("no board was sent anything"),
        "{message}"
    );
    assert!(took < Duration::from_secs(5), "refused promptly: {took:?}");
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 0),
        "nothing was applied"
    );
}
/// Every proof reply from one board is lost: the failure says that board
/// applied the reset but it is not yet proven.
#[tokio::test]
async fn reset_all_names_the_board_whose_proof_never_arrives() {
    if isolated("reset_all_names_the_board_whose_proof_never_arrives") {
        return;
    }
    super::DEDICATED_QUERY_WAIT_MS.store(1_500, Ordering::Relaxed);
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    let rf = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::RFBoard)
        .unwrap()
        .1
        .clone();
    rf.lock().unwrap().lose_proof_replies = usize::MAX;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    eprintln!("NO_PROOF operation={operation}");
    assert_eq!(operation["success"], false, "{operation}");
    let message = operation["message"].as_str().unwrap();
    assert!(
        message.contains("RF applied the reset") && message.contains("not yet proven"),
        "{message}"
    );
    assert!(
        !message.contains("No reset applied") && !message.contains("no reset applied"),
        "{message}"
    );
}
/// An ABORT that is still undelivered when the prepare drain gives up
/// refuses Reset all with a retryable reason instead of sealing queries
/// against an epoch about to move; the operator Abort re-send is re-armed.
#[tokio::test]
async fn prepare_refuses_while_an_abort_is_still_being_delivered_and_rearms_the_resend() {
    if isolated("prepare_refuses_while_an_abort_is_still_being_delivered_and_rearms_the_resend") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    let state = fixture.state();
    for board in BOARDS {
        fixture.query(board).await;
    }
    state.abort_resend.arm(
        state.manual_abort_intent.epoch(),
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    // Hold an ABORT pending for longer than the prepare drain.
    let hold = super::abort_drain_hold_for_test(&state);
    let response = super::super::tests::http(state.clone(), "POST", "/api/board-recovery/prepare", Some("operator"),
        json!({"action":"reset_startup","boards":BOARDS.iter().map(|b|b.sender_id()).collect::<Vec<_>>(),"board":null,"mode":null,
               "backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
    drop(hold);
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let value = body(response).await;
    assert!(
        value["message"]
            .as_str()
            .unwrap_or_default()
            .contains("still being delivered"),
        "{value}"
    );
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, m)| m.lock().unwrap().applied == 0)
    );
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "a bounced prepare re-arms the Abort re-send"
    );
    assert!(
        super::readonly_query_idle(&state),
        "a refused prepare releases the query slots: background and Abort-confirm queries resume"
    );
}
/// An operator Abort during a prepare's fresh queries ends the prepare at
/// once (its origin changed) and releases the query slots, so the Abort's
/// confirm polls never wait on the prepare.
#[tokio::test]
async fn an_abort_during_a_prepare_releases_the_query_slots_at_once() {
    if isolated("an_abort_during_a_prepare_releases_the_query_slots_at_once") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    let state = fixture.state();
    for board in BOARDS {
        fixture.query(board).await;
    }
    // PB never answers, so the prepare waits on it with its slots held.
    fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::PowerBoard)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .silent_queries = true;
    let prepare = {
        let state = state.clone();
        tokio::spawn(async move {
            super::super::tests::http(state.clone(), "POST", "/api/board-recovery/prepare", Some("operator"),
                json!({"action":"reset_startup","boards":BOARDS.iter().map(|b|b.sender_id()).collect::<Vec<_>>(),"board":null,"mode":null,
                       "backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await
        })
    };
    let start = std::time::Instant::now();
    while super::readonly_query_idle(&state) && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(
        !super::readonly_query_idle(&state),
        "the prepare holds the query slots while it waits"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!super::readonly_query_idle(&state), "still waiting on PB");
    // The operator presses Abort.
    state.manual_abort_intent.request();
    state.board_abort.request_abort_confirmation();
    let pressed = std::time::Instant::now();
    while !super::readonly_query_idle(&state) && pressed.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let released = pressed.elapsed();
    eprintln!("ABORT_DURING_PREPARE released_after={released:?}");
    assert!(
        super::readonly_query_idle(&state),
        "the Abort released the query slots"
    );
    assert!(
        released < Duration::from_millis(250),
        "released {released:?} after the Abort"
    );
    let response = prepare.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
}
async fn prepare_reset_all_timed(fixture: &Fixture) -> (StatusCode, Value, Duration) {
    let state = fixture.state();
    let start = std::time::Instant::now();
    let response = super::super::tests::http(state.clone(), "POST", "/api/board-recovery/prepare", Some("operator"),
        json!({"action":"reset_startup","boards":BOARDS.iter().map(|b|b.sender_id()).collect::<Vec<_>>(),"board":null,"mode":null,
               "backend_instance":hex(&state.board_recovery.identity.unwrap()),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&state))})).await;
    let status = response.status();
    (status, body(response).await, start.elapsed())
}
fn model_of(fixture: &Fixture, board: Board) -> Arc<Mutex<Model>> {
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == board)
        .unwrap()
        .1
        .clone()
}
