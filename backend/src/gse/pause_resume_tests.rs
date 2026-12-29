//! Pause, resume and cancel of every engine-owned sequence over the routed
//! SDK command path. Valve reports follow the commands the peer actually
//! received; a simple tank model supplies pressure and mass.
use super::tests::{TestCommands, button_test_state, pump_test_link};
use super::*;
use crate::sequence_progress::Outcome;

struct Plant {
    state: Arc<AppState>,
    sent: TestCommands,
    peer: Arc<sedsnet::router::Router>,
    valves: [bool; 5],
    consumed: usize,
    elapsed: u64,
    pressure: f32,
    mass: f32,
    /// Closed-tank pressure loss per step (a leak).
    leak: f32,
    /// Nitrous mass gain per step while Nitrous is open.
    flow: f32,
    /// What the 50 kg cell sends instead of the mass (a railed cell).
    cell: Option<f32>,
    /// Simulated time per step. The station's sequence loop ticks every
    /// 200 ms; most cases step faster.
    step_ms: u64,
    path: std::path::PathBuf,
}
impl Drop for Plant {
    fn drop(&mut self) {
        if !crate::runtime_mode::is_hitl() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
impl Plant {
    async fn new() -> Self {
        let (state, sent, peer) = button_test_state().await;
        Self::from_station(state, sent, peer)
    }
    async fn holdable() -> (Self, crate::core_busy::hold::Holdable) {
        let (state, sent, peer, core) = super::tests::button_test_state_holdable().await;
        (Self::from_station(state, sent, peer), core)
    }
    fn from_station(
        state: Arc<AppState>,
        sent: TestCommands,
        peer: Arc<sedsnet::router::Router>,
    ) -> Self {
        let path = std::env::temp_dir().join(format!("gse-pause-{}.json", rand::random::<u128>()));
        let plant = Self {
            state,
            sent,
            peer,
            valves: gse_sequence::RELIEVED,
            consumed: 0,
            elapsed: 3000,
            pressure: 0.0,
            mass: 0.0,
            leak: 0.0,
            flow: 0.5,
            cell: None,
            step_ms: 100,
            path,
        };
        plant.refresh_boards();
        let mut targets = plant.state.fill_targets_snapshot();
        targets.nitrous.target_mass_kg = 8.0;
        targets.nitrous.target_pressure_psi = 750.0;
        plant.state.set_fill_targets(targets);
        {
            let mut rt = plant.state.gse.lock().unwrap();
            rt.test_now_ms = Some(plant.elapsed);
            rt.engine.config.dry_self_test_confirmed = true;
            rt.engine.config.nitrogen_target_psi = 120.0;
            if !crate::runtime_mode::is_hitl() {
                let (_, key) = operational_policy_topology_key(&plant.state);
                rt.operational.path = Some(plant.path.clone());
                rt.operational.topology(0, true, key.clone());
                rt.operational.topology(3000, true, key);
                rt.operational.startup_configured = true;
            }
        }
        plant.interlock();
        plant.observe();
        plant
    }
    fn interlock(&self) {
        let mut policy = self.state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        self.state.set_action_policy(policy);
    }
    fn refresh_boards(&self) {
        for board in [
            crate::types::Board::GatewayBoard,
            crate::types::Board::ValveBoard,
            crate::types::Board::ActuatorBoard,
            crate::types::Board::DaqBoard,
        ] {
            self.state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
    }
    fn observe(&self) {
        let mut rt = self.state.gse.lock().unwrap();
        for (key, open) in KEYS.into_iter().zip(self.valves) {
            rt.observe_valve(key, open);
        }
        rt.observe_pressure(Some(self.pressure));
        rt.observe_mass(Some(self.mass));
        // The 50 kg cell, which the fill mass limit reads.
        let now = rt.now();
        // A live cell is never exactly still (an exact repeat is frozen).
        let noise = (self.elapsed / self.step_ms.max(1) % 7) as f32 * 0.0001;
        rt.mass_lock
            .observe(now, Some(self.cell.unwrap_or(self.mass + noise)));
    }
    /// Commands the peer received since the last call, as (valve, open).
    fn receive(&mut self) -> Vec<(usize, bool)> {
        pump_test_link(&self.state, &self.peer);
        let commands = self.sent.lock().unwrap();
        let mut received = Vec::new();
        for (kind, bytes) in &commands[self.consumed..] {
            assert_eq!(bytes.len(), 1);
            assert_ne!(bytes[0] & 0x80, 0, "automatic provenance survives the wire");
            let command = bytes[0] & 0x7f;
            let candidates = if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 };
            let index = candidates
                .into_iter()
                .find(|&i| command == OPEN[i] || command == CLOSE[i])
                .expect("only GSE valves are actuated");
            self.valves[index] = command == OPEN[index];
            received.push((index, self.valves[index]));
        }
        self.consumed = commands.len();
        received
    }
    fn step(&mut self) -> Vec<(usize, bool)> {
        let received = self.receive();
        self.elapsed += self.step_ms;
        self.refresh_boards();
        if self.valves[1] || self.valves[2] {
            self.pressure = (self.pressure - 20.0).max(0.0);
        } else if self.valves[3] {
            self.pressure += 4.0;
        } else {
            self.pressure = (self.pressure - self.leak).max(0.0);
        }
        if self.valves[4] {
            let target = self.state.fill_targets_snapshot().nitrous.target_mass_kg;
            let config = self.state.gse.lock().unwrap().engine.config.clone();
            self.mass = (self.mass + self.flow).min(target + config.fill_overfill_kg);
        }
        self.state.gse.lock().unwrap().test_now_ms = Some(self.elapsed);
        self.observe();
        tick(&self.state, true);
        // The operator's Dump choice at a passed nitrogen-test hold.
        let hold = {
            let rt = self.state.gse.lock().unwrap();
            rt.engine.status.phase == Phase::Paused
                && rt.engine.test_hold() == Some(&gse_sequence::TestHold::Passed)
        };
        if hold {
            let _dispatch = dispatch_gate();
            dump_test_hold_under_dispatch(&self.state).unwrap();
        }
        let rt = self.state.gse.lock().unwrap();
        assert_ne!(
            rt.engine.status.phase,
            Phase::Fault,
            "{}",
            rt.engine.status.message
        );
        received
    }
    /// Steps until `done`, returning every command received on the way.
    fn until(&mut self, done: impl Fn(&Runtime) -> bool) -> Vec<(usize, bool)> {
        let mut received = Vec::new();
        for _ in 0..3000 {
            if done(&self.state.gse.lock().unwrap()) {
                return received;
            }
            received.extend(self.step());
        }
        let rt = self.state.gse.lock().unwrap();
        panic!(
            "plant did not reach the condition: {:?} {}",
            rt.engine.status.phase, rt.engine.status.message
        );
    }
    fn phase(&self) -> Phase {
        self.state.gse.lock().unwrap().engine.status.phase
    }
    fn outcome(&self) -> Option<Outcome> {
        progress::flush(&self.state);
        self.state
            .gse
            .lock()
            .unwrap()
            .progress
            .current()
            .map(|s| s.outcome)
    }
    fn controls(&self) -> crate::sequence_progress::RunControls {
        progress::controls(&self.state).expect("current run controls")
    }
    fn key(&self) -> crate::sequence_progress::RunKey {
        self.state
            .gse
            .lock()
            .unwrap()
            .progress
            .current()
            .unwrap()
            .key
            .clone()
    }
    /// The same path the pause endpoint takes after HTTP authorization.
    fn pause(&mut self) -> Vec<(usize, bool)> {
        let controls = self.controls();
        assert!(controls.pause.allowed, "{:?}", controls.pause);
        assert!(!controls.resume.allowed);
        // Deliver whatever the sequence queued before the operator pressed Pause.
        self.receive();
        assert!(handle_command(&self.state, &TelemetryCommand::PauseFill));
        assert_eq!(self.phase(), Phase::PauseSetup);
        let received = self.until(|rt| rt.engine.status.phase == Phase::Paused);
        // One more step delivers fresh closed reports for the confirmation.
        self.step();
        assert_eq!(self.valves, gse_sequence::CLOSED);
        assert!(
            received.iter().all(|(_, open)| !open),
            "pause never opens: {received:?}"
        );
        assert!(
            received.first().is_some_and(|(i, _)| *i >= 3),
            "supplies close first: {received:?}"
        );
        assert_eq!(self.outcome(), Some(Outcome::Paused));
        received
    }
    fn resume(&mut self) {
        let controls = self.controls();
        assert!(controls.resume.allowed, "{:?}", controls.resume);
        assert!(!controls.pause.allowed);
        let _dispatch = dispatch_gate();
        let kind = self
            .state
            .gse
            .lock()
            .unwrap()
            .progress
            .current()
            .unwrap()
            .kind;
        if kind == crate::sequence_progress::Kind::Fill {
            handle_command_inner(&self.state, &TelemetryCommand::StartFill, None, None);
        } else {
            resume_test_under_dispatch(&self.state).unwrap();
        }
    }
}
fn operational_policy_topology_key(state: &AppState) -> (bool, String) {
    let Some(router) = state.topology_router.get() else {
        return (false, String::new());
    };
    let snapshot = router.export_topology();
    let mut keys: Vec<_> = snapshot
        .routes
        .iter()
        .filter(|side| {
            ["VALVE_BOARD", "ACTUATOR_BOARD"].iter().any(|name| {
                side.reachable_endpoints
                    .contains(&crate::telemetry_schema::endpoint(name))
            })
        })
        .map(|side| {
            let mut endpoints: Vec<_> = side
                .reachable_endpoints
                .iter()
                .map(|e| e.as_str().to_string())
                .collect();
            endpoints.sort();
            format!("{}:{endpoints:?}", side.side_id)
        })
        .collect();
    keys.sort();
    (true, keys.join("|"))
}

#[tokio::test]
async fn routed_self_test_nitrogen_and_fill_pause_resume_then_complete() {
    let mut plant = Plant::new().await;
    // Valve self-test: pause on the dump valve's dwell, resume there.
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| {
        rt.engine.status.phase == Phase::SelfHold
            && rt
                .engine
                .progress_observation(rt.input(true, true))
                .self_index
                == 2
    });
    let key = plant.key();
    plant.pause();
    assert_eq!(plant.key(), key, "pause keeps the same run");
    plant.resume();
    let resumed = plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(
        !resumed.contains(&(0, true)),
        "the pilot already passed and is not re-tested"
    );
    assert!(
        resumed.contains(&(2, false)),
        "the interrupted dump valve is re-tested"
    );
    plant.step();
    assert_eq!(plant.outcome(), Some(Outcome::Passed));

    // Nitrogen test: pause while raising the second step, resume at that step.
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| {
        let view = rt.engine.progress_observation(rt.input(true, true));
        view.phase == Phase::Raising && view.nitrogen_step_index == 1
    });
    plant.step();
    plant.step();
    let key = plant.key();
    let held = plant.pressure;
    plant.pause();
    assert!(
        plant.pressure >= held,
        "pause holds pressure: nothing vents"
    );
    let controls = plant.controls();
    assert!(controls.cancel.allowed, "{:?}", controls.cancel);
    let envelope = progress::envelope(&plant.state);
    assert_eq!(
        envelope["controls"][0]["resume"]["allowed"], true,
        "{envelope}"
    );
    assert_eq!(envelope["controls"][0]["pause"]["allowed"], false);
    assert!(
        envelope["controls"][0]["pause"]["reason"]
            .as_str()
            .unwrap()
            .contains("paused")
    );
    // Fill can never start from a paused test.
    assert!(
        !plant.state.is_command_allowed(&TelemetryCommand::StartFill)
            || crate::runtime_mode::is_hitl()
    );
    plant.resume();
    assert_eq!(plant.phase(), Phase::NitrogenSetup);
    plant.until(|rt| rt.engine.status.phase == Phase::Raising);
    assert_eq!(
        plant
            .state
            .gse
            .lock()
            .unwrap()
            .engine
            .progress_observation(Inputs {
                now_ms: 0,
                pressure: None,
                valves: [None; 5],
                interlock: true,
                prelaunch: true
            })
            .nitrogen_step_index,
        1
    );
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    assert_eq!(plant.key(), key);
    plant.step();
    assert_eq!(plant.outcome(), Some(Outcome::Passed));

    // Fill: pause mid-fill, resume through the existing Fill path.
    // The dry self-test's nitrous dwell moved no liquid.
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.fresh_mass(rt.now()).is_some_and(|m| m.value >= 2.0));
    plant.pause();
    let resume = plant.controls().resume;
    assert!(resume.allowed, "{resume:?}");
    plant.resume();
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.engine.status.phase == Phase::Paused && rt.fill_trim.is_none());
    plant.step();
    assert!(
        progress::controls(&plant.state).is_none(),
        "completed fill leaves no live run"
    );
}

/// The Actions-tab Fill pressed while the fill is paused and the SDK core is
/// held: the press is checked again once the router pass ends, never refused
/// as delivery-pending, and the paused fill then resumes.
#[tokio::test]
async fn start_fill_command_waits_out_a_held_sdk_core() {
    let (mut plant, core) = Plant::holdable().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.fresh_mass(rt.now()).is_some_and(|m| m.value >= 2.0));
    plant.pause();
    plant.receive();
    plant.step();
    assert_eq!(
        command_allowed(&plant.state, &TelemetryCommand::StartFill),
        Some(true)
    );
    let held = core.hold();
    assert_eq!(
        command_allowed(&plant.state, &TelemetryCommand::StartFill),
        Some(false)
    );
    assert!(
        command_gate_core_busy(&plant.state, &TelemetryCommand::StartFill),
        "a held core is not undelivered commands"
    );
    // The release and the retry window share the paused tokio clock, so the
    // release always lands inside the window, however loaded the host is.
    tokio::time::pause();
    let release = held.release_after_on_tokio_clock(std::time::Duration::from_millis(60));
    assert!(
        crate::web::command_allowed_waiting_out_core(&plant.state, &TelemetryCommand::StartFill)
            .await,
        "the same press is admitted once the core is free"
    );
    release.await.unwrap();
    tokio::time::resume();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
}

/// A held SDK core is not undelivered commands: the operator's Resume waits
/// out the router pass instead of being refused as delivery-pending.
#[tokio::test]
async fn resume_waits_out_a_held_sdk_core() {
    let (mut plant, core) = Plant::holdable().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| {
        rt.engine.status.phase == Phase::SelfHold
            && rt
                .engine
                .progress_observation(rt.input(true, true))
                .self_index
                == 2
    });
    plant.pause();
    assert!(plant.controls().resume.allowed);
    let key = plant.key();
    let held = core.hold();
    assert_eq!(
        resume_test_under_dispatch(&plant.state),
        Err(ROUTER_CORE_BUSY.to_string()),
        "a held core is not a pending delivery"
    );
    assert_eq!(plant.phase(), Phase::Paused);
    let release = held.release_after(std::time::Duration::from_millis(60));
    let kind = plant
        .state
        .gse
        .lock()
        .unwrap()
        .progress
        .current()
        .map(|s| s.kind);
    progress::resume_waiting_out_core(
        &plant.state,
        &key,
        LaunchAdmission::capture(&plant.state),
        kind,
    )
    .await
    .expect("the same Resume is admitted once the core is free");
    release.join().unwrap();
    let resumed = plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(
        resumed.contains(&(2, false)),
        "the interrupted dump valve is re-tested"
    );
}
#[tokio::test]
async fn routed_test_cancel_from_pause_relieves_and_ends_the_run() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::SelfHold);
    plant.pause();
    let cancel = plant.controls().cancel;
    assert!(cancel.allowed, "{cancel:?}");
    assert!(handle_command(&plant.state, &TelemetryCommand::CancelFill));
    let received = plant.until(|rt| rt.engine.status.phase == Phase::Cancelled);
    plant.step();
    assert_eq!(plant.valves, gse_sequence::RELIEVED);
    assert!(received.iter().all(|(i, open)| !open || [1, 2].contains(i)));
    assert_eq!(plant.outcome(), Some(Outcome::Cancelled));
    assert!(progress::controls(&plant.state).is_none());
}

#[tokio::test]
async fn resume_gate_reports_server_reasons_without_changing_outputs() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::SelfOpen);
    let controls = plant.controls();
    assert!(
        controls
            .resume
            .reason
            .unwrap()
            .contains("once the test is paused")
    );
    plant.pause();
    let before = plant.sent.lock().unwrap().len();
    // Stale valve reports: resume must wait for fresh closed confirmation.
    {
        let mut rt = plant.state.gse.lock().unwrap();
        rt.test_now_ms = Some(plant.elapsed + 5000);
    }
    let resume = plant.controls().resume;
    assert!(!resume.allowed);
    assert!(resume.reason.unwrap().contains("fresh"));
    assert!(resume_test_under_dispatch(&plant.state).is_err());
    plant.state.gse.lock().unwrap().test_now_ms = Some(plant.elapsed);
    // Lost interlock.
    let mut policy = plant.state.action_policy_snapshot();
    policy.key_enabled = false;
    plant.state.set_action_policy(policy);
    if !crate::runtime_mode::is_hitl() {
        let resume = plant.controls().resume;
        assert!(!resume.allowed);
        assert!(resume.reason.unwrap().contains("interlock"));
    }
    plant.interlock();
    pump_test_link(&plant.state, &plant.peer);
    assert_eq!(
        plant.sent.lock().unwrap().len(),
        before,
        "refused resumes emit nothing"
    );
    assert_eq!(plant.phase(), Phase::Paused);
    assert!(plant.controls().resume.allowed);
}

#[tokio::test]
async fn turbocharge_pause_ends_its_run_once_every_valve_is_confirmed_closed() {
    let (state, _sent, _peer) = button_test_state().await;
    let reserved = progress::reserve(&state).unwrap();
    let mut rt = state.gse.lock().unwrap();
    rt.test_now_ms = Some(1000);
    for key in KEYS {
        rt.observe_valve(key, false);
    }
    rt.observe_pressure(Some(0.0));
    let input = rt.input(true, true);
    rt.engine.status.phase = Phase::Turbocharge;
    rt.progress_start(
        Some(reserved),
        crate::sequence_progress::Kind::Turbocharge,
        input,
    );
    // Engine-owned ACK-gated closure, as handle_command does for PauseFill.
    rt.engine.status.phase = Phase::Filling;
    let effects = rt.engine.request(Action::PauseFill, input).unwrap();
    assert!(effects.valves.iter().all(|(_, open)| !open));
    rt.progress_observe(
        input,
        crate::sequence_progress_projection::Cause::PauseAccepted,
    );
    assert_eq!(rt.progress.current().unwrap().outcome, Outcome::Running);
    for step in 1..=10 {
        rt.test_now_ms = Some(1000 + step * 10);
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let input = rt.input(true, true);
        let _ = rt.engine.tick(input);
        rt.progress_observe(input, crate::sequence_progress_projection::Cause::Tick);
    }
    assert_eq!(rt.engine.status.phase, Phase::Paused);
    assert_eq!(rt.progress.current().unwrap().outcome, Outcome::Cancelled);
    drop(rt);
    progress::flush(&state);
    let envelope = progress::envelope(&state);
    let result = &envelope["terminal"][0];
    assert_eq!(result["outcome"], "cancelled", "{envelope}");
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("cannot resume")
    );
}

#[tokio::test]
async fn actions_tab_start_fill_resume_waits_for_sdk_command_retirement() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.fresh_mass(rt.now()).is_some_and(|m| m.value >= 2.0));
    plant.pause();
    plant.receive();
    // An earlier valve command still owned by the SDK.
    crate::telemetry_task::queue_automatic_controller_command(
        plant.state.topology_router.get().unwrap(),
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        CLOSE[3],
    )
    .unwrap();
    assert!(!commands_retired(&plant.state));
    assert_eq!(
        command_allowed(&plant.state, &TelemetryCommand::StartFill),
        Some(false)
    );
    let mut policy = plant.state.action_policy_snapshot();
    decorate_policy(&plant.state, &mut policy);
    let control = policy
        .controls
        .iter()
        .find(|c| c.cmd == "StartFill")
        .unwrap();
    assert!(!control.enabled);
    assert_eq!(control.disabled_reason.as_deref(), Some(RETIREMENT_PENDING));
    let resume = plant.controls().resume;
    assert_eq!(resume.reason.as_deref(), Some(RETIREMENT_PENDING));
    // The backend refuses the Actions-tab press itself, whatever the client shows.
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    assert_eq!(
        plant.phase(),
        Phase::Paused,
        "no resume while a command is pending"
    );
    assert_eq!(
        plant.state.gse.lock().unwrap().engine.status.message,
        RETIREMENT_PENDING
    );
    // Once delivered, StartFill resumes normally.
    plant.receive();
    assert!(commands_retired(&plant.state));
    plant.step();
    assert_eq!(
        command_allowed(&plant.state, &TelemetryCommand::StartFill),
        Some(true)
    );
    let mut policy = plant.state.action_policy_snapshot();
    decorate_policy(&plant.state, &mut policy);
    let control = policy
        .controls
        .iter()
        .find(|c| c.cmd == "StartFill")
        .unwrap();
    assert!(
        control.enabled && control.disabled_reason.is_none(),
        "{control:?}"
    );
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    assert_eq!(plant.phase(), Phase::FillSetup);
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
}

#[tokio::test]
async fn routed_nitrogen_leak_holds_pressure_until_dump_then_ends_at_zero() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    plant.step();
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Holding);
    plant.receive();
    plant.leak = 1.0;
    let commanded = plant.until(|rt| rt.engine.status.phase == Phase::Paused);
    plant.leak = 0.0;
    assert!(
        !commanded
            .iter()
            .any(|&(i, open)| open && (i == 1 || i == 2)),
        "a leak verdict never vents or dumps: {commanded:?}"
    );
    assert_eq!(plant.valves, gse_sequence::CLOSED);
    let held = plant.pressure;
    assert!(held > 10.0, "pressure is held for the leak search");
    {
        let rt = plant.state.gse.lock().unwrap();
        assert!(
            rt.engine
                .status
                .message
                .starts_with("Nitrogen test failed: ")
        );
        assert!(
            rt.engine
                .status
                .message
                .ends_with("Holding pressure for leak search. Dump when ready.")
        );
        if !crate::runtime_mode::is_hitl() {
            assert!(!rt.operational.saved.qualification.nitrogen_satisfied());
        }
    }
    for _ in 0..200 {
        plant.step();
    }
    assert_eq!(plant.phase(), Phase::Paused, "waits indefinitely");
    assert_eq!(plant.pressure, held);
    let controls = plant.controls();
    let choice = controls
        .hold_choice
        .clone()
        .expect("Dump / Cold flow prompt");
    assert!(choice.dump.allowed, "Dump is available: {:?}", choice.dump);
    assert!(controls.cancel.allowed, "Cancel is available");
    assert!(!controls.resume.allowed, "a leak verdict cannot resume");
    {
        let _dispatch = dispatch_gate();
        dump_test_hold_under_dispatch(&plant.state).unwrap();
    }
    // The same run stays open (its modal stays) until the tank is empty.
    plant.step();
    assert_eq!(
        plant.outcome(),
        Some(Outcome::Running),
        "Dump keeps the run open"
    );
    let dumped = plant.until(|rt| rt.engine.status.phase == Phase::Cancelled);
    assert!(dumped.contains(&(1, true)) && dumped.contains(&(2, true)));
    assert!(
        !dumped.contains(&(0, true)),
        "Dump never opens the main valve"
    );
    assert_eq!(plant.pressure, 0.0);
    plant.step();
    assert_eq!(plant.outcome(), Some(Outcome::Failed));
}

#[tokio::test]
async fn routed_cancel_at_the_nitrogen_hold_relieves_and_ends_the_run_at_once() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    plant.step();
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Holding);
    plant.receive();
    plant.leak = 1.0;
    plant.until(|rt| rt.engine.status.phase == Phase::Paused);
    plant.leak = 0.0;
    let held = plant.pressure;
    assert!(handle_command(&plant.state, &TelemetryCommand::CancelFill));
    let relieved = plant.until(|rt| rt.engine.status.phase == Phase::Cancelled);
    assert!(relieved.contains(&(1, true)) && relieved.contains(&(2, true)));
    assert!(
        !relieved.contains(&(0, true)),
        "Cancel never opens the main valve"
    );
    plant.step();
    assert!(
        plant.outcome().is_some_and(|o| o.terminal()),
        "the run ends: the modal can close"
    );
    assert!(progress::controls(&plant.state).is_none());
    assert!(
        plant.pressure < held,
        "dump and vent stay open after the run ends"
    );
    assert_eq!(plant.valves, gse_sequence::RELIEVED);
}

/// The current step's live watch row `id` from the published progress.
fn watch(state: &Arc<AppState>, id: &str) -> serde_json::Value {
    progress::flush(state);
    let envelope = progress::envelope(state);
    let run = &envelope["active"][0];
    let step = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == run["current_step"])
        .unwrap_or_else(|| panic!("no current step: {envelope}"));
    step["watch"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == id)
        .unwrap_or_else(|| panic!("no {id} watch: {step}"))
        .clone()
}

/// HITL fill (gse_flows sim): after "Fill mass settled within tolerance" the
/// station kept checking the fill's open vent/nitrous command and paused with
/// "Valve acknowledgement timed out in Paused: Vent open: opposite state
/// reported; Nitrous open: opposite state reported". The settled fill must
/// hold closed, past the 5 s acknowledgement deadline, without a fault.
#[tokio::test]
async fn hitl_settled_fill_holds_closed_past_the_valve_ack_deadline() {
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.engine.status.phase == Phase::Paused && rt.fill_trim.is_none());
    let settled = plant
        .state
        .gse
        .lock()
        .unwrap()
        .engine
        .status
        .message
        .clone();
    assert!(settled.contains("settled within tolerance"), "{settled}");
    for _ in 0..100 {
        plant.step();
    }
    let rt = plant.state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::Paused);
    assert_eq!(rt.engine.failure(), None, "{}", rt.engine.status.message);
    assert_eq!(rt.engine.status.message, settled);
    drop(rt);
    assert_eq!(plant.valves, gse_sequence::CLOSED);
}

/// Normal nitrogen test (gse_flows sim): Dump at the passed hold stayed in
/// progress for minutes with the tank at 0 psi and dump/vent open, and its
/// step's watch still showed the hold pressure and closed valves. At the
/// station's 200 ms tick the dump must follow the live tank and end.
#[tokio::test]
async fn nitrogen_dump_at_the_station_tick_rate_follows_the_tank_and_ends() {
    let mut plant = Plant::new().await;
    plant.step_ms = 200;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    // The plant presses Dump as soon as the passed hold is offered.
    plant.until(|rt| rt.engine.dumping_to_zero());
    let held = plant.pressure;
    assert!(held > 100.0, "{held}");
    while plant.pressure > 0.0 {
        plant.step();
    }
    plant.step();
    assert_eq!(plant.phase(), Phase::Dumping);
    assert_eq!(
        watch(&plant.state, "tank-pressure")["observed"],
        0.0,
        "the watch follows the tank"
    );
    for valve in ["board-output-1", "board-output-2"] {
        assert_eq!(
            watch(&plant.state, valve)["observed"],
            true,
            "{valve} watch follows the board"
        );
    }
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.step();
    assert_eq!(plant.outcome(), Some(Outcome::Passed));
}

/// The proximity lock's automatic pause: a confirmed in-range report during
/// a fill pauses it through the operator's Pause fill (the same closures),
/// nothing resumes by itself, and the resume stays refused while someone is
/// in range. An unknown device only warns.
#[tokio::test]
async fn proximity_in_range_pauses_a_fill_like_the_operator_and_never_resumes() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.mass = 0.0;
    plant.step();
    // Idle / passed test: an in-range device pauses nothing.
    crate::proximity_lock::test_support::lock_with_device(
        &plant.state,
        serde_json::json!({}),
        None,
    );
    crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
    assert_eq!(plant.phase(), Phase::Passed);
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.fresh_mass(rt.now()).is_some_and(|m| m.value >= 2.0));
    // Unknown (cannot tell): a warning, not a pause.
    crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
    assert_eq!(plant.phase(), Phase::Filling);
    // Confirmed in range: paused at once, exactly as Pause fill.
    plant.receive();
    crate::proximity_lock::test_support::lock_with_device(
        &plant.state,
        serde_json::json!({}),
        Some(true),
    );
    crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
    assert_eq!(plant.phase(), Phase::PauseSetup);
    let received = plant.until(|rt| rt.engine.status.phase == Phase::Paused);
    plant.step();
    assert_eq!(plant.valves, gse_sequence::CLOSED);
    assert!(received.iter().all(|(_, open)| !open), "{received:?}");
    assert_eq!(plant.outcome(), Some(Outcome::Paused));
    assert!(
        plant
            .state
            .proximity
            .audit()
            .iter()
            .any(|e| e.kind == crate::proximity_lock::AuditKind::AutoPaused
                && e.text.contains("Alex's iPhone")),
        "the pause is audited with the device"
    );
    // Never resumes by itself, and the resume is refused while in range.
    for _ in 0..20 {
        crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
        plant.step();
    }
    assert_eq!(plant.phase(), Phase::Paused);
    assert!(crate::proximity_lock::refusal(&plant.state, &TelemetryCommand::StartFill).is_some());
    for safing in [
        TelemetryCommand::PauseFill,
        TelemetryCommand::CancelFill,
        TelemetryCommand::Abort,
    ] {
        assert_eq!(crate::proximity_lock::refusal(&plant.state, &safing), None);
    }
}

/// With `auto_pause_fill` off, or while the lock is overridden, an in-range
/// report does not pause the fill.
#[tokio::test]
async fn proximity_auto_pause_follows_its_setting_and_the_override() {
    let mut plant = Plant::new().await;
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Idle);
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    crate::proximity_lock::test_support::lock_with_device(
        &plant.state,
        serde_json::json!({"auto_pause_fill": false}),
        Some(true),
    );
    crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
    assert_eq!(plant.phase(), Phase::Filling);
    crate::proximity_lock::test_support::lock_with_device(
        &plant.state,
        serde_json::json!({"auto_pause_fill": true}),
        Some(true),
    );
    crate::proximity_lock::start_override(
        &plant.state,
        &crate::proximity_lock::test_support::principal(true, "admin"),
        br#"{"minutes":5,"reason":"pad team filling","confirm":true}"#,
        std::time::Instant::now(),
    )
    .unwrap();
    crate::proximity_lock::apply_auto_pause(&plant.state, std::time::Instant::now());
    assert_eq!(plant.phase(), Phase::Filling);
}

/// A target above the fixed fill mass limit does not fill past 8.9 kg: the
/// run pauses with every valve closed, it is not a completed fill, and Start
/// fill stays refused while the tank is locked; with the ignore switch on the
/// fill goes on to its target (Rylan, msg182 and msg217).
#[tokio::test]
async fn the_fill_mass_limit_stops_a_fill_with_a_target_above_it() {
    for cutoff_on in [true, false] {
        let mut plant = Plant::new().await;
        for (cmd, done) in [
            (TelemetryCommand::ValveSelfTest, Phase::Idle),
            (TelemetryCommand::NitrogenTest, Phase::Passed),
        ] {
            assert!(handle_command(&plant.state, &cmd));
            plant.until(|rt| rt.engine.status.phase == done);
        }
        let mut targets = plant.state.fill_targets_snapshot();
        targets.nitrous.target_mass_kg = 12.0;
        plant.state.set_fill_targets(targets);
        plant.mass = 0.0;
        plant.step();
        assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
        plant.until(|rt| rt.engine.status.phase == Phase::Filling);
        plant.state.gse.lock().unwrap().ground_station_control = cutoff_on;
        // The fastest fill rate the station models: 0.47 kg/s, 100 ms steps.
        plant.flow = 0.047;
        plant.mass = 8.6;
        plant.step();
        assert_eq!(plant.phase(), Phase::Filling);
        plant.until(|rt| rt.engine.status.phase == Phase::Paused);
        // Stopped on the third reading in a row at or above the limit: at
        // most TRIP_COUNT steps of flow past it (0.14 kg here; 0.05 kg past
        // the first reading above at the 20 Hz the cell reports), and
        // nothing after the close.
        let most = mass_lock::FILL_MASS_LIMIT_KG + mass_lock::TRIP_COUNT as f32 * plant.flow;
        assert!(
            (mass_lock::FILL_MASS_LIMIT_KG..most + 1e-3).contains(&plant.mass),
            "{}",
            plant.mass
        );
        let stopped_at = plant.mass;
        plant.step();
        assert!(!plant.valves[4], "Nitrous closed");
        plant.step();
        assert_eq!(plant.mass, stopped_at, "no flow after the close");
        {
            let rt = plant.state.gse.lock().unwrap();
            assert!(rt.fill_trim.is_none(), "not a completed fill");
            assert!(rt.mass_lock.refuses_open());
            assert!(
                rt.engine.status.message.contains("fill mass limit"),
                "{}",
                rt.engine.status.message
            );
        }
        assert!(!plant.state.is_command_allowed(&TelemetryCommand::StartFill));
        // The ignore switch: the fill goes on past 8.9 kg.
        {
            let mut rt = plant.state.gse.lock().unwrap();
            let now = rt.now();
            assert!(rt.mass_lock.ignore(Some("op".into()), 1, now));
        }
        if cutoff_on {
            plant.resume();
            plant.until(|rt| rt.engine.status.phase == Phase::Filling);
            let before = plant.mass;
            for _ in 0..200 {
                if plant.mass > before {
                    break;
                }
                plant.step();
            }
            assert!(plant.mass > before, "the fill goes on with the switch on");
            assert_eq!(plant.phase(), Phase::Filling);
        }
    }
}

/// Review M3: the fill pause at the limit is the lock's own close. With the
/// close delivered and Nitrous still reading open while the valve moves, the
/// station sends no second (automatic) close.
#[tokio::test]
async fn the_limits_fill_pause_is_its_one_close() {
    let (mut state, sent, peer) = super::tests::button_test_state().await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    let mut plant = Plant::from_station(state, sent, peer);
    for (cmd, done) in [
        (TelemetryCommand::ValveSelfTest, Phase::Idle),
        (TelemetryCommand::NitrogenTest, Phase::Passed),
    ] {
        assert!(handle_command(&plant.state, &cmd));
        plant.until(|rt| rt.engine.status.phase == done);
    }
    let mut targets = plant.state.fill_targets_snapshot();
    targets.nitrous.target_mass_kg = 12.0;
    plant.state.set_fill_targets(targets);
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.mass = 8.3;
    let mut received =
        plant.until(|rt| matches!(rt.engine.status.phase, Phase::PauseSetup | Phase::Paused));
    assert!(plant.state.gse.lock().unwrap().mass_lock.locked());
    // The valve is slow: Nitrous reads open for another second after the
    // pause's close was delivered (SEDSnet idle again).
    for _ in 0..10 {
        received.extend(plant.receive());
        plant.valves[4] = true;
        plant.elapsed += plant.step_ms;
        plant.state.gse.lock().unwrap().test_now_ms = Some(plant.elapsed);
        plant.observe();
        tick(&plant.state, true);
    }
    received.extend(plant.receive());
    // The pause's own close reached the board, once; the lock sent none.
    let closes = received.iter().filter(|c| **c == (4, false)).count();
    assert_eq!(closes, 1, "{received:?}");
    let automatic = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|c| matches!(c, TelemetryCommand::AutomaticNitrousClose { .. }))
        .count();
    assert_eq!(automatic, 0, "no second close after the pause's own");
}

/// Rylan, msg559: a railed or stuck 50 kg cell is not a reading. A running
/// fill whose limit can no longer be watched pauses with every valve closed.
#[tokio::test]
async fn a_fill_pauses_when_its_limit_can_no_longer_be_watched() {
    for railed in [true, false] {
        let mut plant = Plant::new().await;
        for (cmd, done) in [
            (TelemetryCommand::ValveSelfTest, Phase::Idle),
            (TelemetryCommand::NitrogenTest, Phase::Passed),
        ] {
            assert!(handle_command(&plant.state, &cmd));
            plant.until(|rt| rt.engine.status.phase == done);
        }
        plant.flow = 0.02;
        plant.mass = 0.0;
        plant.step();
        assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
        plant.until(|rt| rt.engine.status.phase == Phase::Filling);
        for _ in 0..5 {
            plant.step();
        }
        assert_eq!(plant.phase(), Phase::Filling);
        // Railed (out of range) or stuck (the same exact value).
        plant.cell = Some(if railed { 1.0e6 } else { 3.25 });
        plant.until(|rt| rt.engine.status.phase == Phase::Paused);
        let rt = plant.state.gse.lock().unwrap();
        assert!(
            rt.engine.status.message.contains("cannot be watched"),
            "{}",
            rt.engine.status.message
        );
        assert!(!rt.mass_lock.locked(), "not a trip");
    }
}

/// Review H1: a fill does not start, or resume, on a frozen 50 kg cell; with
/// the ignore switch on it does, and when the switch goes off mid-fill the
/// fill pauses at once (no "was watched before" precondition).
#[tokio::test]
async fn a_fill_on_a_frozen_cell_does_not_start_or_resume_and_pauses_without_the_switch() {
    let mut plant = Plant::new().await;
    for (cmd, done) in [
        (TelemetryCommand::ValveSelfTest, Phase::Idle),
        (TelemetryCommand::NitrogenTest, Phase::Passed),
    ] {
        assert!(handle_command(&plant.state, &cmd));
        plant.until(|rt| rt.engine.status.phase == done);
    }
    plant.flow = 0.02;
    plant.mass = 0.0;
    plant.cell = Some(3.25);
    plant.until(|rt| rt.mass_lock.frozen(rt.now()));
    assert_eq!(
        command_refusal_reason(&plant.state, &TelemetryCommand::StartFill).as_deref(),
        Some(mass_lock::START_FROZEN)
    );
    handle_command(&plant.state, &TelemetryCommand::StartFill);
    for _ in 0..10 {
        plant.step();
    }
    assert!(
        !matches!(plant.phase(), Phase::FillSetup | Phase::Filling),
        "no fill on a frozen cell"
    );
    {
        let mut rt = plant.state.gse.lock().unwrap();
        assert!(mass_lock::ignore_available(&rt), "the switch is the way");
        let now = rt.now();
        assert!(rt.mass_lock.ignore(Some("op".into()), 1, now));
    }
    assert!(plant.state.is_command_allowed(&TelemetryCommand::StartFill));
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    for _ in 0..5 {
        plant.step();
    }
    assert_eq!(plant.phase(), Phase::Filling, "the switch lets it fill");
    // The switch goes off: the fill pauses.
    plant.state.gse.lock().unwrap().mass_lock.end_ignore();
    plant.until(|rt| rt.engine.status.phase == Phase::Paused);
    let message = plant
        .state
        .gse
        .lock()
        .unwrap()
        .engine
        .status
        .message
        .clone();
    assert!(message.contains("cannot be watched"), "{message}");
    // Resume is refused with the reason while the cell stays frozen.
    let controls = plant.controls();
    assert!(!controls.resume.allowed);
    assert_eq!(
        controls.resume.reason.as_deref(),
        Some(mass_lock::START_FROZEN)
    );
}

/// Review M3, the real flow: a valve self-test opens Nitrous (the tank may
/// hold nitrous from then on). Its closing vent does not show the tank empty
/// (the tank PT never read high: coordinator's vent rule); the nitrogen test
/// that follows, passed by the engine on an empty-tank baseline, does.
#[tokio::test]
async fn a_self_test_opening_nitrous_sets_filled_and_the_nitrogen_test_pass_clears_it() {
    let mut plant = Plant::new().await;
    assert!(!plant.state.gse.lock().unwrap().mass_lock.filled());
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::ValveSelfTest
    ));
    let mut seen = false;
    for _ in 0..20_000 {
        plant.step();
        let rt = plant.state.gse.lock().unwrap();
        seen |= rt.mass_lock.filled();
        if seen && rt.engine.status.phase == Phase::Idle {
            break;
        }
    }
    assert!(seen, "the self-test opened Nitrous");
    assert_eq!(plant.phase(), Phase::Idle);
    plant.step();
    assert!(
        plant.state.gse.lock().unwrap().mass_lock.filled(),
        "its closing vent proves nothing: the tank PT never read high"
    );
    assert!(handle_command(
        &plant.state,
        &TelemetryCommand::NitrogenTest
    ));
    plant.until(|rt| rt.engine.status.phase == Phase::Passed);
    plant.step();
    assert!(
        !plant.state.gse.lock().unwrap().mass_lock.filled(),
        "the engine's own nitrogen-test pass on an empty tank clears it"
    );
    // Coordinator review (HIGH): a fill sets it again, and Cancel fill, which
    // restores the nitrogen-test pass, keeps it.
    plant.mass = 0.0;
    plant.step();
    assert!(handle_command(&plant.state, &TelemetryCommand::StartFill));
    plant.until(|rt| rt.engine.status.phase == Phase::Filling);
    plant.until(|rt| rt.fresh_mass(rt.now()).is_some_and(|m| m.value >= 1.0));
    assert!(plant.state.gse.lock().unwrap().mass_lock.filled());
    assert!(handle_command(&plant.state, &TelemetryCommand::CancelFill));
    // HITL's Cancel fill ends the run (Cancelled) and restores no pass.
    let hitl = crate::runtime_mode::is_hitl();
    let ended = if hitl {
        Phase::Cancelled
    } else {
        Phase::Passed
    };
    plant.until(|rt| rt.engine.status.phase == ended);
    for _ in 0..20 {
        plant.step();
    }
    let rt = plant.state.gse.lock().unwrap();
    if !hitl {
        assert!(rt.engine.status.nitrogen_passed, "the pass was restored");
    }
    assert!(rt.mass_lock.filled(), "Cancel fill keeps it");
}
