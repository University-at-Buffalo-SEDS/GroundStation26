//! Command admission policy: interlocks, refusal reasons and policy decoration.

use super::*;

// Safety catalog (About safety): launch-turbocharge, supply-interlock. Keep backend/src/safety_catalog_rules.rs in step.
pub fn command_allowed(state: &AppState, cmd: &TelemetryCommand) -> Option<bool> {
    if let Some(allowed) = overpressure::command_allowed(&state.gse.lock().unwrap(), cmd) {
        return Some(allowed);
    }
    if matches!(
        crate::sequences::command_name(cmd),
        "Launch" | "GroundStationLaunch" | "IgniterSequence"
    ) && turbocharge_active_nowait(state)
    {
        return Some(false);
    }
    let cold_flow_active = cold_flow::active(state);
    if cold_flow_active && !cold_flow::manual_handoff(cmd) {
        // An owned cold-flow run excludes competing automation, not unrelated
        // operator controls. Physical manual controls retire that run below.
        if action(cmd).is_some()
            || matches!(
                cmd,
                TelemetryCommand::Launch | TelemetryCommand::Turbocharge
            )
            || crate::sequences::command_name(cmd) == "GroundStationLaunch"
            || crate::sequences::command_name(cmd) == "IgniterSequence"
        {
            return Some(matches!(
                cmd,
                TelemetryCommand::CancelFill
                    | TelemetryCommand::PauseFill
                    | TelemetryCommand::Abort
            ));
        }
    }
    if matches!(cmd, TelemetryCommand::PauseFill) && state.gse.lock().unwrap().turbocharge.is_some()
    {
        return Some(prelaunch(state) && interlock(state, &state.action_policy_snapshot()));
    }

    if matches!(cmd, TelemetryCommand::StartFill) && fill_resume_awaits_retirement(state) {
        return Some(false);
    }
    if matches!(cmd, TelemetryCommand::Turbocharge) {
        let rt = state.gse.lock().unwrap();
        let input = rt.input(
            prelaunch(state),
            interlock(state, &state.action_policy_snapshot()),
        );
        return Some(turbocharge::allowed(state, &rt, input));
    }

    let is_prelaunch = prelaunch(state);
    let policy = state.action_policy_snapshot();
    let rt = state.gse.lock().unwrap();
    if let Some(action) = action(cmd) {
        if crate::runtime_mode::is_hitl() {
            // Admit the request, not the actuation: handle_command still
            // enforces every engine prerequisite before emitting effects. A
            // refusal the button already shows (the self-test isolation
            // confirmation) is refused here too, with its reason, instead of
            // answering "ok" and doing nothing.
            let input = rt.input(is_prelaunch, interlock(state, &policy));
            return Some(sequence_button_enabled(&rt.engine, action, input));
        }
        return Some(
            operational_action_allowed(&rt, action)
                && rt
                    .engine
                    .allows(action, rt.input(is_prelaunch, interlock(state, &policy))),
        );
    }
    if !crate::runtime_mode::is_hitl()
        && rt.operational.saved.qualification.fault().is_some()
        && valve_command(cmd)
    {
        return Some(matches!(
            cmd,
            TelemetryCommand::NitrogenClose | TelemetryCommand::NitrousClose
        ));
    }
    // A manual handoff never grants an opening that the retained physical
    // supply interlock forbids. Explicit/toggle closes remain available.
    if supply_refusal(state, &rt, cmd).is_some() {
        return Some(false);
    }
    if !crate::runtime_mode::is_hitl()
        && matches!(
            crate::sequences::command_name(cmd),
            "Launch" | "GroundStationLaunch" | "RetractPlumbing"
        )
    {
        return Some(
            is_prelaunch
                && interlock(state, &policy)
                && operational_launch_allowed(state, &rt)
                && (crate::sequences::command_name(cmd) == "RetractPlumbing"
                    || crate::runtime_mode::is_test_fire_or_igt()
                    || !matches!(
                        rt.operational.qd.status(rt.now()),
                        QdStatus::NotStarted | QdStatus::AckTimedOut
                    )),
        );
    }
    if rt.engine.active()
        && !(cold_flow_active && cold_flow::manual_handoff(cmd))
        && (["GroundStationLaunch", "IgniterSequence"]
            .contains(&crate::sequences::command_name(cmd))
            || matches!(
                cmd,
                TelemetryCommand::Launch
                    | TelemetryCommand::Igniter
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::RetractPlumbing
            ))
    {
        return Some(false);
    }
    None
}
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
    if command_allowed(state, cmd) != Some(false) {
        return None;
    }
    let policy = state.action_policy_snapshot();
    let is_prelaunch = prelaunch(state);
    let cold_flow_active = cold_flow::active(state);
    let rt = state.gse.lock().unwrap();
    if overpressure::command_allowed(&rt, cmd) == Some(false) {
        return Some("The tank overpressure latch owns the valves; only relief-direction controls are available.".into());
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
        return rt.engine.refusal_reason(action, input);
    }
    if rt.engine.active() {
        return Some("A GSE sequence is running.".into());
    }
    None
}
// Safety catalog (About safety): key-interlock. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn interlock(state: &AppState, policy: &ActionPolicyMsg) -> bool {
    if crate::runtime_mode::is_hitl() {
        state.hitl_button_interlock_satisfied()
    } else {
        policy.key_enabled && policy.software_buttons_enabled
    }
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
    let rt = state.gse.lock().unwrap();
    let input = rt.input(is_prelaunch, interlock(state, policy));
    policy.controls.retain(|c| c.cmd != "Turbocharge");
    let turbo_enabled = turbocharge::allowed(state, &rt, input);
    policy.controls.push(ActionControl {
        disabled_reason: (!turbo_enabled).then(|| {
            turbocharge::configuration_reason(&rt)
                .map(str::to_owned)
                .or_else(|| {
                    rt.engine
                        .refusal_reason(Action::StartFill, input)
                        .filter(|_| !input.prelaunch || !input.interlock)
                })
                .unwrap_or_else(|| {
                    "Turbocharge runs only during a fill, after the nitrogen test passes.".into()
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
        let enabled = enabled && !waits;
        policy.controls.retain(|c| c.cmd != cmd);
        // Say why it is disabled: the engine names the missing step.
        let reason = if waits {
            Some(RETIREMENT_PENDING.into())
        } else if enabled {
            None
        } else {
            Some(rt.engine.refusal_reason(action, input).unwrap_or_else(|| {
                "Not available at this step of the operational sequence.".into()
            }))
        };
        policy.controls.push(ActionControl {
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
