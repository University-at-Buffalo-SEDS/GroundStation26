//! The reverse interlock: what an update refuses, what it never blocks, when
//! it is set and cleared, and the check-then-send window. Synthetic artifacts
//! and mock receivers only.
use super::test_artifacts::delta;
use super::tests::{TRANSFER_TESTS, open_gate, routed_pair, spawn_pump};
use super::*;
use crate::rocket_commands::{ActuatorBoardCommands as A, ValveBoardCommands as V};
use crate::types::{FlightState, TelemetryCommand};
use sedsnet::router::{P2pStreamEvent, RouterConfig};
use std::time::Duration;

fn valve() -> sedsnet::config::DataType {
    crate::telemetry_schema::data_type("VALVE_COMMAND")
}
fn actuator() -> sedsnet::config::DataType {
    crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
}

async fn idle_state() -> Arc<crate::state::AppState> {
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = FlightState::Idle;
    state
}

fn command_router() -> Router {
    Router::new(RouterConfig::default().with_sender("GS"))
}

/// Sends one controller payload through the station's controller fence.
fn send(
    state: &crate::state::AppState,
    router: &Router,
    kind: sedsnet::config::DataType,
    byte: u8,
) -> bool {
    crate::gse::queue_controller_with_stop_fence(state, router, kind, &[byte | 0x80])
        .expect("controller fence")
}

#[tokio::test]
async fn a_valve_command_to_the_board_being_updated_is_refused_and_other_boards_pass() {
    let state = idle_state().await;
    let router = command_router();
    assert!(
        send(&state, &router, valve(), V::PilotOpen as u8),
        "no update: sent"
    );
    let engaged = state.ota_interlock.engage(7, Board::ValveBoard);
    // The operator direction to the VB is refused, at the fence and up front.
    assert!(!send(&state, &router, valve(), V::PilotOpen as u8));
    assert!(!send(&state, &router, valve(), V::DumpClose as u8));
    assert!(!send(&state, &router, valve(), V::NormallyOpenClose as u8));
    let refusal = command_refusal(&state, &TelemetryCommand::Pilot).expect("Pilot refused");
    assert!(
        refusal.starts_with("Pilot refused: firmware update 7 to the Valve Board is running"),
        "{refusal}"
    );
    // Another board's command passes.
    assert!(send(&state, &router, actuator(), A::NitrogenOpen as u8));
    assert_eq!(command_refusal(&state, &TelemetryCommand::Nitrogen), None);
    assert_eq!(
        command_refusal(&state, &TelemetryCommand::RetractPlumbing),
        None
    );
    drop(engaged);
    assert!(
        send(&state, &router, valve(), V::PilotOpen as u8),
        "cleared: sent"
    );
    assert_eq!(command_refusal(&state, &TelemetryCommand::Pilot), None);

    // The AB: its operator outputs and the plumbing motion.
    let engaged = state.ota_interlock.engage(8, Board::ActuatorBoard);
    assert!(!send(&state, &router, actuator(), A::NitrousOpen as u8));
    assert!(!send(&state, &router, actuator(), A::IgniterOn as u8));
    assert!(command_refusal(&state, &TelemetryCommand::Nitrous).is_some());
    assert!(command_refusal(&state, &TelemetryCommand::RetractPlumbing).is_some());
    let plumbing = crate::gse::queue_plumbing_with_stop_fence(&state, &router, None)
        .expect_err("plumbing refused");
    assert!(plumbing.contains("firmware update 8"), "{plumbing}");
    drop(engaged);
}

#[tokio::test]
async fn sequence_starts_are_refused_while_the_vb_or_ab_updates() {
    let state = idle_state().await;
    let starts = [
        TelemetryCommand::StartFill,
        TelemetryCommand::ContinueFillSequence,
        TelemetryCommand::ValveSelfTest,
        TelemetryCommand::NitrogenTest,
        TelemetryCommand::Turbocharge,
    ];
    for board in [Board::ValveBoard, Board::ActuatorBoard] {
        let engaged = state.ota_interlock.engage(3, board);
        for start in &starts {
            let reason = command_refusal(&state, start).expect("start refused");
            assert!(reason.contains(board.as_str()), "{reason}");
            assert!(sequence_start_refusal(&state, start).is_some());
        }
        // The engine's own entry refuses it too (handled, nothing started).
        assert!(crate::gse::handle_command(
            &state,
            &TelemetryCommand::ValveSelfTest
        ));
        assert!(!state.gse.lock().unwrap().engine.active());
        // Stopping a sequence is never refused.
        assert_eq!(command_refusal(&state, &TelemetryCommand::CancelFill), None);
        assert_eq!(command_refusal(&state, &TelemetryCommand::PauseFill), None);
        drop(engaged);
        for start in &starts {
            assert_eq!(sequence_start_refusal(&state, start), None);
        }
    }
    // Another board's update leaves sequences alone.
    let _engaged = state.ota_interlock.engage(4, Board::DaqBoard);
    assert_eq!(
        command_refusal(&state, &TelemetryCommand::ValveSelfTest),
        None
    );
}

#[tokio::test]
async fn a_running_sequence_already_refuses_an_update() {
    let state = idle_state().await;
    assert_eq!(ota_refusal(&state), None);
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    let reason = ota_refusal(&state).expect("a running sequence refuses OTA");
    assert!(reason.contains("sequence"), "{reason}");
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Passed;
    assert_eq!(ota_refusal(&state), None);
}

#[tokio::test]
async fn abort_launch_and_safe_directions_are_never_refused() {
    let state = idle_state().await;
    let router = command_router();
    let _vb = state.ota_interlock.engage(5, Board::ValveBoard);
    for cmd in [
        TelemetryCommand::Abort,
        TelemetryCommand::Launch,
        TelemetryCommand::GroundStationLaunch,
        TelemetryCommand::NitrogenClose,
        TelemetryCommand::NitrousClose,
        TelemetryCommand::ResetLaunchLatch,
    ] {
        assert_eq!(command_refusal(&state, &cmd), None, "{cmd:?}");
    }
    // Vent's toggle opens it (the safe direction) while it is closed.
    assert_eq!(
        command_refusal(&state, &TelemetryCommand::NormallyOpen),
        None
    );
    state.set_umbilical_valve_state(V::PilotOpen as u8, true);
    assert_eq!(
        command_refusal(&state, &TelemetryCommand::Pilot),
        None,
        "Pilot close"
    );
    for byte in [
        V::PilotClose as u8,
        V::NormallyOpenOpen as u8,
        V::DumpOpen as u8,
    ] {
        assert!(
            send(&state, &router, valve(), byte),
            "safe VB direction {byte}"
        );
    }
    assert!(state.ota_interlock.safing_sent(Board::ValveBoard));
    assert!(!state.ota_interlock.safing_sent(Board::ActuatorBoard));
    // A flight-computer command never takes the interlock.
    assert!(matches!(
        state
            .ota_interlock
            .admit_controller(crate::telemetry_schema::data_type("FLIGHT_COMMAND")),
        Ok(None)
    ));
    // Engaging again starts from a clean slate.
    drop(_vb);
    let _vb = state.ota_interlock.engage(6, Board::ValveBoard);
    assert!(!state.ota_interlock.safing_sent(Board::ValveBoard));
}

/// A whole delta job to "VB" against a recording mock. `on_request` runs in
/// the mock for every request before it answers.
async fn run_vb_job(
    upload: Vec<u8>,
    gate: OtaGate,
    interlock: JobInterlock,
    on_request: impl Fn(u64, &[u8]) + Send + Sync + 'static,
) -> (FirmwareUpdateStatus, Vec<u8>) {
    let (client, server) = routed_pair("VB");
    let board = server.clone();
    let ops = Arc::new(Mutex::new(Vec::<u8>::new()));
    let log = ops.clone();
    let received = Arc::new(Mutex::new(0_usize));
    let (id, cancel, mut lease) = MANAGER
        .create_job(Board::ValveBoard, "delta.seds".into(), upload.len())
        .unwrap();
    server
        .bind_p2p_stream_port(OTA_STREAM_PORT, move |event: P2pStreamEvent<'_>| {
            if event.kind != P2pStreamEventKind::Data || event.payload.is_empty() {
                return Ok(());
            }
            let p = event.payload;
            log.lock().unwrap().push(p[0]);
            on_request(id, p);
            let mut got = received.lock().unwrap();
            match p[0] {
                OTA_OP_BEGIN_DELTA => *got = 0,
                OTA_OP_CHUNK => *got += p.len() - 5,
                _ => {}
            }
            let mut r = [0_u8; 13];
            r[0] = p[0] | OTA_RESPONSE_FLAG;
            r[5..9].copy_from_slice(&(*got as u32).to_le_bytes());
            r[9..13].copy_from_slice(&(1_u32 << 20).to_le_bytes());
            drop(got);
            board.send_p2p_stream(event.stream_id, &r)
        })
        .unwrap();
    let (pumping, pump) = spawn_pump(client.clone(), server.clone());
    let job = Job {
        id,
        board: Board::ValveBoard,
        kind: UpdateKind::Auto,
        accept_single_copy_risk: false,
        cancel,
        gate,
        interlock,
    };
    run_update(job, client.clone(), Source::parse(upload).unwrap()).await;
    lease.complete();
    pumping.store(false, Ordering::Relaxed);
    pump.await.unwrap();
    let ops = ops.lock().unwrap().clone();
    (MANAGER.get(id).unwrap(), ops)
}

fn chunk_count(upload: &[u8]) -> usize {
    upload.len().div_ceil(OTA_MAX_CHUNK)
}

#[tokio::test]
async fn the_state_is_set_from_begin_and_clears_when_the_job_is_done() {
    let _serial = TRANSFER_TESTS.lock().await;
    let interlock = Arc::new(OtaInterlock::default());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (probe, record) = (interlock.clone(), seen.clone());
    let upload = delta(112 * 4);
    let (status, ops) = run_vb_job(
        upload.clone(),
        open_gate(),
        JobInterlock::detached(interlock.clone()),
        move |id, p| {
            record
                .lock()
                .unwrap()
                .push((p[0], probe.active() == Some((id, Board::ValveBoard))))
        },
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert_eq!(ops.last(), Some(&OTA_OP_FINISH));
    // Set when BEGIN went out, still set when FINISH went out.
    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|(_, active)| *active), "{seen:?}");
    assert_eq!(seen.len(), 1 + chunk_count(&upload) + 1);
    assert_eq!(interlock.active(), None, "cleared when done");
}

#[tokio::test]
async fn the_state_clears_on_failure_refusal_and_cancel() {
    let _serial = TRANSFER_TESTS.lock().await;
    let upload = delta(112 * 6);
    // Failed: the gate closes before the third chunk.
    let interlock = Arc::new(OtaInterlock::default());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gate: OtaGate = Arc::new(move || {
        (calls.fetch_add(1, Ordering::SeqCst) >= 4).then(|| "the launch clock is running".into())
    });
    let (status, ops) = run_vb_job(
        upload.clone(),
        gate,
        JobInterlock::detached(interlock.clone()),
        |_, _| {},
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Failed,
        "{}",
        status.message
    );
    assert_eq!(ops.last(), Some(&OTA_OP_ABORT));
    assert_eq!(interlock.active(), None, "cleared on failure");

    // Refused at the check before BEGIN (made after the state is set).
    let interlock = Arc::new(OtaInterlock::default());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gate: OtaGate = Arc::new(move || {
        (calls.fetch_add(1, Ordering::SeqCst) >= 1)
            .then(|| "a fill/launch sequence is active".into())
    });
    let (status, ops) = run_vb_job(
        upload.clone(),
        gate,
        JobInterlock::detached(interlock.clone()),
        |_, _| {},
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Refused,
        "{}",
        status.message
    );
    assert!(ops.is_empty(), "{ops:?}");
    assert_eq!(interlock.active(), None, "cleared on refusal");

    // Cancelled by the operator mid-transfer.
    let interlock = Arc::new(OtaInterlock::default());
    let (status, ops) = run_vb_job(
        upload.clone(),
        open_gate(),
        JobInterlock::detached(interlock.clone()),
        |id, p| {
            if p[0] == OTA_OP_CHUNK && u32::from_le_bytes(p[1..5].try_into().unwrap()) == 112 {
                cancel_update(id).unwrap();
            }
        },
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Cancelled,
        "{}",
        status.message
    );
    assert_eq!(ops.last(), Some(&OTA_OP_ABORT));
    assert!(!ops.contains(&OTA_OP_FINISH));
    assert_eq!(interlock.active(), None, "cleared on cancel");
}

#[tokio::test]
async fn the_state_clears_after_a_panic_or_a_dropped_task() {
    let interlock = Arc::new(OtaInterlock::default());
    let held = interlock.clone();
    let panicked = tokio::spawn(async move {
        let _engaged = held.engage(1, Board::ValveBoard);
        panic!("mock OTA task panic");
    })
    .await;
    assert!(panicked.is_err());
    assert_eq!(interlock.active(), None, "no stale latch after a panic");
    assert_eq!(interlock.refusal(Board::ValveBoard), None);

    let held = interlock.clone();
    let task = tokio::spawn(async move {
        let _engaged = held.engage(2, Board::ActuatorBoard);
        std::future::pending::<()>().await;
    });
    while interlock.active().is_none() {
        tokio::task::yield_now().await;
    }
    task.abort();
    assert!(task.await.is_err());
    assert_eq!(
        interlock.active(),
        None,
        "no stale latch after the task is dropped"
    );

    // A later job's guard is never cleared by an earlier one's.
    let first = interlock.engage(3, Board::ValveBoard);
    let second = interlock.engage(4, Board::ValveBoard);
    drop(first);
    assert_eq!(interlock.active(), Some((4, Board::ValveBoard)));
    drop(second);
    assert_eq!(interlock.active(), None);
}

#[tokio::test]
async fn a_safe_direction_mid_update_goes_out_and_cancels_it() {
    let _serial = TRANSFER_TESTS.lock().await;
    let state = idle_state().await;
    let router = Arc::new(command_router());
    let upload = delta(112 * 6);
    let (fence_state, fence_router) = (state.clone(), router.clone());
    let sent = Arc::new(AtomicBool::new(false));
    let sent_mock = sent.clone();
    let (status, ops) = run_vb_job(
        upload,
        open_gate(),
        JobInterlock::for_state(&state),
        move |_, p| {
            if p[0] == OTA_OP_CHUNK && u32::from_le_bytes(p[1..5].try_into().unwrap()) == 224 {
                // Mid-update: the operator opens the Dump (safe) and Pilot (refused).
                sent_mock.store(
                    send(&fence_state, &fence_router, valve(), V::DumpOpen as u8)
                        && !send(&fence_state, &fence_router, valve(), V::PilotOpen as u8),
                    Ordering::SeqCst,
                );
            }
        },
    )
    .await;
    assert!(
        sent.load(Ordering::SeqCst),
        "the safe direction went out, the open was refused"
    );
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Cancelled,
        "{}",
        status.message
    );
    assert!(
        status.message.contains("safe-direction"),
        "{}",
        status.message
    );
    assert_eq!(ops.last(), Some(&OTA_OP_ABORT));
    assert!(!ops.contains(&OTA_OP_FINISH), "the board never resets");
    assert_eq!(state.ota_interlock.active(), None);
}

#[tokio::test]
async fn an_abort_mid_update_cancels_it() {
    let _serial = TRANSFER_TESTS.lock().await;
    let state = idle_state().await;
    let upload = delta(112 * 6);
    let abort_state = state.clone();
    let (status, ops) = run_vb_job(
        upload.clone(),
        open_gate(),
        JobInterlock::for_state(&state),
        move |_, p| {
            if p[0] == OTA_OP_CHUNK && u32::from_le_bytes(p[1..5].try_into().unwrap()) == 112 {
                // As the command endpoint does for ABORT: never waits.
                abort_state.manual_abort_intent.request();
            }
        },
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Cancelled,
        "{}",
        status.message
    );
    assert!(status.message.contains("ABORT"), "{}", status.message);
    assert_eq!(ops.last(), Some(&OTA_OP_ABORT));
    assert!(!ops.contains(&OTA_OP_FINISH));

    // A latched station Abort refuses the next update before BEGIN.
    let state = idle_state().await;
    state.set_abort_indicator_latched(true);
    let (status, ops) = run_vb_job(
        upload,
        open_gate(),
        JobInterlock::for_state(&state),
        |_, _| {},
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Refused,
        "{}",
        status.message
    );
    assert!(
        status.message.contains("Abort is latched"),
        "{}",
        status.message
    );
    assert!(ops.is_empty(), "{ops:?}");
    assert_eq!(state.ota_interlock.active(), None);
}

#[tokio::test]
async fn the_check_then_send_window_is_closed() {
    let _serial = TRANSFER_TESTS.lock().await;
    let state = idle_state().await;
    let router = Arc::new(command_router());

    // 1. Between the last gate check and FINISH (and while FINISH is out),
    // an operator valve command and a sequence start are refused.
    let (fence_state, fence_router) = (state.clone(), router.clone());
    let refused = Arc::new(Mutex::new(Vec::new()));
    let record = refused.clone();
    let gate_state = state.clone();
    let gate: OtaGate = Arc::new(move || ota_refusal(&gate_state));
    let (status, ops) = run_vb_job(
        delta(112 * 3),
        gate,
        JobInterlock::for_state(&state),
        move |_, p| {
            if p[0] == OTA_OP_FINISH {
                record.lock().unwrap().push((
                    !send(&fence_state, &fence_router, valve(), V::PilotOpen as u8),
                    crate::gse::handle_command(&fence_state, &TelemetryCommand::ValveSelfTest)
                        && !fence_state.gse.lock().unwrap().engine.active(),
                ));
            }
        },
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert_eq!(ops.last(), Some(&OTA_OP_FINISH));
    assert_eq!(*refused.lock().unwrap(), vec![(true, true)]);

    // 2. A command holding its admission (checked, not yet queued) finishes
    // before an update can begin; the update waits for it.
    let interlock = Arc::new(OtaInterlock::default());
    let admission = interlock.admit_controller(valve()).unwrap();
    let engaging = interlock.clone();
    let engage = std::thread::spawn(move || {
        let engaged = engaging.engage(9, Board::ValveBoard);
        std::mem::forget(engaged);
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !engage.is_finished(),
        "the update waited for the admitted command"
    );
    drop(admission);
    engage.join().unwrap();
    assert!(
        interlock.admit_controller(valve()).is_err(),
        "after it: refused"
    );

    // 3. A sequence start holding the dispatch gate is admitted whole before
    // the update state is set; engaging waits for the gate.
    let job = JobInterlock::for_state(&state);
    let (inside, release) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let holder = std::thread::spawn(move || {
        crate::gse::with_dispatch_gate_within(Duration::from_secs(5), || {
            inside.0.send(()).unwrap();
            release.1.recv().unwrap();
        })
        .expect("gate");
    });
    inside.1.recv().unwrap();
    let engaging = job.clone();
    let engage =
        std::thread::spawn(move || engaging.engage(10, Board::ValveBoard).map(std::mem::forget));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !engage.is_finished(),
        "the update waited for the dispatch gate"
    );
    assert_eq!(state.ota_interlock.active(), None);
    release.0.send(()).unwrap();
    holder.join().unwrap();
    engage
        .join()
        .unwrap()
        .expect("engaged once the gate was free");
    assert_eq!(state.ota_interlock.active(), Some((10, Board::ValveBoard)));
}

#[tokio::test]
async fn launch_and_abort_never_take_the_interlock_lock() {
    let state = idle_state().await;
    // The test holds the write lock, as an update being engaged does. A
    // command that read the lock would wait for it.
    let held = state.ota_interlock.hold_write_for_test();
    let probe = state.clone();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let answers = [
            TelemetryCommand::Abort,
            TelemetryCommand::Launch,
            TelemetryCommand::GroundStationLaunch,
        ]
        .map(|cmd| {
            command_refusal(&probe, &cmd).is_none()
                && sequence_start_refusal(&probe, &cmd).is_none()
        });
        let fc = matches!(
            probe
                .ota_interlock
                .admit_controller(crate::telemetry_schema::data_type("FLIGHT_COMMAND")),
            Ok(None)
        );
        let _ = done.send((answers, fc));
    });
    let (answers, fc) = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("ABORT, Launch and FC commands never wait for the interlock");
    assert_eq!(answers, [true; 3]);
    assert!(fc);
    // A covered command does read it (so the check above can tell).
    let probe = state.clone();
    let (done, finished) = std::sync::mpsc::channel();
    let pilot = std::thread::spawn(move || {
        let _ = done.send(command_refusal(&probe, &TelemetryCommand::Pilot));
    });
    assert!(finished.recv_timeout(Duration::from_millis(200)).is_err());
    drop(held);
    assert_eq!(
        finished.recv_timeout(Duration::from_secs(10)).unwrap(),
        None
    );
    pilot.join().unwrap();
}

#[tokio::test]
async fn a_safe_direction_during_finish_is_reported_as_a_warning() {
    let _serial = TRANSFER_TESTS.lock().await;
    let interlock = Arc::new(OtaInterlock::default());
    let noted = interlock.clone();
    let (status, ops) = run_vb_job(
        delta(112 * 2),
        open_gate(),
        JobInterlock::detached(interlock.clone()),
        move |_, p| {
            if p[0] == OTA_OP_FINISH {
                // After the last check: the safe direction goes out anyway.
                noted.note_safing(valve());
            }
        },
    )
    .await;
    assert_eq!(ops.last(), Some(&OTA_OP_FINISH));
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert!(
        status.message.contains(
            "Warning: a safe-direction command was sent to the Valve Board while FINISH was committing"
        ),
        "{}",
        status.message
    );
    assert!(
        status
            .notes
            .iter()
            .any(|note| note.ends_with("during FINISH")),
        "{:?}",
        status.notes
    );
    assert_eq!(interlock.active(), None);
}

#[tokio::test]
async fn an_ab_update_is_refused_while_a_retraction_moves() {
    let state = idle_state().await;
    let job = JobInterlock::for_state(&state);
    drop(
        job.engage(1, Board::ActuatorBoard)
            .expect("no retraction: engaged"),
    );
    crate::actuator_plumbing::observe_active_retraction_for_test(&state);
    assert!(crate::actuator_plumbing::retract_motion_active(&state));
    let refusal = job
        .engage(2, Board::ActuatorBoard)
        .err()
        .expect("refused while the retraction moves");
    assert!(refusal.contains("retraction"), "{refusal}");
    assert_eq!(state.ota_interlock.active(), None);
    // The Valve Board is not driven by it.
    drop(job.engage(3, Board::ValveBoard).expect("VB engaged"));
}

#[tokio::test]
async fn auto_cold_flow_is_refused_while_the_vb_or_ab_updates() {
    use tower::ServiceExt;
    let state = idle_state().await;
    let start = |state: Arc<crate::state::AppState>| async move {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/gse/cold-flow/start")
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let response = crate::gse::routes()
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    };
    // No update: the request goes on to authentication.
    let (status, body) = start(state.clone()).await;
    assert!(!body.contains("firmware update"), "{status} {body}");
    for board in [Board::ValveBoard, Board::ActuatorBoard] {
        let engaged = state.ota_interlock.engage(12, board);
        let (status, body) = start(state.clone()).await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert!(
            body.starts_with("AutoColdFlow refused: a firmware update"),
            "{body}"
        );
        assert!(!crate::gse::cold_flow::active(&state));
        drop(engaged);
    }
}

#[tokio::test]
async fn a_pending_abort_refuses_an_update_before_begin() {
    let _serial = TRANSFER_TESTS.lock().await;
    let state = idle_state().await;
    // Requested before the job is admitted, not yet published or latched.
    state.manual_abort_intent.request();
    assert!(!state.abort_indicator_latched());
    let (status, ops) = run_vb_job(
        delta(112),
        open_gate(),
        JobInterlock::for_state(&state),
        |_, _| {},
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Refused,
        "{}",
        status.message
    );
    assert!(
        status.message.contains("an ABORT is pending"),
        "{}",
        status.message
    );
    assert!(ops.is_empty(), "{ops:?}");
}
