//! The launch lock together with the fill safety: what the lock refuses
//! (Start fill, Continue fill, the nitrogen test) leaves `filled` as it was;
//! the 8.9 kg close and the automatic zero's refusal are the same with and
//! without the lock; the station's own Nitrous close is not a command by
//! hand, so the lock does not refuse it. Production command worker, an actual
//! SDK link to synthetic boards; nothing reaches hardware.
use super::*;
use crate::launch_lock::SEQUENCE_REASON;
use crate::rocket_commands::ActuatorBoardCommands as A;
use tokio::sync::mpsc;

struct Rig {
    state: Arc<AppState>,
    peer: Arc<sedsnet::router::Router>,
    sent: super::tests::TestCommands,
    tx: mpsc::Sender<TelemetryCommand>,
    worker: tokio::task::JoinHandle<crate::telemetry_task::TelemetryShutdownOutcome>,
    _db_tx: mpsc::Sender<crate::telemetry_db::DbQueueItem>,
}

/// The fill safety tests' station with the production command worker on its
/// queue (the mass lock's automatic close goes to that queue too).
async fn rig() -> Rig {
    let (mut state, sent, peer) = super::tests::button_test_state().await;
    let (tx, rx) = mpsc::channel(64);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx.clone();
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    state.set_umbilical_valve_state(A::NitrogenOpen as u8, false);
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .assume_watched_for_test();
    let (db_tx, db_rx) = mpsc::channel(8);
    let router = state.topology_router.get().unwrap().clone();
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    Rig {
        state,
        peer,
        sent,
        tx,
        worker,
        _db_tx: db_tx,
    }
}

impl Rig {
    async fn stop(self) {
        self.state.request_shutdown();
        drop(self.tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), self.worker)
            .await
            .unwrap()
            .unwrap();
    }
    fn queued(&self, command: TelemetryCommand) -> TelemetryCommand {
        TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            launch_revision: crate::board_abort::capture_launch_revision_named(
                &self.state,
                crate::sequences::command_name(&command),
            ),
            plumbing_origin: None,
            generation: automatic_generation(&self.state),
            command: Box::new(command),
        }
    }
    /// `tests::pump_test_link`, but the command worker services the same
    /// station router at the same time: a pass it finds busy is retried.
    fn pump(&self) {
        let station = self.state.topology_router.get().unwrap();
        for _ in 0..20 {
            let _ = self.peer.process_all_queues_with_timeout(0);
            let _ = station.process_all_queues_with_timeout(0);
        }
    }
    fn filled(&self) -> bool {
        self.state.gse.lock().unwrap().mass_lock.filled()
    }
    fn nitrous_closes(&self) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, bytes)| {
                kind == "ACTUATOR_COMMAND" && bytes.first().is_some_and(|b| b & 0x7f == CLOSE[4])
            })
            .count()
    }
    fn opens(&self) -> usize {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, bytes)| {
                let i = if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 };
                bytes.first().is_some_and(|b| OPEN[i].contains(&(b & 0x7f)))
            })
            .count()
    }
    fn notified(&self, text: &str) -> bool {
        self.state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains(text))
    }
}

async fn until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    done()
}

/// Start fill, Continue fill and the nitrogen test pressed during the launch:
/// the lock refuses them with its reason, and `filled` (either way), the
/// nitrogen test's passes and the valves stay as they were, through station
/// ticks after the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sequences_the_launch_lock_refuses_leave_filled_as_it_was() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "sequences_the_launch_lock_refuses_leave_filled_as_it_was",
    ) {
        return;
    }
    for initially in [false, true] {
        let rig = rig().await;
        let state = rig.state.clone();
        state
            .gse
            .lock()
            .unwrap()
            .mass_lock
            .set_filled_for_test(initially);
        let (phase, passes) = {
            let rt = state.gse.lock().unwrap();
            (rt.engine.status.phase, rt.engine.nitrogen_passes())
        };
        let zero_refusal = fill_zero::automatic_zero_refusal(&state);
        // The Launch handed to the network: the lock holds.
        drop(crate::launch_lock::sent(&state));
        assert!(crate::launch_lock::active(&state));
        for cmd in [
            TelemetryCommand::StartFill,
            TelemetryCommand::ContinueFillSequence,
            TelemetryCommand::NitrogenTest,
        ] {
            assert_eq!(
                crate::launch_lock::command_refusal(&state, &cmd),
                Some(SEQUENCE_REASON),
                "{cmd:?}"
            );
            assert!(!state.is_command_allowed(&cmd), "{cmd:?}");
        }
        // Through the worker, as the app sends them (a fill is a recorded fill).
        let origin = crate::fill_recording::Captured::capture(&state).bind(
            crate::fill_recording::Authority::Physical {
                current: Arc::new(|| true),
            },
            None,
        );
        rig.tx
            .send(TelemetryCommand::FillWithRecording { origin })
            .await
            .unwrap();
        for cmd in [
            TelemetryCommand::ContinueFillSequence,
            TelemetryCommand::NitrogenTest,
        ] {
            rig.tx.send(rig.queued(cmd)).await.unwrap();
        }
        for name in ["StartFill", "ContinueFillSequence", "NitrogenTest"] {
            let expected = format!("{name} not sent: {SEQUENCE_REASON}");
            assert!(
                until(|| rig.notified(&expected)).await,
                "{expected}: {:?}",
                state.notifications_snapshot()
            );
        }
        for _ in 0..5 {
            tick(&state, true);
            rig.pump();
        }
        assert_eq!(rig.filled(), initially, "filled stays {initially}");
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.engine.status.phase, phase);
            assert_eq!(rt.engine.nitrogen_passes(), passes);
        }
        assert_ne!(
            state.get_pending_umbilical_valve_state(A::NitrousOpen as u8),
            Some(true)
        );
        assert_eq!(rig.opens(), 0, "{:?}", rig.sent.lock().unwrap());
        // The automatic zero's refusal is the same as before the lock.
        assert_eq!(fill_zero::automatic_zero_refusal(&state), zero_refusal);
        if initially {
            assert!(
                zero_refusal.is_some(),
                "a filled tank refuses the automatic zero"
            );
        }
        rig.stop().await;
    }
}

/// The 8.9 kg close of a Nitrous left open: with the lock (the Launch handed
/// to the network, before any acceptance) exactly as without it, one close
/// through the command worker, never refused by the lock; the operator's own
/// Nitrous close stays locked. The automatic zero's refusal does not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_limit_closes_nitrous_through_the_launch_lock_as_without_it() {
    // The modes of the fill mass limit's own close tests (fill_safety_tests).
    crate::mode_suite!(Normal, TestFire, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "the_limit_closes_nitrous_through_the_launch_lock_as_without_it",
    ) {
        return;
    }
    let mut seen = Vec::new();
    for locked in [false, true] {
        let rig = rig().await;
        let state = rig.state.clone();
        let zero_refusal = fill_zero::automatic_zero_refusal(&state);
        if locked {
            drop(crate::launch_lock::sent(&state));
            assert!(crate::launch_lock::active(&state));
            assert!(!state.is_command_allowed(&TelemetryCommand::NitrousClose));
        }
        // The worker's own check of the station's close: it dispatches it as
        // a NitrousClose (`telemetry_task::command_at_dispatch`), checked
        // without the launch lock (`main_loop`).
        let automatic_allowed = state.is_automatic_close_allowed(&TelemetryCommand::NitrousClose);
        assert!(automatic_allowed, "locked: {locked}");
        assert_eq!(fill_zero::automatic_zero_refusal(&state), zero_refusal);
        let mut now = 10_000;
        for _ in 0..20 {
            {
                let mut rt = state.gse.lock().unwrap();
                rt.test_now_ms = Some(now);
                rt.observe_valve(A::NitrousOpen as u8, true);
                for _ in 0..mass_lock::TRIP_COUNT {
                    rt.mass_lock
                        .observe(now, Some(9.0 + (now % 7) as f32 * 0.001));
                }
            }
            let input = state.gse.lock().unwrap().input(true, true);
            mass_lock::tick(&state, input);
            until(|| {
                rig.pump();
                rig.nitrous_closes() > 0 || rig.notified("not sent")
            })
            .await;
            now += 200;
        }
        assert!(state.gse.lock().unwrap().mass_lock.locked());
        assert!(
            !rig.notified("not sent"),
            "{:?}",
            state.notifications_snapshot()
        );
        // Nitrous was open at the limit: the tank holds nitrous, so the
        // automatic zero is refused, with or without the lock.
        assert!(rig.filled());
        assert!(fill_zero::automatic_zero_refusal(&state).is_some());
        seen.push((rig.nitrous_closes(), rig.filled(), automatic_allowed));
        rig.stop().await;
    }
    assert_eq!(seen[0].0, 1, "without the lock: one close; {seen:?}");
    assert_eq!(seen[1], seen[0], "the same with the lock");
}
