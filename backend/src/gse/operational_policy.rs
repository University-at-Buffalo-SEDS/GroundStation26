use super::*;
use crate::types::Board;
use gse_sequence::qualification::{Fault, Milestone};

pub(super) fn operational_action_allowed(rt: &Runtime, action: Action) -> bool {
    if matches!(action, Action::PauseFill | Action::CancelFill) {
        return true;
    }
    let milestone = match action {
        Action::SelfTest => Milestone::SelfTest,
        Action::NitrogenTest => Milestone::NitrogenTest,
        Action::StartFill => Milestone::FillTarget,
        _ => unreachable!(),
    };
    !rt.operational.saved.automatic_abort_claimed
        && crate::checklists::paired::qualification_allowed(
            rt.operational.saved.checklist_digest.as_deref(),
            rt.operational.has_checklist_evidence(),
        )
        && rt.operational.saved.pending_checklists.is_empty()
        && rt.operational.topology_stable
        && rt.operational.startup_configured
        && rt.operational.persist_error.is_none()
        && rt.operational.saved.qualification.permits(milestone)
}
fn flight_routes(state: &AppState) -> bool {
    let recent = state.operational_board_recent(Board::FlightComputer, 3_000);
    recent
        && state.topology_router.get().is_some_and(|r| {
            r.export_topology().routes.iter().any(|s| {
                s.reachable_endpoints
                    .contains(&crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"))
            })
        })
}
// Safety catalog (About safety): launch-failure-pause, launch-signoff, launch-mass-window. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn operational_launch_allowed(state: &AppState, rt: &Runtime) -> bool {
    let now = rt.now();
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    !rt.operational.saved.automatic_abort_claimed
        && crate::checklists::paired::qualification_allowed(
            rt.operational.saved.checklist_digest.as_deref(),
            rt.operational.has_checklist_evidence(),
        )
        && rt.operational.saved.pending_checklists.is_empty()
        && rt.operational.saved.qualification.launch_qualified()
        && rt.operational.persist_error.is_none()
        && rt.operational.topology_stable
        && rt.operational.saved.fill_target_kg == Some(target)
        && (!rt.turbo_inventory_pending || rt.turbo_evidence.is_some())
        && rt.fresh_mass(now).is_some_and(|mass| {
            (!rt.turbo_inventory_pending
                && rt.turbo_evidence.is_none()
                && rt.engine.config.launch_mass_ready(mass.value, target))
                || turbocharge::accepts_mass(state, rt, mass)
        })
        && matches!(
            rt.engine.status.phase,
            Phase::Passed | Phase::Paused | Phase::Idle
        )
        // A failure pause holds for explicit operator review first.
        && rt.engine.failure().is_none()
        && !rt.overpressure.latched()
        && rt
            .turbo_evidence
            .as_ref()
            .map_or(rt.pressure, |_| rt.valve_pressure)
            .is_some_and(|p| {
                p.value.is_finite()
                    && p.at_ms <= now
                    && now - p.at_ms <= 2_000
                    && rt
                        .engine
                        .config
                        .pressure_limit(rt.engine.nitrous_target_psi, 50.0)
                        .is_ok_and(|limit| p.value < limit)
            })
        && rt
            .valves
            .iter()
            .all(|v| v.is_some_and(|v| !v.open && v.at_ms <= now && now - v.at_ms <= 2_000))
        && launch_route_ready(state)
}
/// Why Launch and retraction are refused, when the fresh nitrous mass outside
/// the Launch mass window is (one of) the reasons. HITL has no operational gate.
// Safety catalog (About safety): launch-mass-window. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn launch_mass_refusal(state: &AppState, rt: &Runtime) -> Option<String> {
    if crate::runtime_mode::is_hitl() || rt.turbo_inventory_pending || rt.turbo_evidence.is_some() {
        return None;
    }
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let mass = rt.fresh_mass(rt.now())?.value;
    let config = &rt.engine.config;
    if config.launch_mass_ready(mass, target) {
        return None;
    }
    let shown = if target.is_finite() && target != 0.0 {
        mass * target.signum()
    } else {
        mass
    };
    Some(format!(
        "Nitrous mass {shown:.2} kg is outside the {} to {} kg Launch window",
        config.launch_mass_min_kg, config.launch_mass_max_kg
    ))
}
/// The flight-computer part of the Launch gate. Test fire has no AV bay. The
/// integrated ground test (and HITL with the ground-test replay) needs the FC
/// routes and the FC reporting ground test Ready instead of an RF GPS fix
/// (the vehicle stays on the stand or the bench).
// Safety catalog (About safety): igt-launch-gate. Keep backend/src/safety_catalog_rules.rs in step.
fn launch_route_ready(state: &AppState) -> bool {
    if crate::runtime_mode::is_test_fire() {
        return true;
    }
    flight_routes(state)
        && if crate::igt::igt_active(state) {
            crate::igt::launch_ready(state)
        } else {
            crate::antenna::rocket_launch_fix_locked()
        }
}
fn topology(state: &AppState) -> (bool, String) {
    let required = [
        Board::GatewayBoard,
        Board::ValveBoard,
        Board::ActuatorBoard,
        Board::DaqBoard,
    ];
    let fresh = required
        .iter()
        .all(|board| state.operational_board_recent(*board, gse_sequence::FILL_BOARD_RECENT_MS));
    let Some(router) = state.topology_router.get() else {
        return (false, String::new());
    };
    let snapshot = router.export_topology();
    let endpoints = ["VALVE_BOARD", "ACTUATOR_BOARD"];
    let routes = endpoints.iter().all(|name| {
        snapshot.routes.iter().any(|side| {
            side.reachable_endpoints
                .contains(&crate::telemetry_schema::endpoint(name))
        })
    });
    let mut keys: Vec<_> = snapshot
        .routes
        .iter()
        .filter(|side| {
            endpoints.iter().any(|name| {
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
    (fresh && routes, keys.join("|"))
}
/// Fresh tank pressure (the engine's own source) at or above the session limit.
fn pressure_hazard(rt: &Runtime) -> bool {
    let input = rt.input(true, true);
    input
        .pressure
        .filter(|p| {
            p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2_000
        })
        .zip(rt.engine.session_pressure_limit().ok())
        .is_some_and(|(p, limit)| p.value >= limit)
}
/// An unexpected supply report alone is not a hazard: close both supplies and
/// pause. Only a fresh pressure at or above the limit keeps the relief policy.
// Safety catalog (About safety): failure-pause, failure-dump. Keep backend/src/safety_catalog_rules.rs in step.
fn pause_or_relieve_unexpected_supply(rt: &mut Runtime, message: &str) -> Effects {
    // Without an active sequence (manual control, Passed, Cancelled) there
    // is no pause to return to; keep the established crossflow relief.
    let sequence_owned = rt.engine.active() || rt.fill_trim.is_some() || rt.turbocharge.is_some();
    if !sequence_owned || pressure_hazard(rt) {
        return fault(rt, Fault::UnsafeSupplyFlow, message);
    }
    let input = rt.input(true, true);
    super::pause_for_failure(rt, input, message)
}
fn fault(rt: &mut Runtime, reason: Fault, message: &str) -> Effects {
    rt.operational.saved.qualification.latch(reason);
    rt.operational.running = false;
    rt.operational.qd = QdWait::default();
    rt.operational.qd_launch_admission = None;
    let _ = rt.operational.persist();
    rt.fill_trim = None;
    rt.turbocharge = None;
    rt.turbo_evidence = None;
    rt.engine.fault(rt.now(), message)
}
pub(super) fn complete_operational_milestones(
    rt: &mut Runtime,
    previous: Phase,
    progress_input: Inputs,
) {
    let phase = rt.engine.status.phase;
    if previous == phase || !rt.operational.running {
        return;
    }
    // Copy the actual completed engine transition before qualification restoration
    // can replace Cancelled with a previously retained Passed display state.
    rt.progress_observe(
        progress_input,
        crate::sequence_progress_projection::Cause::Tick,
    );
    // A failed nitrogen-test run never retains an older pass, whether it
    // relieves (leak) or pauses closed for the operator (timeout, stale data).
    let failed_test = phase == Phase::PauseSetup && rt.engine.failure().is_some();
    if (phase == Phase::CancelSetup || failed_test)
        && matches!(
            previous,
            Phase::Baseline | Phase::Raising | Phase::Settling | Phase::Holding
        )
    {
        // A cancelled/inconclusive nitrogen test cannot retain an older pass.
        if let Err(error) = rt.operational.saved.qualification.invalidate_nitrogen() {
            rt.operational
                .saved
                .qualification
                .latch(Fault::MissingTelemetry);
            rt.engine.status.message = error.into();
        }
        rt.operational.run_generation = rt.operational.saved.qualification.generation();
        let _ = rt.operational.persist();
    }
    let milestone = if previous == Phase::SelfFinish && phase == Phase::Idle {
        rt.operational.saved.baseline = rt.engine.status.baseline.clone();
        Some(Milestone::SelfTest)
    } else if phase == Phase::Passed {
        rt.operational.saved.baseline = rt.engine.status.baseline.clone();
        Some(Milestone::NitrogenTest)
    } else if previous == Phase::PauseSetup
        && phase == Phase::Paused
        && rt.engine.failure().is_none()
        // Nothing records the Armed milestone while a fill and dump test runs.
        && !rt.fill_dump.active()
        && rt.operational.target_reached.is_some_and(|target| {
            rt.fresh_mass(rt.now())
                .is_some_and(|mass| fill_mass_in_band(&rt.engine.config, mass.value, target))
        })
    {
        rt.operational.saved.fill_target_kg = rt.operational.target_reached;
        Some(Milestone::FillTarget)
    } else {
        None
    };
    if matches!(phase, Phase::Cancelled | Phase::Paused) {
        rt.operational.running = false;
        if phase == Phase::Cancelled && rt.operational.saved.qualification.nitrogen_satisfied() {
            rt.engine.status.nitrogen_passed = rt
                .operational
                .saved
                .qualification
                .completed(Milestone::NitrogenTest);
            rt.engine.status.nitrogen_overridden = rt
                .operational
                .saved
                .qualification
                .nitrogen_override()
                .is_some();
            rt.engine.status.baseline = rt.operational.saved.baseline.clone();
            rt.engine.status.phase = Phase::Passed;
        }
    }
    if let Some(milestone) = milestone {
        if let Err(error) = rt.operational.complete(milestone) {
            rt.engine.status.message =
                format!("Qualification could not be saved: {error}. Manual reset required.");
            rt.progress_failed_current();
        } else if let Err(error) = rt.operational.flush_checklists() {
            rt.engine.status.message =
                format!("Test passed, but checklist progress could not be saved: {error}");
            rt.progress_failed_current();
        } else {
            let kind = match milestone {
                Milestone::SelfTest => crate::sequence_progress::Kind::ValveSelfTest,
                Milestone::NitrogenTest => crate::sequence_progress::Kind::NitrogenTest,
                Milestone::FillTarget => crate::sequence_progress::Kind::Fill,
            };
            let event = format!(
                "qualification:{}:{milestone:?}",
                rt.operational.run_generation
            );
            rt.progress_pass(kind, event);
        }
        rt.operational.running = false;
    }
    if phase == Phase::Fault {
        rt.operational
            .saved
            .qualification
            .latch(Fault::MissingTelemetry);
        let _ = rt.operational.persist();
        rt.operational.running = false;
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
    }
}
/// Publish the durable mission stage through the existing real FC state path.
/// G_Armed asks FC to perform Postinit; it never bypasses FC readiness checks.
#[cfg(test)]
pub(super) fn publish_qualified_flight_armed(state: &Arc<AppState>) {
    // Existing direct test entry, outside Dispatch. Production carries the
    // original tick's observation across its guard instead of recapturing.
    let _ = crate::network_variables::flight_state();
    if let Some(observation) = crate::automatic_flight_state::Observation::begin(state) {
        publish_qualified_flight_armed_with_observation(state, &observation);
    }
}
pub(super) fn publish_qualified_flight_armed_with_observation(
    state: &Arc<AppState>,
    observation: &crate::automatic_flight_state::Observation,
) {
    if crate::runtime_mode::is_test_fire() || !prelaunch(state) {
        return;
    }
    // Personnel within the lockout radius: Armed waits (it asks the FC to
    // arm). Nothing is actuated; the next tick tries again.
    if crate::proximity_lock::holds_automatic_arming(state) {
        return;
    }
    let qualification_generation = {
        let rt = state.gse.lock().unwrap();
        if rt.operational.saved.qualification.stage()
            != gse_sequence::qualification::MissionStage::Armed
            || rt.operational.persist_error.is_some()
            || !rt.operational.saved.pending_checklists.is_empty()
            || !matches!(
                rt.engine.status.phase,
                Phase::Paused | Phase::Passed | Phase::Idle
            )
        {
            return;
        }
        rt.operational.saved.qualification.generation()
    };
    if let Some(original) = observation.captured()
        && let Some(proposal) = original.proposal(
            FlightState::Armed,
            crate::automatic_flight_state::Cause::QualifiedArmed {
                qualification_generation,
            },
        )
    {
        crate::automatic_flight_state::publish(state, proposal);
    }
}

/// Returns true when automation must not advance this tick.
// Safety catalog (About safety): connectivity-loss, qd-settle. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn operational_tick(state: &Arc<AppState>, interlock: bool) -> bool {
    let blocked = {
        let rt = state.gse.lock().unwrap();
        rt.operational.saved.qualification.stage()
            == gse_sequence::qualification::MissionStage::Fire
            || rt.operational.saved.automatic_abort_claimed
    };
    if blocked {
        return true;
    }
    let stage = *state.state.lock().unwrap();
    // No GroundStation-generated abort or valve correction from Launch onward.
    if !matches!(
        stage,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    ) {
        return true;
    }
    let (healthy, key) = topology(state);
    let mut effects = Effects::default();
    let mut launch = None;
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    rt.operational.topology(now, healthy, key);
    if !rt.operational.running {
        rt.engine.nitrous_target_psi = state.fill_targets_snapshot().nitrous.target_pressure_psi;
    }
    if !rt.manual_control
        && !rt.operational.startup_configured
        && rt.operational.topology_stable
        && interlock
        && rt.operational.saved.qualification.fault().is_none()
        && rt.operational.persist_error.is_none()
    {
        let hold_filled = rt
            .operational
            .saved
            .qualification
            .completed(Milestone::FillTarget);
        let pressure_ok = rt.pressure.is_some_and(|p| {
            p.value.is_finite()
                && p.at_ms <= now
                && now - p.at_ms <= 2_000
                && (hold_filled
                    || rt
                        .engine
                        .config
                        .maximum_zero_offset_psi
                        .is_some_and(|zero| p.value.abs() <= zero))
        });
        if pressure_ok {
            effects = rt.engine.prepare_startup(now, hold_filled);
            rt.operational.startup_configured = true;
            rt.operational.running = true;
            rt.operational.run_generation = rt.operational.saved.qualification.generation();
        }
    }
    if rt.operational.saved.qualification.fault().is_none() {
        let operating = rt.operational.running
            || rt.operational.saved.qualification.stage()
                != gse_sequence::qualification::MissionStage::Idle
            || !matches!(stage, FlightState::Startup | FlightState::Idle);
        let sequence_owned =
            rt.engine.active() || rt.fill_trim.is_some() || rt.turbocharge.is_some();
        if operating && !healthy && sequence_owned {
            // Missing routes/boards are missing data, not a tank hazard: pause
            // closed once and hold for the operator (no relief, no latch).
            if rt.engine.failure().is_none()
                || !matches!(rt.engine.status.phase, Phase::PauseSetup | Phase::Paused)
            {
                let input = rt.input(true, interlock);
                effects = super::pause_for_failure(&mut rt, input, "Fill-system connectivity lost");
            }
        } else if operating && !healthy {
            // No sequence owns the valves: keep the latch, close supplies only.
            effects = fault(
                &mut rt,
                Fault::TopologyLost,
                "Fill-system connectivity lost",
            );
            effects.valves.retain(|(index, _)| *index >= 3);
        } else if rt.operational.running && !interlock {
            effects = fault(&mut rt, Fault::ValveMismatch, "Interlock lost");
        }
    }
    if rt.operational.qd.queued() && matches!(rt.operational.qd.status(now), QdStatus::AckTimedOut)
    {
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
        state.add_temporary_notification("QD acknowledgement timed out; queued launch cancelled");
    }
    if rt.operational.qd.queued()
        && rt
            .operational
            .qd_launch_admission
            .is_none_or(|ticket| !ticket.remains_current(state))
    {
        rt.operational.qd.cancel_launch();
        rt.operational.qd_launch_admission = None;
        state.add_temporary_notification("Queued launch cancelled: its original admission was superseded. Check readiness and make a new explicit request.");
    }
    if rt.operational.qd.queued() && matches!(rt.operational.qd.status(now), QdStatus::Ready) {
        // Timer never creates a new intent or replaces original ownership.
        if interlock && operational_launch_allowed(state, &rt) {
            if rt.operational.qd.take_ready_launch(now) {
                launch = rt.operational.qd_launch_admission.take();
                // Locked until the command worker has it (launch_lock).
                if launch.is_some() {
                    crate::launch_lock::handed(state);
                }
            }
        } else {
            rt.operational.qd = QdWait::default();
            rt.operational.qd_launch_admission = None;
            state.add_temporary_notification(
                "Queued launch cancelled: live launch prerequisites changed",
            );
        }
    }
    let skip = !rt.operational.running || !effects.valves.is_empty();
    drop(rt);
    apply(state, effects);
    if let Some(ticket) = launch
        && state
            .cmd_tx
            .try_send(TelemetryCommand::QueuedOperator {
                launch_hold: None,
                recovery_origin: None,
                launch_revision: Some(ticket.board_abort_revision),
                plumbing_origin: None,
                generation: ticket.generation,
                command: Box::new(TelemetryCommand::Launch),
            })
            .is_err()
    {
        crate::launch_lock::not_handed(state);
        state.add_notification("Queued launch was not dispatched: command queue unavailable");
    }
    skip
}
/// The network stamp a retraction report must follow: station network time
/// with its epoch (the purpose clock only while network time is unknown).
fn qd_dispatch_stamp(router: Option<&sedsnet::router::Router>) -> crate::network_stamp::Stamp {
    router
        .and_then(|router| router.network_time_ms_with_epoch())
        .map(|(ms, epoch)| crate::network_stamp::Stamp::new(epoch, ms as i64))
        .unwrap_or_else(|| {
            crate::network_stamp::Stamp::new(
                router.map_or(0, |router| router.network_time_epoch()),
                crate::telemetry_task::procedure_clock::now().utc_ms() as i64,
            )
        })
}
pub(super) fn handle_operational_command(
    state: &Arc<AppState>,
    cmd: &TelemetryCommand,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> bool {
    let name = crate::sequences::command_name(cmd);
    if name == "RetractPlumbing" && !crate::runtime_mode::is_test_fire_or_igt() {
        if let Err(message) = crate::actuator_plumbing::motion_ready(state) {
            state.add_notification(message);
            return true;
        }
        let Some(router) = state.topology_router.get() else {
            return true;
        };
        let mut rt = state.gse.lock().unwrap();
        if !operational_launch_allowed(state, &rt) {
            return true;
        }
        if matches!(
            rt.operational.qd.status(rt.now()),
            QdStatus::AwaitingAck | QdStatus::Settling { .. } | QdStatus::Ready
        ) {
            return true;
        }
        match crate::gse::queue_plumbing_under_dispatch_with_stop_fence(
            state,
            router,
            plumbing_origin,
            true,
        ) {
            Ok(()) => {
                rt.effects_queued = true;
                let now = rt.now();
                rt.operational.qd_launch_admission = None;
                rt.operational.qd.dispatched_with_timeout(
                    now,
                    crate::actuator_plumbing::completion_timeout_ms(state),
                );
                rt.operational.qd_dispatch_stamp = Some(qd_dispatch_stamp(Some(router)));
                drop(rt);
                state.set_pending_umbilical_valve_state(
                    crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8,
                    true,
                );
            }
            Err(error) => {
                drop(rt);
                state.add_notification(format!("QD was not dispatched: {error}"));
            }
        }
        return true;
    }
    if matches!(name, "Launch" | "GroundStationLaunch")
        && !crate::runtime_mode::is_test_fire_or_igt()
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        if !matches!(rt.operational.qd.status(now), QdStatus::Ready) {
            let ticket = match super::LaunchAdmission::capture_for_launch(state, launch_revision) {
                Ok(ticket) => ticket,
                Err(error) => {
                    drop(rt);
                    state.add_temporary_notification(error);
                    return true;
                }
            };
            if rt.operational.qd.queued()
                && rt
                    .operational
                    .qd_launch_admission
                    .is_none_or(|old| !old.remains_current(state))
            {
                rt.operational.qd.cancel_launch();
                rt.operational.qd_launch_admission = None;
            }
            match rt.operational.qd.queue_launch(now) {
                Ok(()) => {
                    // Repeated requests do not renew an already accepted intent.
                    rt.operational.qd_launch_admission.get_or_insert(ticket);
                    // Valves and igniter by hand are locked while it waits.
                    crate::launch_lock::waits(state);
                    let message=match rt.operational.qd.status(now) {
                        QdStatus::Settling{remaining_ms}=>format!("Launch queued: QD settling, {:.1} seconds remaining",remaining_ms as f64/1000.0),
                        _=>"Launch queued: waiting for QD acknowledgement, then five seconds settling".into(),
                    };
                    drop(rt);
                    state.add_temporary_notification(message);
                }
                Err(error) => {
                    drop(rt);
                    state.add_temporary_notification(error);
                }
            }
            return true;
        }
    }
    false
}

pub(super) fn check_report_safety(state: &Arc<AppState>) {
    if state
        .launch_history
        .lock()
        .unwrap()
        .automatic_actions_inhibited()
    {
        return;
    }
    if state
        .gse
        .lock()
        .unwrap()
        .operational
        .saved
        .automatic_abort_claimed
    {
        return;
    }
    if state
        .gse
        .lock()
        .unwrap()
        .operational
        .saved
        .qualification
        .stage()
        == gse_sequence::qualification::MissionStage::Fire
    {
        return;
    }
    let stage = *state.state.lock().unwrap();
    if !matches!(
        stage,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    ) {
        return;
    }
    let mut rt = state.gse.lock().unwrap();
    if rt.operational.saved.qualification.fault().is_some() || rt.overpressure.owns_valves() {
        return;
    }
    let phase = rt.engine.status.phase;
    if let Some(controller) = rt.turbocharge.as_ref() {
        use gse_sequence::turbocharge::Phase as TurboPhase;
        let nitrogen_transition = matches!(
            controller.phase(),
            TurboPhase::Closing
                | TurboPhase::OpeningNitrogen
                | TurboPhase::Raising
                | TurboPhase::ClosingNitrogen
        );
        let unsafe_supply = if rt.valves[4].is_some_and(|v| v.open) {
            Some("Nitrous opened during Supercharge")
        } else if !nitrogen_transition && rt.valves[3].is_some_and(|v| v.open) {
            Some("Nitrogen opened outside its Supercharge ACK phase")
        } else {
            None
        };
        if let Some(message) = unsafe_supply {
            let effects = pause_or_relieve_unexpected_supply(&mut rt, message);
            drop(rt);
            apply(state, effects);
        }
        // The typed controller owns fresh ACKs and all five CLOSED contracts;
        // resting nitrous-fill policy must not reject its intentional N2 step.
        return;
    }
    // While a pause or cancel is closing the supplies, a supply report that
    // is still (or just became) open is the in-flight state being closed,
    // e.g. the Nitrogen-open report of a command sent just before a
    // Turbocharge cancel. The engine's ACK-gated closure, its stuck-supply
    // check and the pressure ceiling own that window.
    if matches!(phase, Phase::PauseSetup | Phase::CancelSetup) && rt.fill_trim.is_none() {
        return;
    }
    // A paused nitrogen test is not a nitrous session: nitrogen may still be
    // closing while its pause is confirmed. Once paused, nitrogen must be closed.
    let test_pause = rt.engine.paused_test().is_some();
    let nitrous_session = rt.engine.nitrous_session()
        || matches!(phase, Phase::FillSetup | Phase::Filling)
        || (matches!(phase, Phase::PauseSetup | Phase::Paused) && !test_pause);
    let unexpected_supply = if nitrous_session && rt.valves[3].is_some_and(|v| v.open) {
        Some("Nitrogen opened during nitrous fill")
    } else if test_pause && phase == Phase::Paused && rt.valves[3].is_some_and(|v| v.open) {
        Some("Nitrogen opened while the test is paused")
    } else if (!nitrous_session && rt.valves[3].is_some_and(|v| v.open)
        || matches!(phase, Phase::Raising | Phase::Settling | Phase::Holding))
        && rt.valves[4].is_some_and(|v| v.open)
    {
        Some("Nitrous opened outside nitrous fill")
    } else {
        None
    };
    if let Some(message) = unexpected_supply {
        let effects = pause_or_relieve_unexpected_supply(&mut rt, message);
        drop(rt);
        apply(state, effects);
        return;
    }
    // Correct resting pilot/dump/vent states only after a setup phase has
    // completed. Transitional reports still receive the engine's ACK window.
    // Never automatically reopen a supply from an unsolicited report.
    let desired = match phase {
        Phase::Filling => Some([false, true, false]),
        Phase::Raising | Phase::Settling | Phase::Holding | Phase::Paused => Some([false; 3]),
        _ => None,
    };
    let now = rt.now();
    if let Some(desired) = desired {
        if rt
            .operational
            .last_correction_ms
            .is_some_and(|last| now.saturating_sub(last) < 500)
        {
            return;
        }
        let valves: Vec<_> = desired
            .into_iter()
            .enumerate()
            .filter(|(index, expected)| {
                rt.valves[*index].is_some_and(|value| {
                    value.at_ms <= now && now - value.at_ms <= 2000 && value.open != *expected
                })
            })
            .collect();
        if !valves.is_empty() {
            rt.operational.last_correction_ms = Some(now);
            drop(rt);
            apply(
                state,
                Effects {
                    valves,
                    notification: Some("Restoring sequence valve configuration".into()),
                },
            );
        }
    }
}

#[cfg(test)]
pub(super) mod tests;

#[cfg(test)]
mod automatic_phase_tests;
