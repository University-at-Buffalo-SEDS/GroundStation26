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
            Some("Nitrous opened during Turbocharge")
        } else if !nitrogen_transition && rt.valves[3].is_some_and(|v| v.open) {
            Some("Nitrogen opened outside its Turbocharge ACK phase")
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
pub(super) mod tests {
    use super::*;
    pub(in crate::gse) async fn fixture() -> Arc<AppState> {
        let state = crate::state::tests::test_app_state().await;
        state.set_local_flight_state(FlightState::Idle);
        let router = Arc::new(sedsnet::router::Router::new(
            sedsnet::router::RouterConfig::new([]),
        ));
        let side = router.add_side_packed("simulated_fill", |_| Ok(()));
        let announce = sedsnet::discovery::build_discovery_announce(
            "GB",
            123,
            &[
                crate::telemetry_schema::endpoint("VALVE_BOARD"),
                crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
            ],
        )
        .unwrap();
        router
            .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
            .unwrap();
        router.process_all_queues_with_timeout(0).unwrap();
        state.topology_router.set(router).unwrap();
        for board in [
            Board::GatewayBoard,
            Board::ValveBoard,
            Board::ActuatorBoard,
            Board::DaqBoard,
        ] {
            state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
        let (_, key) = topology(&state);
        let mut rt = state.gse.lock().unwrap();
        rt.clock = Instant::now() - std::time::Duration::from_secs(3);
        rt.operational.topology(0, true, key.clone());
        rt.operational.topology(3000, true, key);
        rt.operational.startup_configured = true;
        rt.operational.path = Some(std::env::temp_dir().join(format!(
            "gse-runtime-{}-{}.json",
            std::process::id(),
            rand::random::<u128>()
        )));
        rt.engine.config.maximum_zero_offset_psi = Some(5.0);
        rt.engine.config.dry_self_test_confirmed = true;
        // The modeled readings stay current for the whole test: the sequence
        // clock is held where they were observed. Real disk saves (fsync) on a
        // loaded host can otherwise outlast the 2 s freshness window between
        // setup and the check. Tests of real elapsed staleness release it.
        rt.test_now_ms = Some(rt.now());
        rt.observe_pressure(Some(0.0));
        rt.observe_mass(Some(0.0));
        for (key, open) in KEYS.into_iter().zip(gse_sequence::CLOSED) {
            rt.observe_valve(key, open);
        }
        drop(rt);
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        state.set_action_policy(policy);
        state
    }
    /// Return the fixture to the real monotonic sequence clock.
    fn real_clock(rt: &mut Runtime) {
        rt.test_now_ms = None;
    }
    // Scenario-only factory: retain every modeled QD/operational prerequisite,
    // but install the real status ingress before the final independent SDK proof.
    async fn fixture_with_status_sender(
        commands: tokio::sync::mpsc::Sender<TelemetryCommand>,
    ) -> (Arc<AppState>, usize) {
        let mut state = crate::state::tests::test_app_state().await;
        // Must precede the status handler's Weak binding: Arc::get_mut then
        // remains legal and the command channel is identical to the old case.
        Arc::get_mut(&mut state).unwrap().cmd_tx = commands;
        state.set_local_flight_state(FlightState::Idle);
        let router = Arc::new(sedsnet::router::Router::new(
            sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
                &state,
                |_| Ok(()),
            )])
            .with_sender("GS"),
        ));
        let side = router.add_side_packed("simulated_fill", |_| Ok(()));
        let announce = sedsnet::discovery::build_discovery_announce(
            "GB",
            123,
            &[
                crate::telemetry_schema::endpoint("VALVE_BOARD"),
                crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
            ],
        )
        .unwrap();
        router
            .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
            .unwrap();
        router.process_all_queues_with_timeout(0).unwrap();
        state.topology_router.set(router).unwrap();
        for board in [
            Board::GatewayBoard,
            Board::ValveBoard,
            Board::ActuatorBoard,
            Board::DaqBoard,
        ] {
            state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
        let (_, key) = topology(&state);
        let mut rt = state.gse.lock().unwrap();
        rt.clock = Instant::now() - std::time::Duration::from_secs(3);
        rt.operational.topology(0, true, key.clone());
        rt.operational.topology(3000, true, key);
        rt.operational.startup_configured = true;
        rt.operational.path = Some(std::env::temp_dir().join(format!(
            "gse-runtime-{}-{}.json",
            std::process::id(),
            rand::random::<u128>()
        )));
        rt.engine.config.maximum_zero_offset_psi = Some(5.0);
        rt.engine.config.dry_self_test_confirmed = true;
        rt.observe_pressure(Some(0.0));
        rt.observe_mass(Some(0.0));
        for (key, open) in KEYS.into_iter().zip(gse_sequence::CLOSED) {
            rt.observe_valve(key, open);
        }
        drop(rt);
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        state.set_action_policy(policy);
        (state, side)
    }
    #[tokio::test]
    async fn cancelled_leak_test_invalidates_old_pass_without_aborting_vehicle() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            let generation = rt.operational.saved.qualification.generation();
            for milestone in [
                Milestone::SelfTest,
                Milestone::NitrogenTest,
                Milestone::FillTarget,
            ] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, generation)
                    .unwrap();
            }
            rt.operational.running = true;
            rt.engine.status.phase = Phase::Holding;
            let now = rt.now();
            let _ = rt.engine.cancel_failed_test(now, "small hold leak");
            let reporting_input = rt.input(true, true);
            complete_operational_milestones(&mut rt, Phase::Holding, reporting_input);
            assert!(rt.operational.saved.qualification.generation() > generation);
            assert!(rt.operational.saved.qualification.fault().is_none());
            assert!(
                rt.operational
                    .saved
                    .qualification
                    .completed(Milestone::SelfTest)
            );
            assert!(!rt.operational.saved.qualification.nitrogen_satisfied());
            assert!(
                !rt.operational
                    .saved
                    .qualification
                    .completed(Milestone::FillTarget)
            );
            assert!(
                rt.operational
                    .saved
                    .qualification
                    .complete(Milestone::NitrogenTest, generation)
                    .is_err(),
                "a delayed completion from the cancelled test cannot restore its pass"
            );
            rt.engine.status.phase = Phase::Cancelled;
            let reporting_input = rt.input(true, true);
            complete_operational_milestones(&mut rt, Phase::CancelSetup, reporting_input);
            assert_eq!(
                rt.engine.status.phase,
                Phase::Cancelled,
                "old pass must not restore Passed"
            );
        }
        assert!(!state.abort_indicator_latched());
        cleanup(&state);
    }
    fn cleanup(state: &AppState) {
        if let Some(path) = &state.gse.lock().unwrap().operational.path {
            let _ = std::fs::remove_file(path);
        }
    }
    #[tokio::test]
    async fn trim_data_failure_pauses_closed_without_relief_or_latch() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            let (controller, _) =
                gse_sequence::fill_trim::Controller::start(rt.now(), 5., 200., &rt.engine.config)
                    .unwrap();
            rt.fill_trim = Some(controller);
            rt.engine.status.phase = Phase::PauseSetup;
            rt.operational.running = true;
            rt.observe_mass(None);
        }
        tick(&state, true);
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
            assert_eq!(
                rt.engine.failure(),
                Some("Fill mass is missing, invalid or stale")
            );
            assert_eq!(rt.operational.saved.qualification.fault(), None);
            assert!(rt.fill_trim.is_none());
        }
        assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
        for key in [1, 2] {
            assert_ne!(state.get_pending_umbilical_valve_state(key), Some(true));
        }
        // Fresh closed reports complete the hold: Paused, everything closed.
        for _ in 0..12 {
            {
                let mut rt = state.gse.lock().unwrap();
                let now = rt.now() + 10;
                rt.test_now_ms = Some(now);
                for key in KEYS {
                    rt.observe_valve(key, false);
                }
                rt.observe_pressure(Some(0.0));
            }
            tick(&state, true);
        }
        assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Paused);
        cleanup(&state);
    }
    fn assert_paused_closed_without_relief(state: &AppState, reason: &str) {
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(
                rt.engine.status.phase,
                Phase::PauseSetup,
                "{}",
                rt.engine.status.message
            );
            assert_eq!(rt.engine.failure(), Some(reason));
            assert_eq!(rt.operational.saved.qualification.fault(), None);
            assert!(!operational_launch_allowed(state, &rt));
        }
        assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
        for key in [1, 2] {
            assert_ne!(state.get_pending_umbilical_valve_state(key), Some(true));
        }
    }
    #[tokio::test]
    async fn stale_fill_mass_during_fill_pauses_closed_without_relief() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.phase = Phase::Filling;
            rt.engine.claimed = true;
            rt.operational.running = true;
            rt.observe_mass(None);
        }
        tick(&state, true);
        assert_paused_closed_without_relief(
            &state,
            "Automatic fill stopped: fresh calibrated fill weight is required",
        );
        cleanup(&state);
    }
    #[tokio::test]
    async fn unclassified_board_error_pauses_an_active_fill_instead_of_dumping() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.phase = Phase::Filling;
            rt.engine.claimed = true;
            rt.operational.running = true;
        }
        super::super::pause_fill_for_recoverable_fault(
            &state,
            "board reported an unclassified error",
        );
        assert_paused_closed_without_relief(&state, "board reported an unclassified error");
        cleanup(&state);
    }
    #[tokio::test]
    async fn trim_pressure_limit_uses_existing_emergency_relief_without_waiting_for_ack() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            let (controller, _) =
                gse_sequence::fill_trim::Controller::start(rt.now(), 5., 200., &rt.engine.config)
                    .unwrap();
            rt.fill_trim = Some(controller);
            rt.engine.status.phase = Phase::PauseSetup;
            rt.operational.running = true;
            rt.observe_mass(Some(5.0));
            rt.observe_pressure(Some(200.0));
        }
        tick(&state, true);
        assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Fault);
        for (key, requested) in KEYS.into_iter().zip(gse_sequence::RELIEVED) {
            assert_eq!(
                state.get_pending_umbilical_valve_state(key),
                Some(requested)
            );
        }
        assert!(state.gse.lock().unwrap().fill_trim.is_none());
        cleanup(&state);
    }
    #[tokio::test]
    async fn changed_plans_revoke_only_affected_qualification_without_outputs() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let path = armed_fixture_for_test(&state, state.topology_router.get().unwrap());
        let mut rt = state.gse.lock().unwrap();
        // A representation-only editor round trip preserves the proven plan.
        let mut config = rt.engine.config.clone();
        config.nitrogen_steps = config.nitrogen_plan().unwrap();
        assert!(!nitrogen_configuration_changed(&rt.engine.config, &config));
        // A Launch mass window change keeps the completed fill.
        assert!(
            rt.operational
                .saved
                .qualification
                .completed(Milestone::FillTarget)
        );
        for change in [(|c| c.launch_mass_min_kg = 3.5) as fn(&mut Config), |c| {
            c.launch_mass_max_kg = 9.5
        }] {
            let mut window = config.clone();
            change(&mut window);
            assert!(!fill_configuration_changed(&config, &window));
            assert!(!nitrogen_configuration_changed(&config, &window));
            invalidate_changed_configuration(&mut rt, &window).unwrap();
            let saved = operational::Saved::load(&path).unwrap();
            assert!(saved.qualification.completed(Milestone::FillTarget));
        }
        config.fill_settle_ms += 1000;
        invalidate_changed_configuration(&mut rt, &config).unwrap();
        let saved = operational::Saved::load(&path).unwrap();
        assert!(saved.qualification.completed(Milestone::SelfTest));
        assert!(saved.qualification.nitrogen_satisfied());
        assert!(!saved.qualification.completed(Milestone::FillTarget));
        rt.engine.config = config.clone();
        config.nitrogen_steps[0].hold_ms += 1000;
        invalidate_changed_configuration(&mut rt, &config).unwrap();
        let saved = operational::Saved::load(&path).unwrap();
        assert!(saved.qualification.completed(Milestone::SelfTest));
        assert!(!saved.qualification.nitrogen_satisfied());
        assert!(!saved.qualification.completed(Milestone::FillTarget));
        assert!(
            state
                .pending_umbilical_valve_states
                .lock()
                .unwrap()
                .is_empty()
        );
        drop(rt);
        cleanup(&state);
    }
    #[tokio::test]
    async fn manual_handoff_preserves_reports_and_nitrous_crossflow_guard() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        apply_cold_flow_test_prerequisites(&state);
        {
            let mut rt = state.gse.lock().unwrap();
            let input = rt.input(true, true);
            rt.engine.request(Action::StartFill, input).unwrap();
            rt.engine.status.phase = Phase::Filling;
            rt.observe_valve(10, true);
            rt.operational.running = true;
        }
        state.set_umbilical_valve_state(0, false);
        let mut policy = state.action_policy_snapshot();
        policy.controls.retain(|control| control.cmd != "Pilot");
        policy.controls.push(ActionControl {
            disabled_reason: None,
            requested: None,
            network_note: None,
            progress: None,
            cmd: "Pilot".into(),
            enabled: true,
            blink: BlinkMode::None,
            actuated: Some(false),
        });
        state.set_action_policy(policy);
        assert!(
            state.is_command_allowed(&TelemetryCommand::Pilot),
            "manual override must be reachable during fill: gate={:?} policy={:?}",
            command_allowed(&state, &TelemetryCommand::Pilot),
            state.action_policy_snapshot()
        );
        let before = state.gse.lock().unwrap().valves;
        assert!(!handle_command(&state, &TelemetryCommand::Pilot));
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.engine.status.phase, Phase::Idle);
            assert!(!rt.engine.claimed);
            assert!(rt.manual_control);
            assert!(!rt.operational.running);
            assert_eq!(
                rt.valves.map(|v| v.map(|v| (v.open, v.at_ms))),
                before.map(|v| v.map(|v| (v.open, v.at_ms)))
            );
            assert!(rt.engine.nitrous_session());
            assert!(rt.engine.status.nitrogen_passed);
            assert!(rt.engine.status.self_test_locked);
        }
        assert!(
            state
                .pending_umbilical_valve_states
                .lock()
                .unwrap()
                .is_empty(),
            "handoff must not issue CLOSED/RELIEVED"
        );
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::Nitrogen),
            Some(false)
        );
        tick(&state, true);
        assert_eq!(
            state.gse.lock().unwrap().engine.status.phase,
            Phase::Idle,
            "no startup or legacy takeover"
        );
        state.gse.lock().unwrap().observe_valve(9, true);
        report_safety(&state);
        assert_eq!(
            state.gse.lock().unwrap().engine.status.phase,
            Phase::Fault,
            "manual mode must retain crossflow protection"
        );
        cleanup(&state);
    }
    fn apply_cold_flow_test_prerequisites(state: &AppState) {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.self_test_locked = true;
        rt.engine.status.phase = Phase::Passed;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
    }
    #[tokio::test]
    async fn operator_procedure_completes_over_routed_commands_and_persists_each_check() {
        crate::mode_suite!(Normal, TestFire, Testing);
        use crate::gse::tests::{button_test_state, confirm_test_valves, pump_test_link};
        let (state, sent, peer) = button_test_state().await;
        let path =
            std::env::temp_dir().join(format!("gse-procedure-{}.json", rand::random::<u128>()));
        for board in [
            Board::GatewayBoard,
            Board::ValveBoard,
            Board::ActuatorBoard,
            Board::DaqBoard,
        ] {
            state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
        let (_, key) = topology(&state);
        {
            let mut rt = state.gse.lock().unwrap();
            // This routed plant advances explicit modeled 100ms steps below.
            // Persistence wall time must not advance that modeled sensor clock.
            rt.test_now_ms = Some(3000);
            rt.operational.path = Some(path.clone());
            rt.operational.topology(0, true, key.clone());
            rt.operational.topology(3000, true, key);
            rt.operational.startup_configured = true;
            rt.engine.config.dry_self_test_confirmed = true;
        }
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        state.set_action_policy(policy);
        let mut valves = gse_sequence::RELIEVED;
        confirm_test_valves(&state, valves);
        let mut elapsed = 3000;
        let mut consumed = 0;
        // The fake routed peer does not emit board heartbeats. Model them
        // explicitly for this connected-procedure scenario, including slow Pi
        // test runners; production freshness deadlines remain unchanged.
        let refresh_boards = || {
            for board in [
                Board::GatewayBoard,
                Board::ValveBoard,
                Board::ActuatorBoard,
                Board::DaqBoard,
            ] {
                state.mark_board_seen(
                    board.sender_id(),
                    crate::telemetry_task::get_current_timestamp_ms(),
                );
            }
        };
        for (command, milestone, done) in [
            ("ValveSelfTest", Milestone::SelfTest, Phase::Idle),
            ("NitrogenTest", Milestone::NitrogenTest, Phase::Passed),
            ("StartFill", Milestone::FillTarget, Phase::Paused),
        ] {
            let cmd: TelemetryCommand = serde_json::from_value(serde_json::json!(command)).unwrap();
            refresh_boards();
            // The routed fixture has no physical panel. A policy refresh on
            // Raspberry Pi correctly fails closed for its absent enable input;
            // supply the operator's simulated enable before each request.
            let mut policy = state.action_policy_snapshot();
            policy.key_enabled = true;
            policy.software_buttons_enabled = true;
            state.set_action_policy(policy);
            assert_eq!(
                command_allowed(&state, &cmd),
                Some(true),
                "{command}: {}",
                {
                    let rt = state.gse.lock().unwrap();
                    format!(
                        "phase={:?} pressure={:?} baseline={:?} nitrogen_passed={} prelaunch={} operational={} engine={}",
                        rt.engine.status.phase,
                        rt.pressure,
                        rt.engine.status.baseline,
                        rt.engine.status.nitrogen_passed,
                        prelaunch(&state),
                        operational_action_allowed(&rt, action(&cmd).unwrap()),
                        rt.engine
                            .allows(action(&cmd).unwrap(), rt.input(prelaunch(&state), true))
                    )
                }
            );
            assert!(handle_command(&state, &cmd));
            for _ in 0..1200 {
                pump_test_link(&state, &peer);
                refresh_boards();
                {
                    let commands = sent.lock().unwrap();
                    for (kind, bytes) in &commands[consumed..] {
                        assert_eq!(bytes.len(), 1);
                        assert_ne!(
                            bytes[0] & 0x80,
                            0,
                            "routed automatic valves retain their origin"
                        );
                        let command = bytes[0] & 0x7f;
                        let candidates = if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 };
                        let index = candidates
                            .into_iter()
                            .find(|&i| command == OPEN[i] || command == CLOSE[i])
                            .expect("only GSE valves are actuated");
                        valves[index] = command == OPEN[index];
                    }
                    consumed = commands.len();
                }
                elapsed += 100;
                {
                    let mut rt = state.gse.lock().unwrap();
                    rt.test_now_ms = Some(elapsed);
                }
                confirm_test_valves(&state, valves);
                {
                    let mut rt = state.gse.lock().unwrap();
                    let phase = rt.engine.status.phase;
                    let pressure =
                        if matches!(phase, Phase::Raising | Phase::Settling | Phase::Holding) {
                            rt.engine.status.current_step_psi
                        } else {
                            0.0
                        };
                    rt.observe_pressure(Some(pressure));
                    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
                    let mass = if phase == Phase::Filling {
                        target + target.signum() * rt.engine.config.fill_overfill_kg
                    } else if matches!(phase, Phase::PauseSetup | Phase::Paused) {
                        target
                    } else {
                        0.0
                    };
                    rt.observe_mass(Some(mass));
                    if phase == Phase::Raising && valves[3] {
                        assert_eq!(valves, [false, false, false, true, false]);
                    }
                    if phase == Phase::Holding {
                        assert_eq!(valves, gse_sequence::CLOSED);
                    }
                }
                tick(&state, true);
                let rt = state.gse.lock().unwrap();
                assert_ne!(
                    rt.engine.status.phase,
                    Phase::Fault,
                    "{command}: {}",
                    rt.engine.status.message
                );
                if !rt.operational.running && rt.engine.status.phase == done {
                    break;
                }
                // The operator's Dump choice at the passed nitrogen-test hold.
                let hold = rt.engine.status.phase == Phase::Paused
                    && rt.engine.test_hold() == Some(&gse_sequence::TestHold::Passed);
                drop(rt);
                if hold {
                    let _dispatch = dispatch_gate();
                    super::super::dump_test_hold_under_dispatch(&state).unwrap();
                }
            }
            let saved = operational::Saved::load(&path).unwrap();
            assert!(
                saved.qualification.completed(milestone),
                "{command} must persist completion"
            );
        }
        assert_eq!(valves, gse_sequence::CLOSED);
        assert!(
            operational::Saved::load(&path)
                .unwrap()
                .qualification
                .launch_qualified()
        );
        assert!(
            consumed > 10,
            "the test must exercise routed valve commands"
        );
        cleanup(&state);
    }
    #[tokio::test]
    async fn nitrogen_admission_rejects_real_elapsed_stale_pressure_until_new_sample() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let original_pressure = {
            let mut rt = state.gse.lock().unwrap();
            real_clock(&mut rt);
            rt.observe_pressure(Some(0.0));
            assert!(
                rt.test_now_ms.is_none(),
                "negative must use real monotonic time"
            );
            rt.operational.running = true;
            rt.engine.status.phase = Phase::Idle;
            let input = rt.input(true, true);
            complete_operational_milestones(&mut rt, Phase::SelfFinish, input);
            assert!(
                rt.operational
                    .saved
                    .qualification
                    .completed(Milestone::SelfTest)
            );
            rt.observe_pressure(Some(0.0));
            rt.pressure.unwrap()
        };
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::NitrogenTest),
            Some(true)
        );
        tokio::time::sleep(std::time::Duration::from_millis(2001)).await;
        {
            let rt = state.gse.lock().unwrap();
            assert!(rt.test_now_ms.is_none());
            assert_eq!(rt.pressure.unwrap().at_ms, original_pressure.at_ms);
            let input = rt.input(true, true);
            let age_ms = input.now_ms.checked_sub(original_pressure.at_ms).unwrap();
            assert!(age_ms >= 2001, "actual elapsed age={age_ms}");
            assert!(rt.engine.config.validate().is_ok());
            assert!(operational_action_allowed(&rt, Action::NitrogenTest));
            assert!(!rt.engine.allows(Action::NitrogenTest, input));
            assert_eq!(rt.engine.status.phase, Phase::Idle);
        }
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::NitrogenTest),
            Some(false)
        );
        state.gse.lock().unwrap().observe_pressure(Some(0.0));
        // The fill boards kept reporting through the real 2 s wait (a loaded
        // host can stretch it toward their 5 s presence window); only the
        // pressure sample is the stale input under test.
        for board in [
            Board::GatewayBoard,
            Board::ValveBoard,
            Board::ActuatorBoard,
            Board::DaqBoard,
        ] {
            state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::NitrogenTest),
            Some(true)
        );
        cleanup(&state);
    }

    #[tokio::test]
    async fn runtime_requires_self_test_before_nitrogen_and_saves_completion() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::NitrogenTest),
            Some(false)
        );
        {
            let mut rt = state.gse.lock().unwrap();
            rt.operational.running = true;
            rt.engine.status.phase = Phase::Idle;
            let reporting_input = rt.input(true, true);
            complete_operational_milestones(&mut rt, Phase::SelfFinish, reporting_input);
            let saved = operational::Saved::load(rt.operational.path.as_ref().unwrap()).unwrap();
            assert!(saved.qualification.completed(Milestone::SelfTest));
        }
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::NitrogenTest),
            Some(true)
        );
        handle_command(&state, &TelemetryCommand::NitrogenTest);
        assert_eq!(
            state.gse.lock().unwrap().engine.status.phase,
            Phase::BaselineSetup
        );
        cleanup(&state);
    }
    #[tokio::test]
    async fn incompatible_nitrogen_report_pauses_closed_immediately_but_never_after_launch() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.operational.running = true;
            rt.engine.status.phase = Phase::Filling;
            rt.observe_valve(9, true);
        }
        check_report_safety(&state);
        {
            // An unexpected report alone, below the pressure limit: close both
            // supplies and pause for the operator, without relief or a latch.
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
            assert_eq!(
                rt.engine.failure(),
                Some("Nitrogen opened during nitrous fill")
            );
            assert_eq!(rt.operational.saved.qualification.fault(), None);
            assert!(!operational_launch_allowed(&state, &rt));
        }
        assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
        assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
        assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
        state.set_preexisting_flight_state_for_test(FlightState::Launch);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.operational.saved = Default::default();
            rt.engine.status.phase = Phase::Filling;
            rt.operational.running = true;
        }
        check_report_safety(&state);
        assert!(operational_tick(&state, false));
        assert_eq!(
            state.gse.lock().unwrap().engine.status.phase,
            Phase::Filling
        );
        assert_eq!(
            state
                .gse
                .lock()
                .unwrap()
                .operational
                .saved
                .qualification
                .fault(),
            None
        );
        cleanup(&state);
    }
    #[tokio::test]
    async fn resting_valve_mismatch_is_corrected_without_reopening_supplies_or_after_launch() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.phase = Phase::Paused;
            rt.observe_valve(1, true); // Vent must stay closed on a filled hold.
        }
        check_report_safety(&state);
        assert_eq!(state.get_pending_umbilical_valve_state(1), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(9), None);
        assert_eq!(state.get_pending_umbilical_valve_state(10), None);
        state.set_preexisting_flight_state_for_test(FlightState::Launch);
        state.set_pending_umbilical_valve_state(1, true);
        check_report_safety(&state);
        assert_eq!(state.get_pending_umbilical_valve_state(1), Some(true));
        cleanup(&state);
    }
    #[tokio::test]
    async fn nitrous_opening_during_nitrogen_test_closes_both_supplies_and_pauses() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.phase = Phase::Raising;
            rt.operational.running = true;
            rt.observe_valve(9, true);
            rt.observe_valve(10, true);
        }
        check_report_safety(&state);
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.operational.saved.qualification.fault(), None);
            assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
            assert_eq!(
                rt.engine.failure(),
                Some("Nitrous opened outside nitrous fill")
            );
        }
        assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
        assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
        assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
        cleanup(&state);
    }
    #[tokio::test]
    async fn unexpected_supply_at_the_pressure_limit_keeps_crossflow_relief() {
        crate::mode_suite!(Normal, TestFire, Testing);
        for phase in [Phase::Filling, Phase::Raising, Phase::Paused] {
            let state = fixture().await;
            {
                let mut rt = state.gse.lock().unwrap();
                rt.engine.status.phase = phase;
                rt.operational.running = true;
                // At or above the 500 + 100 psi session limit.
                rt.observe_pressure(Some(600.0));
                rt.observe_valve(9, true);
                if phase == Phase::Raising {
                    rt.observe_valve(10, true);
                }
            }
            check_report_safety(&state);
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.engine.status.phase, Phase::Fault, "{phase:?}");
            assert_eq!(
                rt.operational.saved.qualification.fault(),
                Some(Fault::UnsafeSupplyFlow)
            );
            drop(rt);
            assert_eq!(state.get_pending_umbilical_valve_state(1), Some(true));
            assert_eq!(state.get_pending_umbilical_valve_state(2), Some(true));
            cleanup(&state);
        }
    }
    #[tokio::test]
    async fn stale_cached_qd_status_and_wrong_sender_never_start_settling() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let key = crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8;
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            rt.operational.qd.dispatched(now);
            rt.operational.qd_dispatch_stamp = Some(crate::network_stamp::Stamp::raw(1000));
        }
        for (sender, on, time) in [("AB", true, 999), ("VB", true, 1001), ("AB", false, 1001)] {
            super::super::qd_confirmation(
                &state,
                sender,
                key,
                on,
                crate::network_stamp::Stamp::raw(time),
            );
        }
        assert_eq!(
            state.gse.lock().unwrap().operational.qd.status(3000),
            QdStatus::AwaitingAck
        );
        super::super::qd_confirmation(
            &state,
            "AB",
            key,
            true,
            crate::network_stamp::Stamp::raw(1001),
        );
        assert!(matches!(
            state.gse.lock().unwrap().operational.qd.status(3000),
            QdStatus::Settling { remaining_ms: 5000 }
        ));
        cleanup(&state);
    }
    #[tokio::test]
    async fn durable_armed_publication_is_mode_sensitive_and_once_only() {
        crate::mode_suite!(Normal, TestFire, Testing);
        if crate::operator_queue::isolated_case(
            module_path!(),
            "durable_armed_publication_is_mode_sensitive_and_once_only",
        ) {
            return;
        }
        let state = fixture().await;
        // The final phase now requires actual SDK admission, not just the old
        // RAM mutation before a failed unknown-clock submission. Match main's
        // initialized managed registry and this fixture's known native UTC.
        let _ = crate::network_variables::flight_state();
        let router = state.topology_router.get().unwrap();
        router
            .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
                1_793_000_000_000,
            ))
            .unwrap();
        crate::network_variables::initialize_for_state(&state, router).unwrap();
        let mut updates = state.state_tx.subscribe();
        publish_qualified_flight_armed(&state);
        assert!(
            updates.try_recv().is_err(),
            "Incomplete qualification must not arm FC"
        );
        {
            let mut rt = state.gse.lock().unwrap();
            for milestone in [
                Milestone::SelfTest,
                Milestone::NitrogenTest,
                Milestone::FillTarget,
            ] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, 0)
                    .unwrap();
            }
            rt.engine.status.phase = Phase::Paused;
            rt.operational.persist_error = Some("simulated durable write failure".into());
        }
        publish_qualified_flight_armed(&state);
        assert!(
            updates.try_recv().is_err(),
            "A failed durable save must not arm FC"
        );
        state.gse.lock().unwrap().operational.persist_error = None;
        publish_qualified_flight_armed(&state);
        if crate::runtime_mode::is_test_fire() {
            assert!(updates.try_recv().is_err());
            assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
        } else {
            assert_eq!(updates.try_recv().unwrap().state, FlightState::Armed);
            publish_qualified_flight_armed(&state);
            assert!(
                updates.try_recv().is_err(),
                "Repeated ticks must not republish Armed"
            );
        }
        cleanup(&state);
    }
    #[cfg(feature = "firmware_sim")]
    #[test]
    fn qd_dispatch_uses_the_explicit_model_source_epoch_without_changing_wall_mode() {
        crate::mode_suite!(Normal, TestFire, Testing);
        const NAME: &str = "gse::operational_policy::tests::qd_dispatch_uses_the_explicit_model_source_epoch_without_changing_wall_mode";
        if let Ok(mode) = std::env::var("GS_QD_CLOCK_CHILD") {
            if mode == "model" {
                assert_eq!(qd_dispatch_stamp(None).ms, 1_767_225_612_345);
                assert_eq!(
                    qd_dispatch_stamp(None).ms,
                    1_767_225_612_345,
                    "Paused model must not advance the dispatch watermark"
                );
            } else {
                let before = crate::telemetry_task::get_current_timestamp_ms();
                let dispatched = qd_dispatch_stamp(None).ms as u64;
                let after = crate::telemetry_task::get_current_timestamp_ms();
                assert!((before..=after).contains(&dispatched));
            }
            return;
        }
        let dir = std::env::temp_dir().join(format!("gse-qd-clock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clock");
        std::fs::write(&path, "12345").unwrap();
        for mode in ["model", "wall"] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", NAME, "--test-threads=1"])
                .env("GS_QD_CLOCK_CHILD", mode)
                .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000");
            if mode == "model" {
                child.env("GS_SIM_CLOCK_FILE", &path);
            } else {
                child.env_remove("GS_SIM_CLOCK_FILE");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn flight_launch_waits_five_seconds_from_qd_ack_and_rechecks_live_gates() {
        crate::mode_suite!(Normal, Testing);
        const NAME: &str = "gse::operational_policy::tests::flight_launch_waits_five_seconds_from_qd_ack_and_rechecks_live_gates";
        if std::env::var_os("GS_QD_GATES_CHILD").is_none() {
            let clock =
                std::env::temp_dir().join(format!("gse-qd-gates-clock-{}", std::process::id()));
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", NAME, "--test-threads=1"])
                .env("GS_QD_GATES_CHILD", "1")
                .env("GS_SIM_MODE", "0");
            if cfg!(feature = "firmware_sim") {
                std::fs::write(&clock, "0").unwrap();
                child
                    .env("GS_SIM_CLOCK_FILE", &clock)
                    .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000");
            } else {
                child.env_remove("GS_SIM_CLOCK_FILE");
            }
            let output = child.output().unwrap();
            if cfg!(feature = "firmware_sim") {
                std::fs::remove_file(clock).unwrap();
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        for revoke in [
            "none",
            "gps",
            "fc-route",
            "five-second-valves",
            "ten-second-valves",
            "one-second-valves",
            "board-abort-clear",
            "host-stop-clear",
        ] {
            queued_flight_launch_scenario(revoke).await;
        }
    }
    async fn queued_flight_launch_scenario(revoke: &str) {
        let (commands, mut received) = tokio::sync::mpsc::channel(8);
        let (state, modeled_fill_side) = fixture_with_status_sender(commands).await;
        let mut notices = state.notifications_tx.subscribe();
        let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
        {
            let mut rt = state.gse.lock().unwrap();
            for milestone in [
                Milestone::SelfTest,
                Milestone::NitrogenTest,
                Milestone::FillTarget,
            ] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, 0)
                    .unwrap();
            }
            rt.operational.saved.fill_target_kg = Some(target);
            rt.engine.status.phase = Phase::Paused;
            rt.observe_mass(Some(target));
            assert!(
                !operational_launch_allowed(&state, &rt),
                "flight requires FC routes and GPS, even with completed fill checks"
            );
        }
        let router = state.topology_router.get().unwrap();
        let radio = router.add_side_packed("simulated_radio", |_| Ok(()));
        let announce = sedsnet::discovery::build_discovery_announce(
            "FC",
            123,
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        )
        .unwrap();
        router
            .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), radio)
            .unwrap();
        router.process_all_queues_with_timeout(0).unwrap();
        state.mark_board_seen("FC", crate::telemetry_task::get_current_timestamp_ms());
        crate::antenna::observe(&crate::types::TelemetryRow {
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            data_type: "GPS_DATA".into(),
            sender_id: "RF".into(),
            values: vec![Some(43.0), Some(-78.0), Some(150.0)],
            over_range: 0,
            over_range_low: 0,
        });
        crate::igt::ready_for_test(&state);
        assert!(operational_launch_allowed(
            &state,
            &state.gse.lock().unwrap()
        ));
        crate::gse::qualified_launch_proofs_for_test(&state);
        // Isolate the inherited ACK+five-second settle policy with a modeled
        // already-accepted legacy dispatch. Actual public/GSE retraction now
        // owns durable MotionV2 provenance and the independent 25 s gate; its
        // real SDK path is exercised by actuator_plumbing::http_tests.
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            rt.operational.qd.dispatched(now);
            rt.operational.qd_dispatch_stamp = Some(qd_dispatch_stamp(None));
            rt.operational.qd_launch_admission = None;
            assert_eq!(rt.operational.qd.status(now), QdStatus::AwaitingAck);
        }
        assert!(handle_operational_command(
            &state,
            &TelemetryCommand::Launch,
            None,
            crate::board_abort::capture_launch_revision_named(&state, "Launch"),
        ));
        assert!(
            received.try_recv().is_err(),
            "queued launch cannot run before a fresh QD ACK"
        );
        let mut seen = Vec::new();
        while let Ok(messages) = notices.try_recv() {
            seen.extend(messages);
        }
        assert!(
            seen.iter()
                .any(|notice| notice.message.contains("waiting for QD acknowledgement"))
        );
        let dispatched = state
            .gse
            .lock()
            .unwrap()
            .operational
            .qd_dispatch_stamp
            .unwrap();
        super::super::qd_confirmation(
            &state,
            "AB",
            crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8,
            true,
            crate::network_stamp::Stamp::new(dispatched.epoch, dispatched.ms + 1),
        );
        let acknowledged_at = state.gse.lock().unwrap().now();
        assert!(handle_operational_command(
            &state,
            &TelemetryCommand::Launch,
            None,
            crate::board_abort::capture_launch_revision_named(&state, "Launch"),
        ));
        let mut seen = Vec::new();
        while let Ok(messages) = notices.try_recv() {
            seen.extend(messages);
        }
        assert!(
            seen.iter()
                .any(|notice| notice.message.contains("QD settling")
                    && notice.message.contains("seconds remaining"))
        );
        let original = state
            .gse
            .lock()
            .unwrap()
            .operational
            .qd_launch_admission
            .unwrap();
        let exact_model = crate::simulation_clock_ms().is_some();
        let before = if exact_model { 4999 } else { 4900 };
        let ready = if exact_model { 5000 } else { 5100 };
        for (advance, should_launch) in [
            (before, false),
            (ready, matches!(revoke, "none" | "one-second-valves")),
        ] {
            if exact_model {
                let clock =
                    std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
                let next = clock.with_extension("next");
                std::fs::write(&next, (acknowledged_at + advance).to_string()).unwrap();
                std::fs::rename(next, clock).unwrap();
                for board in [
                    Board::GatewayBoard,
                    Board::ValveBoard,
                    Board::ActuatorBoard,
                    Board::DaqBoard,
                    Board::FlightComputer,
                ] {
                    state.mark_board_seen(
                        board.sender_id(),
                        crate::telemetry_task::get_current_timestamp_ms(),
                    );
                }
            }
            if advance == ready {
                match revoke {
                    "gps" => crate::antenna::clear_rocket_fix_for_test(),
                    "fc-route" => {
                        router.remove_side(radio).unwrap();
                    }
                    "board-abort-clear" => {
                        let board = Board::ActuatorBoard;
                        state
                            .board_abort
                            .observe_abort(board, Instant::now(), 10_000);
                        let at = Instant::now();
                        state.board_abort.observe_status(
                            board,
                            42,
                            8,
                            1,
                            Some(1),
                            false,
                            true,
                            at,
                            state.board_abort.query_revision(board),
                            at,
                            10_001,
                        );
                        assert_eq!(state.board_abort.masks().0, 0);
                    }
                    "host-stop-clear" => {
                        state.manual_abort_intent.request_untimed();
                        state.manual_abort_intent.try_claim().unwrap().accepted();
                        crate::board_abort::synchronize_stop_revision(&state);
                        assert_eq!(state.board_abort.masks().0, 0);
                    }
                    _ => (),
                }
            }
            let mut rt = state.gse.lock().unwrap();
            rt.clock = Instant::now() - std::time::Duration::from_millis(acknowledged_at + advance);
            rt.observe_pressure(Some(0.0));
            rt.observe_mass(Some(target));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            if matches!(
                revoke,
                "five-second-valves" | "ten-second-valves" | "one-second-valves"
            ) {
                let period = match revoke {
                    "five-second-valves" => 5000,
                    "ten-second-valves" => 10000,
                    _ => 1000,
                };
                // Periodic closed reports begin at t=1000. At QD Ready t=5000,
                // old5s/10s cadences have only t=1000 evidence;1Hz has t=5000.
                let now = rt.now();
                let stamp = 1000 + now.saturating_sub(1000) / period * period;
                for valve in rt.valves.iter_mut().flatten() {
                    valve.at_ms = stamp;
                }
            }
            drop(rt);
            operational_tick(&state, true);
            if should_launch {
                assert!(matches!(received.try_recv(),
                    Ok(TelemetryCommand::QueuedOperator { generation, command , .. })
                        if generation == crate::gse::automatic_generation(&state)
                            && matches!(*command, TelemetryCommand::Launch)));
            } else {
                assert!(received.try_recv().is_err());
            }
        }
        if !matches!(revoke, "none" | "one-second-valves") {
            assert!(
                !state.gse.lock().unwrap().operational.qd.queued(),
                "Lost live prerequisites must cancel the queued launch"
            );
            assert_ne!(
                state
                    .gse
                    .lock()
                    .unwrap()
                    .operational
                    .saved
                    .qualification
                    .stage(),
                gse_sequence::qualification::MissionStage::Fire
            );
        }
        operational_tick(&state, true);
        assert!(
            received.try_recv().is_err(),
            "the queued launch is dispatched once"
        );
        if matches!(revoke, "board-abort-clear" | "host-stop-clear") {
            assert!(!original.remains_current(&state));
            // Independent final-admission proof: every real SDK launch queue
            // call rejects the original revision even though Abort is cleared.
            assert!(
                !crate::gse::queue_controller_with_launch_revision(
                    &state,
                    router,
                    crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                    &[1],
                    Some(original.board_abort_revision)
                )
                .unwrap()
            );
            // Only the independent fresh SDK-positive premise changes. All
            // earlier QD/GPS/route/revision/Abort/Stop negatives above remain
            // modeled with their original clocks and assertions.
            router.remove_side(modeled_fill_side).unwrap();
            for board in crate::board_abort::BOARDS {
                if matches!(board, Board::ActuatorBoard | Board::ValveBoard) {
                    continue;
                }
                let at = Instant::now();
                state.board_abort.observe_status(
                    board,
                    42,
                    8,
                    2,
                    Some(1),
                    false,
                    true,
                    at,
                    state.board_abort.query_revision(board),
                    at,
                    10_002,
                );
            }
            // Other five board prerequisites remain explicitly MODELED. The
            // ignition pair alone is now genuine queried SDK evidence on the
            // exact enqueue Router, with no competing fake GB controller route.
            let _actual_pair =
                crate::ignition_pair::fixture::Peers::warm_pair_only(&state, router.clone()).await;
            assert!(state.board_abort.ignition_pair_current());
            let fresh = crate::board_abort::capture_launch_revision_named(&state, "Launch");
            assert!(
                crate::gse::queue_controller_with_launch_revision(
                    &state,
                    router,
                    crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                    &[1],
                    fresh
                )
                .unwrap(),
                "a distinct explicit intent still reaches the actual SDK owner"
            );
        }
        cleanup(&state);
    }
    #[tokio::test]
    async fn stabilized_below_target_does_not_qualify_launch() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let mut rt = state.gse.lock().unwrap();
        rt.operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, 0)
            .unwrap();
        rt.operational.saved.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.1,
            samples: 20,
        });
        rt.operational
            .saved
            .qualification
            .complete(Milestone::NitrogenTest, 0)
            .unwrap();
        rt.operational.running = true;
        rt.engine.status.phase = Phase::Paused;
        let reporting_input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::PauseSetup, reporting_input);
        assert!(!rt.operational.saved.qualification.launch_qualified());
        drop(rt);
        cleanup(&state);
    }
    #[tokio::test]
    async fn lost_fill_board_latches_fault_and_cancels_pending_launch() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        state.gse.lock().unwrap().operational.running = true;
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(Instant::now() - std::time::Duration::from_secs(6));
        assert!(operational_tick(&state, true));
        assert_eq!(
            state
                .gse
                .lock()
                .unwrap()
                .operational
                .saved
                .qualification
                .fault(),
            Some(Fault::TopologyLost)
        );
        cleanup(&state);
    }
    mod inherited_freshness_diagnostic {
        use super::*;
        use std::time::{Duration, Instant};
        async fn ready() -> Arc<AppState> {
            let state = fixture().await;
            let mut rt = state.gse.lock().unwrap();
            real_clock(&mut rt);
            assert!(
                rt.test_now_ms.is_none(),
                "must exercise real monotonic clock"
            );
            rt.operational
                .saved
                .qualification
                .complete(Milestone::SelfTest, 0)
                .unwrap();
            rt.operational.saved.baseline = Some(gse_sequence::Baseline {
                average_psi: 0.,
                min_psi: 0.,
                max_psi: 0.,
                noise_psi: 0.1,
                samples: 50,
            });
            rt.observe_pressure(Some(0.));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            drop(rt);
            state
        }
        fn facts(rt: &Runtime, input: Inputs) -> serde_json::Value {
            let fresh = input.pressure.filter(|p| {
                p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2000
            });
            let config_valid = rt.engine.config.validate().is_ok();
            let limit = rt
                .engine
                .config
                .pressure_limit(rt.engine.nitrous_target_psi, 50.)
                .is_ok_and(|limit| limit > rt.engine.nitrous_target_psi);
            let nitrogen = rt.engine.status.nitrogen_passed || rt.engine.status.nitrogen_overridden;
            let phase = matches!(rt.engine.status.phase, Phase::Passed | Phase::Paused);
            let zero = fresh.is_some_and(|p| {
                rt.engine
                    .status
                    .baseline
                    .as_ref()
                    .is_some_and(|b| b.is_zero(p.value))
            });
            let actual = rt.engine.allows(Action::StartFill, input);
            assert_eq!(
                actual,
                input.prelaunch
                    && input.interlock
                    && config_valid
                    && fresh.is_some()
                    && limit
                    && nitrogen
                    && phase
                    && zero
            );
            serde_json::json!({"now_ms":input.now_ms,"pressure_at_ms":input.pressure.map(|p|p.at_ms),"pressure_age_ms":input.pressure.map(|p|input.now_ms.saturating_sub(p.at_ms)),"prelaunch":input.prelaunch,"interlock":input.interlock,"config_valid":config_valid,"fresh_pressure":fresh.is_some(),"pressure_limit":limit,"nitrogen_evidence":nitrogen,"phase":phase,"zero_baseline_with_fresh_pressure":zero,"allows":actual})
        }
        #[tokio::test]
        async fn real_persist_hold_expires_old_input_then_new_reports_restore_current_context() {
            crate::mode_suite!(Normal, TestFire, Testing);
            let state = ready().await;
            let (path, original) = {
                let rt = state.gse.lock().unwrap();
                (rt.operational.path.clone().unwrap(), rt.pressure.unwrap())
            };
            let (entered, release) = operational::persist_diagnostic::arm(path);
            let helper = std::thread::spawn(move || {
                let at = entered.recv_timeout(Duration::from_secs(10)).unwrap();
                std::thread::sleep(Duration::from_millis(2200));
                let held = at.elapsed();
                release.send(()).unwrap();
                held
            });
            let wall = Instant::now();
            apply_cold_flow_override(&state, "alice", "Diagnostic real persistence hold").unwrap();
            let held = helper.join().unwrap();
            assert!(held >= Duration::from_millis(2200));
            let mut rt = state.gse.lock().unwrap();
            assert_eq!(rt.pressure.unwrap().at_ms, original.at_ms);
            let old_input = rt.input(true, true);
            let old = facts(&rt, old_input);
            assert_eq!(old["allows"], false);
            assert_eq!(old["fresh_pressure"], false);
            for field in [
                "prelaunch",
                "interlock",
                "config_valid",
                "pressure_limit",
                "nitrogen_evidence",
                "phase",
            ] {
                assert_eq!(old[field], true, "{field}");
            }
            println!(
                "PERSIST_FRESHNESS old={old} actual_barrier_ms={} total_wall_ms={}",
                held.as_millis(),
                wall.elapsed().as_millis()
            );
            // A new receipt through the actual observer, not a mutation of old Sample.at_ms.
            rt.observe_pressure(Some(0.));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            let new_sample = rt.pressure.unwrap();
            assert!(new_sample.at_ms > original.at_ms);
            assert_eq!(original.at_ms, old_input.pressure.unwrap().at_ms);
            let new_input = rt.input(true, true);
            let new = facts(&rt, new_input);
            assert_eq!(new["allows"], true);
            println!(
                "PERSIST_FRESHNESS genuine_new_reports={new} original_stamp_retained={}",
                original.at_ms
            );
            drop(rt);
            cleanup(&state);
        }
        #[tokio::test]
        async fn fresh_reports_do_not_repair_changed_prelaunch_or_interlock() {
            crate::mode_suite!(Normal, TestFire, Testing);
            let state = ready().await;
            apply_cold_flow_override(&state, "alice", "Context negative control").unwrap();
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            let input = rt.input(true, true);
            assert_eq!(facts(&rt, input)["allows"], true);
            drop(rt);
            state.set_local_flight_state(FlightState::Ascent);
            {
                let mut rt = state.gse.lock().unwrap();
                rt.observe_pressure(Some(0.));
                let changed_state = rt.input(
                    prelaunch(&state),
                    interlock(&state, &state.action_policy_snapshot()),
                );
                let denied = facts(&rt, changed_state);
                assert_eq!(denied["allows"], false);
                assert_eq!(denied["fresh_pressure"], true);
                assert_eq!(denied["prelaunch"], false);
                println!("PERSIST_FRESHNESS actual_state_Ascent={denied}");
            }
            state.set_local_flight_state(FlightState::Idle);
            // Production policy decoration acquires GSE; never call it while
            // the test already holds that mutex.
            let mut policy = state.action_policy_snapshot();
            policy.key_enabled = false;
            state.set_action_policy(policy);
            {
                let mut rt = state.gse.lock().unwrap();
                rt.observe_pressure(Some(0.));
                let changed_interlock = rt.input(
                    prelaunch(&state),
                    interlock(&state, &state.action_policy_snapshot()),
                );
                let denied = facts(&rt, changed_interlock);
                assert_eq!(denied["allows"], false);
                assert_eq!(denied["fresh_pressure"], true);
                assert_eq!(denied["interlock"], false);
                println!("PERSIST_FRESHNESS actual_key_interlock_disabled={denied}");
            }
            cleanup(&state);
        }
        #[tokio::test]
        async fn fresh_reports_do_not_repair_unsafe_changed_ceiling() {
            crate::mode_suite!(Normal, TestFire, Testing);
            let state = ready().await;
            apply_cold_flow_override(&state, "alice", "Configuration negative control").unwrap();
            let mut rt = state.gse.lock().unwrap();
            rt.engine.config.pressure_ceiling_psi = Some(1.);
            rt.observe_pressure(Some(0.));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            let input = rt.input(true, true);
            let denied = facts(&rt, input);
            assert_eq!(denied["allows"], false);
            assert_eq!(denied["fresh_pressure"], true);
            println!("PERSIST_FRESHNESS changed_ceiling={denied}");
            drop(rt);
            cleanup(&state);
        }
    }
    #[tokio::test]
    async fn cold_flow_override_requires_real_self_test_and_live_safe_inputs() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
        {
            let mut rt = state.gse.lock().unwrap();
            rt.operational
                .saved
                .qualification
                .complete(Milestone::SelfTest, 0)
                .unwrap();
            rt.operational.saved.baseline = Some(gse_sequence::Baseline {
                average_psi: 0.0,
                min_psi: 0.0,
                max_psi: 0.0,
                noise_psi: 0.1,
                samples: 50,
            });
            rt.observe_valve(9, true);
        }
        assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_valve(9, false);
            rt.observe_pressure(Some(2.0));
        }
        assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
        state.gse.lock().unwrap().observe_pressure(Some(0.0));
        apply_cold_flow_override(&state, "alice", "External cold flow reviewed").unwrap();
        // The positive assertion models continuing telemetry after durable I/O.
        // Emit new observations; never renew the timestamp of the old sample.
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.0));
            for key in KEYS {
                rt.observe_valve(key, false);
            }
        }
        let rt = state.gse.lock().unwrap();
        assert!(!rt.engine.status.nitrogen_passed);
        assert!(rt.engine.status.nitrogen_overridden);
        assert!(rt.engine.allows(Action::StartFill, rt.input(true, true)));
        let saved = operational::Saved::load(rt.operational.path.as_ref().unwrap()).unwrap();
        assert_eq!(
            saved.qualification.nitrogen_override().unwrap().operator,
            "alice"
        );
        assert!(!saved.qualification.completed(Milestone::NitrogenTest));
        drop(rt);
        cleanup(&state);
    }
    #[tokio::test]
    async fn durable_fire_intent_is_once_only_and_prevents_restart_abort_or_valve_setup() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let path = armed_fixture_for_test(&state, state.topology_router.get().unwrap());
        commit_fire_intent(&state).unwrap();
        assert!(commit_fire_intent(&state).is_err());
        let saved = operational::Saved::load(&path).unwrap();
        assert_eq!(
            saved.qualification.stage(),
            gse_sequence::qualification::MissionStage::Fire
        );
        assert!(!saved.qualification.nitrogen_satisfied());
        assert!(saved.pending_checklists.is_empty());
        // Missing FC flight state immediately after restart must not reactivate GSE automation.
        state.set_local_flight_state(FlightState::Idle);
        assert!(!automatic_abort_allowed(&state));
        assert!(
            crate::telemetry_task::command_at_dispatch(
                &state,
                TelemetryCommand::AutomaticAbort {
                    generation: crate::gse::automatic_generation(&state)
                }
            )
            .is_none(),
            "Delayed automatic abort must stay blocked after durable Fire even if local state restarted Idle"
        );
        assert!(
            matches!(
                crate::telemetry_task::command_at_dispatch(&state, TelemetryCommand::Abort),
                Some(TelemetryCommand::Abort)
            ),
            "Manual abort authority remains explicit"
        );
        assert!(operational_tick(&state, false));
        check_report_safety(&state);
        assert_eq!(
            state
                .gse
                .lock()
                .unwrap()
                .operational
                .saved
                .qualification
                .fault(),
            None
        );
        assert!(state.gse.lock().unwrap().engine.claimed);
        cleanup(&state);
        let _ = std::fs::remove_file(path);
    }
    #[tokio::test]
    async fn paused_fill_and_armed_mission_keep_connectivity_protection_while_fc_state_is_idle() {
        crate::mode_suite!(Normal, TestFire, Testing);
        for armed in [false, true] {
            let state = fixture().await;
            {
                let mut rt = state.gse.lock().unwrap();
                for milestone in [Milestone::SelfTest, Milestone::NitrogenTest] {
                    rt.operational
                        .saved
                        .qualification
                        .complete(milestone, 0)
                        .unwrap();
                }
                rt.operational.saved.baseline = Some(gse_sequence::Baseline {
                    average_psi: 0.0,
                    min_psi: 0.0,
                    max_psi: 0.0,
                    noise_psi: 0.1,
                    samples: 50,
                });
                rt.operational.saved.qualification.begin_fill(0).unwrap();
                if armed {
                    rt.operational
                        .saved
                        .qualification
                        .complete(Milestone::FillTarget, 0)
                        .unwrap();
                    rt.operational.saved.fill_target_kg = Some(8.0);
                }
                rt.operational.running = false;
                rt.engine.status.phase = Phase::Paused;
            }
            state
                .board_status
                .lock()
                .unwrap()
                .get_mut(&Board::ValveBoard)
                .unwrap()
                .last_seen_instant = Some(Instant::now() - std::time::Duration::from_secs(6));
            assert!(operational_tick(&state, true));
            {
                // Lost routes are missing data: the filled hold re-closes and
                // waits for the operator; no relief and no qualification latch.
                let rt = state.gse.lock().unwrap();
                assert_eq!(rt.operational.saved.qualification.fault(), None);
                assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
                assert_eq!(rt.engine.failure(), Some("Fill-system connectivity lost"));
                assert!(!operational_launch_allowed(&state, &rt));
            }
            assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
            assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
            assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
            assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
            // Repeated unhealthy ticks do not re-issue the pause.
            state.pending_umbilical_valve_states.lock().unwrap().clear();
            operational_tick(&state, true);
            assert!(
                state
                    .pending_umbilical_valve_states
                    .lock()
                    .unwrap()
                    .is_empty()
            );
            cleanup(&state);
        }
    }
    #[tokio::test]
    async fn accepted_mass_cutoff_can_arm_without_requiring_an_unreachable_exact_float_target() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = fixture().await;
        let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
        let mut rt = state.gse.lock().unwrap();
        for milestone in [Milestone::SelfTest, Milestone::NitrogenTest] {
            rt.operational
                .saved
                .qualification
                .complete(milestone, 0)
                .unwrap();
        }
        rt.operational.saved.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.1,
            samples: 50,
        });
        rt.operational.saved.qualification.begin_fill(0).unwrap();
        rt.operational.running = true;
        rt.operational.target_reached = Some(target);
        rt.engine.status.phase = Phase::Paused;
        rt.observe_mass(Some(target * 0.996));
        let reporting_input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::PauseSetup, reporting_input);
        assert_eq!(
            rt.operational.saved.qualification.stage(),
            gse_sequence::qualification::MissionStage::Armed
        );
        assert!(rt.operational.saved.qualification.launch_qualified());
        assert!(rt.fill_cutoff.target_met(target * 0.996, target));
        assert!(!rt.fill_cutoff.target_met(target * 0.98, target));
        assert!(!rt.fill_cutoff.target_met(f32::NAN, target));
        drop(rt);
        cleanup(&state);
    }
}

#[cfg(test)]
mod automatic_phase_tests;
