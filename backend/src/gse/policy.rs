//! Command admission policy: interlocks, refusal reasons and policy decoration.

use super::*;

/// Why the supply interlock refuses opening Nitrogen or Nitrous (the one
/// rule command_allowed applies), so a refusal names it.
pub(super) fn supply_refusal(
    state: &AppState,
    rt: &Runtime,
    cmd: &TelemetryCommand,
) -> Option<&'static str> {
    if !state.supply_enforcement_enabled() {
        return None;
    }
    supply_refusal_at(rt, rt.now(), cmd)
}
pub(super) fn supply_refusal_at(
    rt: &Runtime,
    now: u64,
    cmd: &TelemetryCommand,
) -> Option<&'static str> {
    let closed = |index: usize| {
        rt.valves[index].is_some_and(|v| {
            !v.open && v.at_ms <= now && now - v.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS
        })
    };
    match cmd {
        TelemetryCommand::Nitrogen if !rt.valves[3].is_some_and(|v| v.open) => {
            if rt.engine.nitrous_session() {
                Some(
                    "Supply interlock: a nitrous fill session is active, so Nitrogen stays closed.",
                )
            } else if !closed(4) {
                Some(
                    "Supply interlock: Nitrous must read closed within the last 2 s before Nitrogen opens (no fresh Valve Board report).",
                )
            } else {
                None
            }
        }
        TelemetryCommand::Nitrous if !rt.valves[4].is_some_and(|v| v.open) && !closed(3) => Some(
            "Supply interlock: Nitrogen must read closed within the last 2 s before Nitrous opens (no fresh Valve Board report).",
        ),
        _ => None,
    }
}
/// The specific reason command_allowed refuses `cmd`, for the refusal message.
pub fn command_refusal_reason(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    if let Some(reason) = crate::sequence_access::refusal(state, cmd) {
        return Some(reason.into());
    }
    if let Some(reason) = mass_lock::lock_refusal_now(state, cmd)
        .or_else(|| fill_source::start_refusal_now(state, cmd))
    {
        return Some(reason.into());
    }
    // A fill start while the fill mass limit cannot be watched: the reason
    // when nothing else refuses it.
    let unwatched = mass_lock::start_unwatched_now(state, cmd).map(String::from);
    if super::command_allowed_before_fill_limit(state, cmd) != Some(false) {
        return unwatched;
    }
    let policy = state.action_policy_snapshot();
    let is_prelaunch = prelaunch(state);
    let cold_flow_active = cold_flow::active(state);
    let seeded_hold = overpressure::seeded_hold_refusal(state, cmd);
    let rt = state.gse.lock().unwrap();
    if overpressure::command_allowed(&rt, cmd) == Some(false) {
        return Some("The tank overpressure latch owns the valves; only relief-direction controls are available.".into());
    }
    if let Some(reason) = overpressure::degraded_refusal(&rt, cmd).or(seeded_hold) {
        return Some(reason);
    }
    if let Some(reason) =
        fill_dump::sequence_refusal(&rt.fill_dump, crate::sequences::command_name(cmd))
    {
        return Some(reason.into());
    }
    if let Some(reason) = supply_refusal(state, &rt, cmd) {
        return Some(reason.into());
    }
    if cold_flow_active && !cold_flow::manual_handoff(cmd) {
        return Some("Auto Cold Flow owns the GSE; pause, cancel or abort it first.".into());
    }
    if !crate::runtime_mode::is_hitl()
        && rt.operational.saved.qualification.fault().is_some()
        && valve_command(cmd)
    {
        return Some(
            "A GSE qualification fault is latched; only closing commands are available.".into(),
        );
    }
    if matches!(
        crate::sequences::command_name(cmd),
        "Launch" | "GroundStationLaunch" | "RetractPlumbing"
    ) && let Some(reason) = launch_mass_refusal(state, &rt)
    {
        return Some(reason);
    }
    if let Some(action) = action(cmd) {
        let input = rt.input(is_prelaunch, interlock(state, &policy));
        return rt.engine.refusal_reason(action, input).or(unwatched);
    }
    if rt.engine.active() {
        return Some("A GSE sequence is running.".into());
    }
    unwatched
}
pub(super) fn sequence_button_enabled(engine: &Engine, action: Action, input: Inputs) -> bool {
    if crate::runtime_mode::is_hitl() {
        input.prelaunch
            && input.interlock
            && (action != Action::SelfTest
                || (engine.config.dry_self_test_confirmed
                    && !engine.status.self_test_locked
                    && !engine.active()))
    } else {
        engine.allows(action, input)
    }
}
pub fn decorate_policy(state: &AppState, policy: &mut ActionPolicyMsg) {
    let is_prelaunch = prelaunch(state);
    let fill_waits = fill_resume_awaits_retirement(state);
    let automatic_zero_on = fill_zero::automatic_zero_on(state);
    let rt = state.gse.lock().unwrap();
    let input = rt.input(is_prelaunch, interlock(state, policy));
    policy.controls.retain(|c| c.cmd != "Turbocharge");
    // Tank overpressure protection degraded: nothing that raises tank pressure.
    let degraded = rt.overpressure.lock().degraded(rt.now());
    let turbo_enabled = degraded.is_none() && turbocharge::allowed(state, &rt, input);
    policy.controls.push(ActionControl {
        attempt_message: None,
        confirm: None,
        disabled_reason: (!turbo_enabled).then(|| {
            degraded
                .clone()
                .or_else(|| turbocharge::configuration_reason(&rt).map(str::to_owned))
                .or_else(|| {
                    rt.engine
                        .refusal_reason(Action::StartFill, input)
                        .filter(|_| !input.prelaunch || !input.interlock)
                })
                .unwrap_or_else(|| {
                    "Supercharge runs only during a fill, after the nitrogen test passes.".into()
                })
        }),
        requested: None,
        network_note: None,
        progress: None,
        cmd: "Turbocharge".into(),
        enabled: turbo_enabled,
        blink: BlinkMode::None,
        actuated: Some(rt.turbocharge.is_some()),
    });
    for (cmd, action) in ACTIONS {
        // HITL buttons accept a sequence request whenever manual controls are
        // unlocked. Execution still goes through Engine::allows/request below.
        let enabled = if action == Action::PauseFill && rt.turbocharge.is_some() {
            input.prelaunch && input.interlock
        } else {
            sequence_button_enabled(&rt.engine, action, input)
        };
        let enabled =
            enabled && (crate::runtime_mode::is_hitl() || operational_action_allowed(&rt, action));
        let waits = action == Action::StartFill && fill_waits;
        let refused_degraded = degraded
            .clone()
            .filter(|_| matches!(action, Action::StartFill | Action::NitrogenTest));
        let enabled = enabled && !waits && refused_degraded.is_none();
        policy.controls.retain(|c| c.cmd != cmd);
        // Say why it is disabled: the engine names the missing step.
        let reason = if let Some(reason) = refused_degraded {
            Some(reason)
        } else if waits {
            Some(RETIREMENT_PENDING.into())
        } else if enabled {
            None
        } else {
            Some(rt.engine.refusal_reason(action, input).unwrap_or_else(|| {
                "Not available at this step of the operational sequence.".into()
            }))
        };
        policy.controls.push(ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: reason,
            requested: None,
            network_note: None,
            progress: None,
            cmd: cmd.into(),
            enabled,
            blink: BlinkMode::None,
            actuated: Some(match action {
                Action::StartFill => rt.engine.status.phase == Phase::Filling,
                Action::PauseFill => rt.engine.status.phase == Phase::Paused,
                Action::NitrogenTest => rt.engine.status.nitrogen_passed,
                _ => false,
            }),
        });
    }
    if crate::runtime_mode::is_hitl() {
        policy
            .controls
            .retain(|c| c.cmd != "ToggleGroundStationControl");
        policy.controls.push(ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: None,
            requested: None,
            network_note: None,
            progress: None,
            cmd: "ToggleGroundStationControl".into(),
            enabled: true,
            blink: BlinkMode::None,
            actuated: Some(rt.ground_station_control),
        });
    }
    if rt.engine.active() {
        for c in &mut policy.controls {
            if [
                "Launch",
                "GroundStationLaunch",
                "Igniter",
                "IgniterSequence",
                "Postinit",
                "RetractPlumbing",
            ]
            .contains(&c.cmd.as_str())
            {
                c.enabled = false;
                c.blink = BlinkMode::None;
            }
        }
    }
    if !crate::runtime_mode::is_hitl() {
        let ready = input.prelaunch && input.interlock && operational_launch_allowed(state, &rt);
        let mass_reason = launch_mass_refusal(state, &rt);
        for control in &mut policy.controls {
            if matches!(
                control.cmd.as_str(),
                "Launch" | "GroundStationLaunch" | "RetractPlumbing"
            ) {
                control.enabled = ready
                    && (control.cmd == "RetractPlumbing"
                        || crate::runtime_mode::is_test_fire_or_igt()
                        || !matches!(
                            rt.operational.qd.status(rt.now()),
                            QdStatus::NotStarted | QdStatus::AckTimedOut
                        ));
                control.disabled_reason = if control.enabled {
                    None
                } else {
                    mass_reason.clone()
                };
                control.blink = if rt.operational.qd.queued() {
                    BlinkMode::Fast
                } else {
                    BlinkMode::None
                };
            }
        }
    }
    // A supply open during a seeded FC hold asks first (the station refuses
    // the unconfirmed press: `overpressure::supply_open_refusal`).
    for control in &mut policy.controls {
        let cmd = match control.cmd.as_str() {
            "Nitrogen" => TelemetryCommand::Nitrogen,
            "Nitrous" => TelemetryCommand::Nitrous,
            _ => continue,
        };
        control.confirm = overpressure::supply_open_needs_confirmation(state, &cmd)
            .then(overpressure::supply_open_confirmation);
    }
    // The fill mass limit, the fill source and the zero warning, in this
    // order: a refused Start fill asks no question.
    mass_lock::decorate_policy(state, &rt, policy);
    if let Some(reason) = fill_source::start_refusal(
        state.fill_targets_snapshot().fill_source,
        &TelemetryCommand::StartFill,
    ) {
        for control in &mut policy.controls {
            if control.cmd == "StartFill" {
                control.enabled = false;
                control.disabled_reason = Some(reason.into());
                control.blink = BlinkMode::None;
            }
        }
    }
    fill_zero::decorate_policy(state, &rt, automatic_zero_on, policy);
    drop(rt);
    fill_dump::decorate_policy(state, policy);
}
pub(super) fn apply(state: &Arc<AppState>, effects: Effects) {
    if !effects.valves.is_empty() {
        state.gse.lock().unwrap().effects_queued = true;
        if let Some(router) = state.topology_router.get() {
            for (index, open) in effects.valves {
                // Decided before a tank overpressure took the valves: nothing
                // re-opens a supply or the main valve, or re-closes the relief.
                if open != matches!(index, 1 | 2) && state.gse.overpressure.owns_valves() {
                    continue;
                }
                // The fill mass limit: no sequence opens Nitrous while it locks.
                if index == 4 && open && state.gse.lock().unwrap().mass_lock.refuses_open() {
                    state.add_notification(format!(
                        "Nitrous open not sent: {}",
                        mass_lock::LOCKED_REASON
                    ));
                    continue;
                }
                let kind = crate::telemetry_schema::data_type(if index < 3 {
                    "VALVE_COMMAND"
                } else {
                    "ACTUATOR_COMMAND"
                });
                let payload = if open { OPEN[index] } else { CLOSE[index] };
                let queued =
                    queue_controller_with_stop_fence(state, router, kind, &[payload | 0x80]);
                if matches!(queued, Ok(false)) {
                    continue;
                }
                if let Err(err) = queued {
                    log::error!("GSE command failed: {err}");
                    let recovery = {
                        let mut rt = state.gse.lock().unwrap();
                        let now = rt.now();
                        if !crate::runtime_mode::is_hitl() {
                            rt.operational
                                .saved
                                .qualification
                                .latch(Fault::MissingTelemetry);
                            rt.operational.running = false;
                            rt.operational.qd = QdWait::default();
                            rt.operational.qd_launch_admission = None;
                            let _ = rt.operational.persist();
                        }
                        rt.fill_trim = None;
                        rt.engine.fault(now, "Command transport failed")
                    };
                    // Best effort closes only; never continue opening a supply after an error.
                    for (index, _) in recovery.valves.into_iter().filter(|(index, _)| *index >= 3) {
                        let _ = crate::telemetry_task::queue_automatic_controller_command(
                            router,
                            crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                            CLOSE[index],
                        );
                    }
                    state.add_notification(
                        "GSE command transport failed. Verify supply valves are closed.",
                    );
                    return;
                }
                log::info!(
                    "GSE command queued phase={:?} valve={} requested={} type={} payload={:02x}",
                    state.gse.lock().unwrap().engine.status.phase,
                    ["Pilot", "Vent", "Dump", "Nitrogen", "Nitrous"][index],
                    if open { "open" } else { "closed" },
                    if index < 3 {
                        "VALVE_COMMAND"
                    } else {
                        "ACTUATOR_COMMAND"
                    },
                    payload,
                );
                state.set_pending_umbilical_valve_state(KEYS[index], open);
            }
        } else {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            if !crate::runtime_mode::is_hitl() {
                rt.operational
                    .saved
                    .qualification
                    .latch(Fault::TopologyLost);
                rt.operational.running = false;
                let _ = rt.operational.persist();
            }
            rt.engine
                .fault(now, "No hardware command router is available");
            drop(rt);
            state.add_notification("GSE sequence failed: no hardware command router is available");
            return;
        }
    }
    if let Some(message) = effects.notification {
        // Completed state transitions are informational, not unresolved alarms.
        // Keep faults persistent until acknowledged, but do not replay ordinary
        // pause/cancel/pass/self-test notices every time a client reconnects.
        let persistent = state.gse.lock().unwrap().engine.status.phase == Phase::Fault
            || message.starts_with(gse_sequence::FAILURE_PAUSE_PREFIX);
        state.add_notification_with_persistence(message, persistent);
    }
}
