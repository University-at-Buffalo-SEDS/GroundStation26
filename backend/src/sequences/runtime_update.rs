//! Updating the sequence runtime, prelaunch drive and the HITL action policy.

use super::*;

pub(super) fn update_sequence_runtime(
    state: &AppState,
    runtime: &mut SequenceRuntime,
    cfg: &SequenceConfig,
    valves: ValveSnapshot,
    pressure_psi: Option<f32>,
    current_mass_kg: Option<f32>,
    now: Instant,
) {
    // Test fire, and the integrated ground test unless mock wet dress runs
    // the flight fill steps.
    let test_fire_fill = crate::igt::test_fire_fill(state);
    let at_or_above = |p: Option<f32>, threshold: f32| p.is_some_and(|x| x >= threshold);
    let dismiss_leak_fail_notification = |state: &AppState, runtime: &mut SequenceRuntime| {
        if let Some(id) = runtime.leak_fail_notification_id.take() {
            let _ = state.dismiss_notification(id);
        }
    };
    let dismiss_fill_test_warning_notifications =
        |state: &AppState, runtime: &mut SequenceRuntime| {
            if let Some(id) = runtime.rapid_drop_notification_id.take() {
                let _ = state.dismiss_notification(id);
            }
            if let Some(id) = runtime.mass_shift_notification_id.take() {
                let _ = state.dismiss_notification(id);
            }
        };

    if valves.dump_open == Some(true) && dump_open_fails_nitrogen_step(runtime.step) {
        dismiss_leak_fail_notification(state, runtime);
        dismiss_fill_test_warning_notifications(state, runtime);
        runtime.step = SequenceStep::RecoverNitrogenClose;
        runtime.step_started_at = None;
        runtime.pressure_at_close_psi = None;
        runtime.mass_at_close_kg = None;
        runtime.next_step_after_dump = None;
        runtime.nitrous_level_since = None;
        runtime.auto_close_nitrogen_sent = false;
        runtime.notified_nitrogen_dump_recovery = false;
        runtime.notified_nitrogen_recovery_vent = false;
        runtime.notified_nitrogen_recovery_close_dump = false;
    }

    if valves.dump_open == Some(true) && dump_open_fails_nitrous_step(runtime.step) {
        dismiss_leak_fail_notification(state, runtime);
        dismiss_fill_test_warning_notifications(state, runtime);
        runtime.step = SequenceStep::RecoverNitrousClose;
        runtime.step_started_at = None;
        runtime.nitrous_level_since = None;
        runtime.last_nitrous_pressure_psi = None;
        runtime.last_nitrous_mass_kg = None;
        runtime.auto_close_nitrous_sent = false;
        runtime.notified_nitrous_dump_recovery = false;
        runtime.notified_nitrous_recovery_vent = false;
        runtime.notified_nitrous_recovery_close_dump = false;
    }

    if sequence_blocks_until_normally_open(runtime.step) && valves.normally_open == Some(false) {
        if !runtime.notified_reopen_normally_open {
            state.add_notification(
                "Vent valve is closed early. Open the vent valve before continuing the fill sequence.",
            );
            runtime.notified_reopen_normally_open = true;
        }
        return;
    }
    if sequence_blocks_until_normally_closed(runtime.step, test_fire_fill)
        && valves.normally_open == Some(true)
    {
        if !runtime.notified_reopen_normally_open {
            state.add_notification(
                "Vent valve must be closed for this step. Close the vent valve before continuing the fill sequence.",
            );
            runtime.notified_reopen_normally_open = true;
        }
        return;
    }
    if (sequence_blocks_until_normally_open(runtime.step) && valves.normally_open == Some(true))
        || (sequence_blocks_until_normally_closed(runtime.step, test_fire_fill)
            && valves.normally_open == Some(false))
    {
        runtime.notified_reopen_normally_open = false;
    }

    if matches!(runtime.step, SequenceStep::SetupValves) && crate::rrls::is_rrls() {
        // RRLS has no fill telemetry, so mass is always absent there and the
        // check could only ever warn. It also never starts the fill sequence
        // (it previously stopped here on that same missing mass). Synced
        // calibration settings cannot change this; skip the local evaluation.
        runtime.calibration_ready = false;
        runtime.calibration_block_message = None;
        return;
    }
    if matches!(runtime.step, SequenceStep::SetupValves) {
        if let Some(issue) =
            fill_sequence_calibration_issue(state, cfg, pressure_psi, current_mass_kg)
        {
            runtime.calibration_ready = false;
            if runtime.calibration_block_notification_id.is_none() {
                let id = state.add_notification(issue.clone());
                runtime.calibration_block_notification_id = Some(id);
            }
            runtime.calibration_block_message = Some(issue);
            return;
        }

        runtime.calibration_ready = true;
        if let Some(id) = runtime.calibration_block_notification_id.take() {
            let _ = state.dismiss_notification(id);
        }
        runtime.calibration_block_message = None;
    }

    match runtime.step {
        SequenceStep::SetupValves => {
            if setup_valves_ready(valves, test_fire_fill) {
                runtime.step = first_fill_step_after_setup(test_fire_fill);
            }
        }
        SequenceStep::NitrogenFill => {
            if valves.nitrogen_open != Some(true) {
                let manually_closed_near_target = valves.nitrogen_open == Some(false)
                    && cfg.nitrogen_target_mass_kg.is_some_and(|target_mass_kg| {
                        current_mass_kg.is_some_and(|m| {
                            mass_target_within_tolerance(
                                m,
                                target_mass_kg,
                                cfg.manual_close_target_tolerance_kg,
                            )
                        })
                    });
                if manually_closed_near_target {
                    runtime.auto_close_nitrogen_sent = false;
                    state.add_notification(format!(
                        "Nitrogen valve was manually closed within {:.1} kg of target. Continuing fill sequence.",
                        cfg.manual_close_target_tolerance_kg
                    ));
                    runtime.step = SequenceStep::CloseNitrogen;
                    return;
                }
                runtime.auto_close_nitrogen_sent = false;
                return;
            }

            let pressure_ready = at_or_above(pressure_psi, cfg.nitrogen_pressure_target_psi);
            let weight_ready = cfg.nitrogen_target_mass_kg.is_some_and(|target_mass_kg| {
                current_mass_kg.is_some_and(|m| {
                    mass_target_reached(m, target_mass_kg, cfg.nitrous_weight_rise_epsilon_kg)
                })
            });
            let should_close = match cfg.nitrogen_autoclose_mode {
                NitrogenAutocloseMode::Pressure => pressure_ready,
                NitrogenAutocloseMode::Weight => weight_ready,
                NitrogenAutocloseMode::Both => pressure_ready && weight_ready,
                NitrogenAutocloseMode::Either => pressure_ready || weight_ready,
            };

            if should_close && !runtime.auto_close_nitrogen_sent {
                match state
                    .cmd_tx
                    .try_send(TelemetryCommand::AutomaticNitrogenClose {
                        generation: runtime.generation,
                    }) {
                    Ok(_) => {
                        runtime.auto_close_nitrogen_sent = true;
                        match cfg.nitrogen_autoclose_mode {
                            NitrogenAutocloseMode::Pressure => {
                                state.add_notification(format!(
                                    "Nitrogen pressure target reached ({:.1} psi). Auto-closing nitrogen valve.",
                                    cfg.nitrogen_pressure_target_psi
                                ));
                            }
                            NitrogenAutocloseMode::Weight => {
                                let target_mass_kg =
                                    cfg.nitrogen_target_mass_kg.unwrap_or_default();
                                state.add_notification(format!(
                                    "Nitrogen weight target reached ({target_mass_kg:.2} kg). Auto-closing nitrogen valve."
                                ));
                            }
                            NitrogenAutocloseMode::Both => {
                                let target_mass_kg =
                                    cfg.nitrogen_target_mass_kg.unwrap_or_default();
                                state.add_notification(format!(
                                    "Nitrogen targets reached ({target_mass_kg:.2} kg, {:.1} psi). Auto-closing nitrogen valve.",
                                    cfg.nitrogen_pressure_target_psi
                                ));
                            }
                            NitrogenAutocloseMode::Either => {
                                let target_mass_kg =
                                    cfg.nitrogen_target_mass_kg.unwrap_or_default();
                                state.add_notification(format!(
                                    "Nitrogen fill target reached by weight or pressure ({target_mass_kg:.2} kg / {:.1} psi). Auto-closing nitrogen valve.",
                                    cfg.nitrogen_pressure_target_psi
                                ));
                            }
                        }
                        runtime.step = SequenceStep::CloseNitrogen;
                    }
                    Err(err) => {
                        emit_warning(
                            state,
                            format!("Auto-close nitrogen command failed at fill target: {err}"),
                        );
                    }
                }
            }
        }
        SequenceStep::CloseNitrogen => {
            if valves.nitrogen_open == Some(false) {
                runtime.auto_close_nitrogen_sent = false;
                runtime.pressure_at_close_psi = pressure_psi;
                runtime.mass_at_close_kg = current_mass_kg;
                runtime.step_started_at = Some(now);
                runtime.warned_rapid_drop = false;
                runtime.warned_mass_shift = false;
                dismiss_fill_test_warning_notifications(state, runtime);
                state.add_temporary_notification(format!(
                    "Nitrogen fill test started with vent valve closed. Monitoring pressure and loadcell hold for {}s with only small noise tolerance.",
                    cfg.leak_check_duration.as_secs()
                ));
                runtime.step = SequenceStep::NitrogenLeakCheck;
            }
        }
        SequenceStep::NitrogenLeakCheck => {
            let Some(started) = runtime.step_started_at else {
                runtime.step_started_at = Some(now);
                return;
            };
            let baseline = runtime.pressure_at_close_psi.unwrap_or(0.0);
            let current = pressure_psi.unwrap_or(0.0);
            let drop_psi = (baseline - current).max(0.0);
            let mass_baseline = runtime.mass_at_close_kg.unwrap_or(0.0);
            let mass_shift_kg = current_mass_kg
                .map(|m| (m - mass_baseline).abs())
                .unwrap_or(0.0);
            let elapsed_min = now.saturating_duration_since(started).as_secs_f32() / 60.0;
            let allowed_pressure_drop =
                cfg.max_leak_drop_psi + elapsed_min * cfg.allowed_hold_drop_psi_per_min;
            let allowed_mass_shift =
                cfg.max_leak_mass_delta_kg + elapsed_min * cfg.allowed_hold_mass_drop_kg_per_min;
            let pressure_warning_active = drop_psi > allowed_pressure_drop;
            if pressure_warning_active && !runtime.warned_rapid_drop {
                runtime.warned_rapid_drop = true;
                if runtime.rapid_drop_notification_id.is_none() {
                    runtime.rapid_drop_notification_id = Some(state.add_notification(
                        "Pressure drop exceeded the fill-test allowance. Investigate before continuing.",
                    ));
                }
            } else if !pressure_warning_active {
                runtime.warned_rapid_drop = false;
                if let Some(id) = runtime.rapid_drop_notification_id.take() {
                    let _ = state.dismiss_notification(id);
                }
            }
            let mass_warning_active = !test_fire_fill && mass_shift_kg > cfg.max_leak_mass_delta_kg;
            if mass_warning_active && !runtime.warned_mass_shift {
                runtime.warned_mass_shift = true;
                if runtime.mass_shift_notification_id.is_none() {
                    runtime.mass_shift_notification_id = Some(state.add_notification(
                        "Unexpected loadcell change detected during fill test. Investigate before continuing.",
                    ));
                }
            } else if !mass_warning_active {
                runtime.warned_mass_shift = false;
                if let Some(id) = runtime.mass_shift_notification_id.take() {
                    let _ = state.dismiss_notification(id);
                }
            }
            if now.saturating_duration_since(started) < cfg.leak_check_duration {
                return;
            }

            let pressure_ok = current >= baseline - allowed_pressure_drop;
            let mass_ok =
                test_fire_fill || current_mass_kg.is_none() || mass_shift_kg <= allowed_mass_shift;

            if pressure_ok && mass_ok {
                dismiss_leak_fail_notification(state, runtime);
                dismiss_fill_test_warning_notifications(state, runtime);
                if !runtime.notified_leak_pass {
                    state.add_notification(
                        "Nitrogen hold check passed. Pressure drop stayed within the closed-vent allowance and loadcell is stable.",
                    );
                    runtime.notified_leak_pass = true;
                }
                runtime.next_step_after_dump = Some(SequenceStep::OpenNitrous);
                runtime.step = SequenceStep::DumpNitrogen;
                runtime.step_started_at = None;
            } else {
                dismiss_fill_test_warning_notifications(state, runtime);
                runtime.leak_fail_notification_id = Some(state.add_notification_action(
                    "Nitrogen hold check failed: pressure exceeded allowance or loadcell drifted. Dumping and awaiting operator decision.",
                    true,
                    Some("Continue anyway".to_string()),
                    Some("ContinueFillSequence".to_string()),
                ));
                runtime.next_step_after_dump = Some(SequenceStep::AwaitFillTestDecision);
                runtime.step = SequenceStep::DumpNitrogen;
                runtime.step_started_at = None;
            }
        }
        SequenceStep::DumpNitrogen => {
            if valves.dump_open == Some(true)
                && tank_is_vented(pressure_psi, current_mass_kg, cfg, test_fire_fill)
            {
                runtime.step = SequenceStep::CloseDump;
            }
        }
        SequenceStep::CloseDump => {
            if valves.dump_open == Some(false) {
                runtime.step = runtime
                    .next_step_after_dump
                    .take()
                    .unwrap_or(SequenceStep::OpenNitrous);
            }
        }
        SequenceStep::AwaitFillTestDecision => {
            if state.consume_fill_sequence_continue_requests() {
                dismiss_leak_fail_notification(state, runtime);
                dismiss_fill_test_warning_notifications(state, runtime);
                state.add_notification(
                    "Operator override accepted. Continuing fill sequence to nitrous fill.",
                );
                runtime.step = SequenceStep::OpenNitrous;
                return;
            }

            if valves.nitrogen_open == Some(true) {
                dismiss_leak_fail_notification(state, runtime);
                dismiss_fill_test_warning_notifications(state, runtime);
                runtime.auto_close_nitrogen_sent = false;
                runtime.step = SequenceStep::NitrogenFill;
            }
        }
        SequenceStep::RecoverNitrogenClose => {
            if !runtime.notified_nitrogen_dump_recovery {
                state.add_notification(
                    "Dump opened during nitrogen fill. Treating nitrogen fill as failed: close Nitrogen, keep Dump open while pressure and loadcell vent, then close Dump and refill nitrogen.",
                );
                runtime.notified_nitrogen_dump_recovery = true;
            }
            if valves.dump_open != Some(true) {
                return;
            }
            if valves.nitrogen_open == Some(false) {
                runtime.notified_nitrogen_recovery_vent = false;
                runtime.step = SequenceStep::RecoverNitrogenVent;
            }
        }
        SequenceStep::RecoverNitrogenVent => {
            if valves.dump_open != Some(true) {
                if !runtime.notified_nitrogen_recovery_vent {
                    state.add_notification(
                        "Nitrogen recovery is not vented yet. Reopen Dump and wait for pressure and loadcell to vent.",
                    );
                    runtime.notified_nitrogen_recovery_vent = true;
                }
                return;
            }
            if tank_is_vented(pressure_psi, current_mass_kg, cfg, test_fire_fill) {
                runtime.notified_nitrogen_recovery_close_dump = false;
                runtime.step = SequenceStep::RecoverNitrogenCloseDump;
            }
        }
        SequenceStep::RecoverNitrogenCloseDump => {
            if !runtime.notified_nitrogen_recovery_close_dump {
                state.add_notification(format!(
                    "Nitrogen recovery vented below {:.1} psi and {:.1} kg. Close Dump, then refill nitrogen.",
                    cfg.dump_pressure_max_psi, cfg.empty_mass_noise_allowance_kg
                ));
                runtime.notified_nitrogen_recovery_close_dump = true;
            }
            if valves.dump_open == Some(false) {
                runtime.auto_close_nitrogen_sent = false;
                runtime.notified_leak_pass = false;
                runtime.warned_rapid_drop = false;
                runtime.warned_mass_shift = false;
                dismiss_fill_test_warning_notifications(state, runtime);
                runtime.step = SequenceStep::NitrogenFill;
            }
        }
        SequenceStep::OpenNitrous => {
            dismiss_leak_fail_notification(state, runtime);
            if valves.nitrous_open != Some(true) {
                let manually_closed_near_target = valves.nitrous_open == Some(false)
                    && current_mass_kg.is_some_and(|m| {
                        let (target_mass_kg, _) = nitrous_fill_status(state, m);
                        mass_target_within_tolerance(
                            m,
                            target_mass_kg,
                            cfg.manual_close_target_tolerance_kg,
                        )
                    });
                if manually_closed_near_target {
                    runtime.nitrous_level_since = None;
                    runtime.last_nitrous_pressure_psi = None;
                    runtime.last_nitrous_mass_kg = None;
                    runtime.auto_close_nitrous_sent = false;
                    runtime.notified_close_nitrous = false;
                    state.add_notification(format!(
                        "Nitrous valve was manually closed within {:.1} kg of target. Continuing fill sequence.",
                        cfg.manual_close_target_tolerance_kg
                    ));
                    runtime.step = SequenceStep::CloseNitrous;
                    return;
                }
                runtime.nitrous_level_since = None;
                runtime.last_nitrous_pressure_psi = None;
                runtime.last_nitrous_mass_kg = None;
                runtime.auto_close_nitrous_sent = false;
                return;
            }

            let nitrous_full_by_loadcell = current_mass_kg.map(|m| {
                let (target_mass_kg, fill_percent) = nitrous_fill_status(state, m);
                (
                    target_mass_kg,
                    fill_percent,
                    mass_target_reached(m, target_mass_kg, cfg.nitrous_weight_rise_epsilon_kg)
                        || fill_percent >= 99.5,
                )
            });
            if let Some((target_mass_kg, fill_percent, true)) = nitrous_full_by_loadcell {
                if !runtime.auto_close_nitrous_sent {
                    match state
                        .cmd_tx
                        .try_send(TelemetryCommand::AutomaticNitrousClose {
                            generation: runtime.generation,
                        }) {
                        Ok(_) => {
                            runtime.auto_close_nitrous_sent = true;
                            state.add_notification(format!(
                                "Nitrous loadcell target reached ({target_mass_kg:.2} kg, {fill_percent:.1}%). Auto-closing nitrous valve."
                            ));
                        }
                        Err(err) => {
                            emit_warning(
                                state,
                                format!(
                                    "Auto-close nitrous command failed at loadcell target: {err}"
                                ),
                            );
                        }
                    }
                }
                runtime.notified_close_nitrous = false;
                runtime.step = SequenceStep::CloseNitrous;
                return;
            }

            let Some(current_pressure) = pressure_psi else {
                return;
            };

            if nitrous_plateau(
                cfg,
                now,
                current_pressure,
                current_mass_kg,
                &mut runtime.last_nitrous_pressure_psi,
                &mut runtime.last_nitrous_mass_kg,
                &mut runtime.nitrous_level_since,
            ) {
                runtime.notified_close_nitrous = false;
                if !runtime.auto_close_nitrous_sent {
                    match state
                        .cmd_tx
                        .try_send(TelemetryCommand::AutomaticNitrousClose {
                            generation: runtime.generation,
                        }) {
                        Ok(_) => {
                            runtime.auto_close_nitrous_sent = true;
                            state.add_notification(
                                "Nitrous fill has leveled by pressure and loadcell. Auto-closing nitrous valve.",
                            );
                        }
                        Err(err) => {
                            emit_warning(
                                state,
                                format!(
                                    "Auto-close nitrous command failed after fill leveled: {err}"
                                ),
                            );
                        }
                    }
                }
                runtime.step = SequenceStep::CloseNitrous;
            }
        }
        SequenceStep::CloseNitrous => {
            if !runtime.notified_close_nitrous {
                if runtime.auto_close_nitrous_sent {
                    state.add_notification("Waiting for nitrous valve to report closed.");
                } else {
                    state.add_notification("Close Nitrous valve before closing the vent valve.");
                }
                runtime.notified_close_nitrous = true;
            }
            if nitrous_close_accepted_for_vent_prompt(valves) {
                runtime.notified_close_normally_open = false;
                runtime.step = step_after_nitrous_valve_closed();
                if runtime.step == SequenceStep::NitrousSoak {
                    runtime.step_started_at = Some(now);
                    runtime.auto_close_nitrous_sent = false;
                    state.add_temporary_notification(format!(
                        "Nitrous settle started. Waiting {}s before fill line removal.",
                        cfg.nitrous_soak_duration.as_secs()
                    ));
                } else {
                    runtime.step_started_at = None;
                }
            }
        }
        SequenceStep::NitrousSoak => {
            let Some(started) = runtime.step_started_at else {
                runtime.step_started_at = Some(now);
                return;
            };
            if now.saturating_duration_since(started) >= cfg.nitrous_soak_duration {
                runtime.notified_retract_fill_lines = false;
                runtime.step = SequenceStep::RetractFillLines;
            }
        }
        SequenceStep::RecoverNitrousClose => {
            if !runtime.notified_nitrous_dump_recovery {
                state.add_notification(
                    "Dump opened during nitrous fill. Treating nitrous fill as failed: close Nitrous, keep Dump open while pressure and loadcell vent, then close Dump and refill nitrous only.",
                );
                runtime.notified_nitrous_dump_recovery = true;
            }
            if valves.dump_open != Some(true) {
                return;
            }
            if valves.nitrous_open == Some(false) {
                runtime.notified_nitrous_recovery_vent = false;
                runtime.step = SequenceStep::RecoverNitrousVent;
            }
        }
        SequenceStep::RecoverNitrousVent => {
            if valves.dump_open != Some(true) {
                if !runtime.notified_nitrous_recovery_vent {
                    state.add_notification(
                        "Nitrous recovery is not vented yet. Reopen Dump and wait for pressure and loadcell to vent.",
                    );
                    runtime.notified_nitrous_recovery_vent = true;
                }
                return;
            }
            if tank_is_vented(pressure_psi, current_mass_kg, cfg, test_fire_fill) {
                runtime.notified_nitrous_recovery_close_dump = false;
                runtime.step = SequenceStep::RecoverNitrousCloseDump;
            }
        }
        SequenceStep::RecoverNitrousCloseDump => {
            if !runtime.notified_nitrous_recovery_close_dump {
                state.add_notification(format!(
                    "Nitrous recovery vented below {:.1} psi and {:.1} kg. Close Dump, then refill nitrous.",
                    cfg.dump_pressure_max_psi, cfg.empty_mass_noise_allowance_kg
                ));
                runtime.notified_nitrous_recovery_close_dump = true;
            }
            if valves.dump_open == Some(false) {
                runtime.nitrous_level_since = None;
                runtime.last_nitrous_pressure_psi = None;
                runtime.last_nitrous_mass_kg = None;
                runtime.auto_close_nitrous_sent = false;
                runtime.notified_close_nitrous = false;
                runtime.step = SequenceStep::OpenNitrous;
            }
        }
        SequenceStep::CloseNormallyOpen => {
            if !runtime.notified_close_normally_open {
                state.add_notification(
                    "Nitrous fill complete. Close vent valve to start the 30 second settle.",
                );
                runtime.notified_close_normally_open = true;
            }
            if valves.normally_open == Some(false) && valves.nitrous_open == Some(false) {
                runtime.auto_close_nitrous_sent = false;
                runtime.step_started_at = Some(now);
                state.add_temporary_notification(format!(
                    "Vent valve closed. Nitrous settle started. Waiting {}s before fill line removal.",
                    cfg.nitrous_soak_duration.as_secs()
                ));
                runtime.step = SequenceStep::NitrousSoak;
            }
        }
        SequenceStep::RetractFillLines => {
            if !runtime.notified_retract_fill_lines {
                if test_fire_fill {
                    state.add_notification("Retract fill lines.");
                } else {
                    state.add_notification("Vent valve closed. Retract fill lines.");
                }
                runtime.notified_retract_fill_lines = true;
            }
            if valves.retract == Some(true) {
                runtime.step = SequenceStep::ArmedReady;
            }
        }
        SequenceStep::ArmedReady => {
            if !runtime.notified_armed {
                if test_fire_fill {
                    state.add_notification(
                        "Fill sequence complete: nitrous closed and fill lines removed. Launch state is ready.",
                    );
                } else {
                    state.add_notification(
                        "Fill sequence complete: nitrous closed, vent valve closed, fill lines removed. Launch state is ready.",
                    );
                }
                runtime.notified_armed = true;
            }
        }
    }
}
pub(super) fn selected_prelaunch_state(
    state: &AppState,
    runtime: &SequenceRuntime,
    valves: ValveSnapshot,
    current_state: FlightState,
) -> FlightState {
    if crate::runtime_mode::is_hitl() {
        return current_state;
    }

    if crate::runtime_mode::is_test_fire()
        && matches!(current_state, FlightState::Startup | FlightState::Idle)
    {
        return current_state;
    }

    if (current_state as u8) > (FlightState::Armed as u8) {
        return current_state;
    }

    if current_state == FlightState::Startup && state.all_required_boards_seen() {
        return FlightState::Idle;
    }

    let desired_state = match runtime.step {
        SequenceStep::SetupValves => {
            if current_state == FlightState::Idle
                && runtime.calibration_ready
                && valves.normally_open == Some(true)
                && valves.dump_open == Some(false)
            {
                Some(FlightState::PreFill)
            } else {
                None
            }
        }
        SequenceStep::NitrogenFill | SequenceStep::CloseNitrogen => Some(FlightState::NitrogenFill),
        SequenceStep::NitrogenLeakCheck
        | SequenceStep::DumpNitrogen
        | SequenceStep::CloseDump
        | SequenceStep::RecoverNitrogenClose
        | SequenceStep::RecoverNitrogenVent
        | SequenceStep::RecoverNitrogenCloseDump => Some(FlightState::FillTest),
        SequenceStep::AwaitFillTestDecision => Some(FlightState::FillTest),
        SequenceStep::OpenNitrous
        | SequenceStep::CloseNitrous
        | SequenceStep::NitrousSoak
        | SequenceStep::RecoverNitrousClose
        | SequenceStep::RecoverNitrousVent
        | SequenceStep::RecoverNitrousCloseDump
        | SequenceStep::CloseNormallyOpen
        | SequenceStep::RetractFillLines => Some(FlightState::NitrousFill),
        SequenceStep::ArmedReady => Some(FlightState::Armed),
    };

    if let Some(next_state) = desired_state
        && current_state != next_state
    {
        return next_state;
    }

    current_state
}
pub(super) fn drive_observed_prelaunch_state(
    state: &Arc<AppState>,
    runtime: &SequenceRuntime,
    valves: ValveSnapshot,
    current_state: FlightState,
    captured: Option<crate::automatic_flight_state::Captured>,
) -> FlightState {
    let next = selected_prelaunch_state(state, runtime, valves, current_state);
    if let Some(original) = captured
        && original.expected == current_state
        && let Some(proposal) = original.proposal(
            next,
            crate::automatic_flight_state::Cause::LegacySequence {
                next_policy: runtime.policy_state(),
            },
        )
    {
        crate::automatic_flight_state::publish(state, proposal);
    }
    // Never report an unadmitted proposal as the current actual phase.
    state.local_flight_state_snapshot()
}
#[cfg(test)]
pub(super) fn maybe_drive_local_prelaunch_state(
    state: &Arc<AppState>,
    runtime: &SequenceRuntime,
    valves: ValveSnapshot,
    current_state: FlightState,
) -> FlightState {
    // Match main's initialized desired Store for this legacy direct-helper
    // fixture. The actual production driver still uses the original entry owner.
    let _ = crate::network_variables::flight_state();
    let observation = crate::automatic_flight_state::Observation::begin(state);
    drive_observed_prelaunch_state(
        state,
        runtime,
        valves,
        current_state,
        observation.as_ref().and_then(|o| o.captured()),
    )
}
pub(super) fn hitl_action_policy(valves: ValveSnapshot) -> ActionPolicyMsg {
    let controls = all_command_names()
        .into_iter()
        .map(|cmd| {
            let actuated = default_command_actuated(cmd).or_else(|| valves.actuated_for_cmd(cmd));
            ActionControl {
                attempt_message: None,
                confirm: None,
                disabled_reason: None,
                requested: None,
                network_note: None,
                progress: None,
                cmd: cmd.to_string(),
                enabled: true,
                blink: BlinkMode::None,
                actuated,
            }
        })
        .collect();

    ActionPolicyMsg {
        command_flags: Default::default(),
        local_phase_controls: false,
        local_phase_controls_reason: None,
        launch_zero: None,
        station_recovery: None,
        hitl_launch_reset: None,
        key_enabled: true,
        software_buttons_enabled: true,
        controls,
    }
}
#[derive(Clone, Copy)]
pub(super) struct PolicyInputs {
    pub(super) flight_state: FlightState,
    pub(super) key_enabled: bool,
    pub(super) software_buttons_enabled: bool,
    pub(super) valves: ValveSnapshot,
    pub(super) now_ms: u64,
}
