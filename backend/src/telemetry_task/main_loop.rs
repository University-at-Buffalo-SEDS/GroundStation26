//! The telemetry task's main loop.

use super::*;

/// Explicit inner-worker outcome. An outer Tokio join success is insufficient:
/// blocking worker joins can time out while the original producer remains alive.
#[derive(Clone, Copy, Debug)]
pub struct TelemetryShutdownOutcome {
    pub(crate) ingress_quiesced: bool,
}
pub async fn telemetry_task(
    state: Arc<AppState>,
    router: Arc<Router>,
    comms: Vec<CommsWorkerHandle>,
    mut rx: mpsc::Receiver<TelemetryCommand>,
    db_rx: mpsc::Receiver<DbQueueItem>,
    mut shutdown_rx: broadcast::Receiver<()>,
) -> TelemetryShutdownOutcome {
    crate::ignition_pair::observer::start(&state);
    let mut operator_queue_rx = state
        .operator_queue
        .take_receiver()
        .expect("operator queue receiver already owned");
    let mut handle_interval = interval(Duration::from_millis(1));
    let heartbeat_period_ms = std::env::var("GS_HEARTBEAT_INTERVAL_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value >= 100)
        .unwrap_or(500);
    let mut heartbeat_cadence = periodic::ProtocolCadence::new(heartbeat_period_ms);
    let heartbeat_poll_ms = if crate::simulation_clock_ms().is_some() {
        1
    } else {
        heartbeat_period_ms
    };
    let mut heartbeat_interval = interval(Duration::from_millis(heartbeat_poll_ms));
    handle_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat_failed = false;
    let mut last_backpressure_log_ms: u64 = 0;
    let mut ingress_drop_warning = crate::ring_buffer::DropWarning::default();
    let mut packet_worker_failure_reported = false;
    let packet_work_queue_size = env_usize(
        "GS_PACKET_WORK_QUEUE_SIZE",
        PACKET_WORK_QUEUE_SIZE,
        1024,
        262_144,
    );
    let packet_enqueue_burst = env_usize("GS_PACKET_ENQUEUE_BURST", PACKET_ENQUEUE_BURST, 32, 4096);
    let (packet_tx, mut packet_rx) =
        mpsc::channel::<crate::ring_buffer::ReceivedPacket>(packet_work_queue_size);
    let db_overflow = DbOverflow;

    let db_worker = {
        let state = state.clone();
        let db_batch_max = env_usize("GS_DB_BATCH_MAX", DB_BATCH_MAX_DEFAULT, 1, 4096);
        let db_batch_wait_ms = std::env::var("GS_DB_BATCH_WAIT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DB_BATCH_WAIT_MS_DEFAULT)
            .clamp(1, 250);
        let db_shutdown_rx = state.shutdown_subscribe();
        tokio::spawn(recording_owner::run(
            state,
            db_rx,
            db_batch_max,
            db_batch_wait_ms,
            db_shutdown_rx,
        ))
    };

    let packet_worker = {
        let state = state.clone();
        let db_tx = state.db_queue_tx.clone();
        let db_overflow = db_overflow.clone();
        tokio::spawn(async move {
            while let Some(pkt) = packet_rx.recv().await {
                let rows = match pkt {
                    crate::ring_buffer::ReceivedPacket::Telemetry {
                        packet: pkt,
                        ingress_generation,
                    } => {
                        #[cfg(test)]
                        queued_phase_probe::before_bulk_entry(&state, &pkt, ingress_generation)
                            .await;
                        #[cfg(test)]
                        let probe_packet_id = pkt.packet_id();
                        let rows = handle_packet_at_ingress(
                            &state,
                            &db_tx,
                            &db_overflow,
                            pkt,
                            ingress_generation,
                        )
                        .await;
                        #[cfg(test)]
                        queued_phase_probe::after_bulk_entry(&state, probe_packet_id);
                        rows
                    }
                    crate::ring_buffer::ReceivedPacket::AppliedStatus { packet, row } => {
                        persist_umbilical_status(&state, &db_tx, &db_overflow, &packet, &row).await;
                        Vec::new()
                    }
                };
                publish_received_telemetry_rows(&state, rows);
            }
        })
    };

    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        crate::recovery_pending_probe::packet_worker_registered(
            &state,
            packet_worker.abort_handle(),
        );
    }
    let mut worker_startup_failed = false;
    let router_worker = match spawn_router_worker_thread(router.clone(), state.clone()) {
        Ok(worker) => Some(worker),
        Err(err) => {
            worker_startup_failed = true;
            eprintln!("Failed to spawn router worker thread: {err}");
            None
        }
    };

    let comms_workers: Vec<_> = comms
        .into_iter()
        .flat_map(|comms_handle| {
            let router = router.clone();
            let state = state.clone();
            spawn_comms_worker_threads(router, state, comms_handle).unwrap_or_else(|err| {
                worker_startup_failed = true;
                eprintln!("Failed to spawn comms worker thread: {err}");
                Vec::new()
            })
        })
        .collect();

    loop {
        tokio::select! {
            biased;

                Some(request) = operator_queue_rx.recv() => {
                    crate::operator_queue::serve(&state, &mut rx, request);
                }
                Some(cmd) = rx.recv() => {
                    // A queued Launch press is in hand from here (launch_lock).
                    let _launch_in_hand = crate::launch_lock::dequeued(&state, &cmd);
                    // Before any drop below: a dropped press takes its permit with it.
                    let supply_permit = crate::gse::overpressure::take_dequeued_supply_permit(&state, &cmd);
                    if crate::fill_recording::dispatch_queued(&state, &cmd) { continue; }
                    if let TelemetryCommand::ColdFlowPanelRelease{key,generation,awaiting_at_edge}=cmd {
                        crate::gse::cold_flow::dispatch_panel(&state,crate::gse::cold_flow::PanelIntent{key,generation,awaiting_at_edge}).await;
                        continue;
                    }
                    let recovery_origin = match &cmd {
                        TelemetryCommand::QueuedOperator {recovery_origin,..}=>*recovery_origin,
                        _=>None,
                    };
                    // An admitted Launch press holds station mode changes until
                    // this iteration is done with it (sent or refused) or, held
                    // behind the loadcell zero, until the held send finishes.
                    let (cmd, _operator_claim, plumbing_origin, launch_revision, queued_generation, launch_hold) = match cmd {
                        TelemetryCommand::QueuedOperator { recovery_origin, launch_revision, generation, command, plumbing_origin, launch_hold } => {
                            if command.automatic_generation().is_some() || matches!(*command, TelemetryCommand::QueuedOperator { .. }) { continue; }
                            let Some(claim) = crate::gse::claim_manual_dispatch(&state, generation, recovery_origin) else { continue; };
                            (*command, Some(claim), plumbing_origin, launch_revision, Some(generation), launch_hold)
                        }
                        command => (command, None, None, None, None, None),
                    };
                    if _operator_claim.is_some() {
                        crate::operator_command_resend::note_operator_dispatch(&state);
                    }
                    let sealed_phase=matches!(cmd,TelemetryCommand::OperatorPhase{..});
                    let cmd = if let TelemetryCommand::OperatorPhase { mut intent } = cmd {
                        if let Some(origin)=recovery_origin
                            && !intent.bind_manual_claim(&state,&origin) {continue;}
                        // A local step validates inside apply, which waits out a
                        // momentarily held owner instead of refusing it.
                        if intent.local() {
                            if let Err(error)=crate::operator_phase::apply(&state,&intent).await{emit_notification_warning(&state,error);}
                            continue;
                        }
                        if !intent.validate(&state) {emit_notification_warning(&state,"Phase request changed or expired; choose a new phase action.");continue;}
                        if crate::runtime_mode::is_hitl() {intent.original_command()} else {continue;}
                    } else {cmd};
                    if crate::runtime_mode::is_hitl() && !sealed_phase && matches!(cmd,TelemetryCommand::AdvanceFlightState|TelemetryCommand::RewindFlightState) {
                        emit_notification_warning(&state,"Phase request has no original authority; make a new request from current primary controls.");continue;
                    }
                    if let TelemetryCommand::FillWithRecording { origin } = cmd {
                        crate::fill_recording::spawn(state.clone(), origin);
                        continue;
                    }
                    if matches!(cmd, TelemetryCommand::StartFill) {
                        crate::fill_recording::notify_failure(&state, &crate::fill_recording::Error::Stale);
                        continue;
                    }
                    let automatic_generation = cmd.automatic_generation();
                    let automatic_supply_close = matches!(cmd, TelemetryCommand::AutomaticNitrogenClose { .. } | TelemetryCommand::AutomaticNitrousClose { .. });
                    let automatic_abort = matches!(cmd, TelemetryCommand::AutomaticAbort { .. });
                    let Some(cmd) = command_at_dispatch_with_manual_origin(&state, cmd, recovery_origin) else {
                        continue;
                    };
                    // Sent as soon as it is claimed: everything below may wait for
                    // a lock that is held across a disk write.
                    let mut automatic_abort_sent = false;
                    let _automatic_abort_lease = if automatic_abort {
                        let generation = automatic_generation.expect("automatic Abort retains original generation");
                        let claim = loop {
                            match crate::gse::decide_automatic_abort(&state, generation) {
                                crate::gse::AbortDecision::Claimed(claim) => break Some(claim),
                                // Decided by how the Launch being saved, the mode
                                // change, or the Clear ends.
                                crate::gse::AbortDecision::LaunchSaving | crate::gse::AbortDecision::Busy => {
                                    tokio::time::sleep(Duration::from_millis(5)).await
                                }
                                crate::gse::AbortDecision::Startup(_) | crate::gse::AbortDecision::Unavailable => break None,
                            }
                        };
                        let Some(claim) = claim else { continue; };
                        state.set_abort_indicator_latched(true);
                        // The Testing model takes the Abort itself, below.
                        if !flight_sim::sim_mode_enabled() {
                            state.clear_launch_sequence_command_pending();
                            state.launch_mode_gate.clear_sent();
                            match crate::gse::queue_automatic_abort_for_generation(&state, &router, generation, "Automatic zero failure abort") {
                                Ok(false) => continue,
                                Ok(true) => automatic_abort_sent = true,
                                Err(error) => log_telemetry_error("failed to log Abort command", error),
                            }
                        }
                        // The record starts now; this worker's lease stays.
                        let lease = crate::gse::claim_abort_dispatch(&state, generation);
                        drop(claim);
                        lease
                    } else { None };
                    if matches!(cmd, TelemetryCommand::ResetSim) {
                        reset_testing_simulation(&state).await;
                        continue;
                    }
                    if crate::board_abort::launch_command(crate::sequences::command_name(&cmd))
                        && let Err(error)=crate::board_abort::validate_launch_revision(&state,launch_revision) {
                            emit_notification_warning(&state,error);continue;
                        }
                    // Valves and igniter by hand are locked during a launch;
                    // the station's own supply closes are not (launch_lock).
                    let allowed = if automatic_supply_close {
                        state.is_automatic_close_allowed(&cmd)
                    } else {
                        state.is_command_allowed(&cmd)
                    };
                    if !allowed {
                        let locked = crate::launch_lock::command_refusal(&state, &cmd)
                            .filter(|_| !automatic_supply_close);
                        emit_notification_warning(
                            &state,
                            match locked {
                                Some(reason) => format!("{} not sent: {reason}", crate::sequences::command_name(&cmd)),
                                None => format!("Command {cmd:?} blocked by sequence/key interlock"),
                            },
                        );
                        continue;
                    }
                    if automatic_supply_close {
                        let (key, close) = if matches!(cmd, TelemetryCommand::NitrogenClose) {
                            (ActuatorBoardCommands::NitrogenOpen as u8, ActuatorBoardCommands::NitrogenClose as u8)
                        } else {
                            (ActuatorBoardCommands::NitrousOpen as u8, ActuatorBoardCommands::NitrousClose as u8)
                        };
                        match crate::gse::queue_automatic_supply_close(&state, &router, close, automatic_generation.expect("automatic close has generation")) {
                            Ok(true) => {
                                state.set_pending_umbilical_valve_state(key, false);
                                flush_command_tx(&router, "Automatic supply close");
                            }
                            Ok(false) => {}
                            Err(error) => log_telemetry_error("Automatic supply close", error),
                        }
                        continue;
                    }
                    if crate::gse::manual_stop_pending(&state)
                        && !matches!(cmd, TelemetryCommand::Abort | TelemetryCommand::NitrogenClose | TelemetryCommand::NitrousClose | TelemetryCommand::PauseFill | TelemetryCommand::CancelFill)
                        && !crate::sequences::is_station_utility_command(crate::sequences::command_name(&cmd)) {
                        emit_notification_warning(&state, "Manual Stop is pending; new control action was not dispatched");
                        continue;
                    }
                    if matches!(cmd, TelemetryCommand::RetractPlumbing)
                        && let Err(message) = crate::actuator_plumbing::validate_motion_origin(&state, plumbing_origin) {
                            emit_notification_warning(&state, &message);
                            continue;
                        }
                    state.record_command_accepted(&cmd, get_current_timestamp_ms());
                    if crate::runtime_mode::is_hitl()
                    && let Some(index)=match &cmd {
                        TelemetryCommand::TogglePlumbingDelayInterlock=>Some(0),
                        TelemetryCommand::ToggleChecklistInterlock=>Some(1),
                        TelemetryCommand::ToggleSupplyInterlock=>Some(2),
                        TelemetryCommand::ToggleBoardStateProofInterlock=>Some(3),
                        _=>None,
                    } {
                        // Policy-only: keep an existing capture/fill untouched.
                        // The actual flag mutation advances Launch authority.
                        state.toggle_hitl_safety_interlock(index);
                        sequences::refresh_action_policy_now(&state);
                        state.broadcast_action_policy_snapshot();
                        continue;
                    }
                    if crate::gse::consume_fill_noop(&state, &cmd) {
                        continue;
                    }
                    state.auto_zero.lock().unwrap().cancel_for_command(&cmd);
                    if crate::auto_zero::before_fill(&state, &cmd) { continue; }
                    if crate::runtime_mode::is_testing() && matches!(cmd,TelemetryCommand::RetractPlumbing)&&flight_sim::sim_mode_enabled() {
                        if let Err(error)=crate::gse::admit_simulated_retraction_stamped(&state,plumbing_origin,|source,observed|flight_sim::handle_command_stamped(&cmd,source,observed)) {
                            emit_notification_warning(&state,error);
                        }
                        continue;
                    }
                    let gse_handled = crate::gse::handle_command_with_origins(&state, &cmd, plumbing_origin, launch_revision);
                    if gse_handled {
                        continue;
                    }
                    if matches!(cmd, TelemetryCommand::Abort) {
                        state.set_abort_indicator_latched(true);
                        sequences::refresh_action_policy_now(&state);
                        state.broadcast_action_policy_snapshot();
                    }
                    if crate::runtime_mode::is_testing() && matches!(crate::sequences::command_name(&cmd), "Launch" | "GroundStationLaunch") && flight_sim::sim_mode_enabled() {
                        // Valves and igniter by hand stay locked from here.
                        let _locked = crate::launch_lock::press(&state);
                        let original_utc=match crate::system_clock::required_control_network_utc_ms(&router){Ok(value)=>value,Err(error)=>{emit_notification_warning(&state,error.to_string());continue;}};
                        if let Err(error) = crate::gse::simulated_launch_preflight(&state) { emit_notification_warning(&state, error); continue; }
                        let ticket = match crate::gse::inhibit_automatic_actions_for_launch_revision(&state,launch_revision) {
                            Ok(ticket) => ticket,
                            Err(error) => { emit_notification_warning(&state, error); continue; }
                        };
                        let observed_utc=match crate::system_clock::required_control_network_utc_ms(&router){Ok(value)=>value,Err(error)=>{emit_notification_warning(&state,error.to_string());continue;}};
                        // The flight starts from the site configured now.
                        flight_sim::refresh_origin(&state);
                        match crate::gse::admit_simulated_launch(&state, ticket, || flight_sim::handle_command_stamped(&cmd,original_utc,observed_utc)) {
                            Ok(_) => drop(crate::launch_lock::sent(&state)),
                            Err(error) => emit_notification_warning(&state, error),
                        }
                        // Even a declined model command cannot fall through
                        // into physical dispatch after durable admission.
                        continue;
                    }
                    if flight_sim::handle_command(&cmd) {
                        continue;
                    }
                    match cmd {
                        TelemetryCommand::OperatorPhase { .. } | TelemetryCommand::FillWithRecording { .. } | TelemetryCommand::ColdFlowPanelRelease { .. } | TelemetryCommand::QueuedOperator { .. } | TelemetryCommand::AutomaticAbort { .. } | TelemetryCommand::AutomaticNitrogenClose { .. } | TelemetryCommand::AutomaticNitrousClose { .. } => unreachable!("automatic intent checked before dispatch"),
                        TelemetryCommand::StartFill | TelemetryCommand::PauseFill
                        | TelemetryCommand::CancelFill | TelemetryCommand::ValveSelfTest
                        | TelemetryCommand::NitrogenTest | TelemetryCommand::Turbocharge => unreachable!("GSE commands handled before dispatch"),
                        TelemetryCommand::Dump => {
                                let key = ValveBoardCommands::DumpOpen as u8;
                                let is_on = effective_umbilical_valve_state(&state, key).unwrap_or(false);
                                let cmd = if is_on {
                                    ValveBoardCommands::DumpClose
                                } else {
                                    ValveBoardCommands::DumpOpen
                                };
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("VALVE_COMMAND"),
                                    key,
                                    !is_on,
                                    cmd as u8,
                                    "Dump command",
                                );
                                gs_debug_println!("Dump command sent {:?}", cmd);
                            }
                        TelemetryCommand::Abort => {
                                state.clear_launch_sequence_command_pending();
                                state.launch_mode_gate.clear_sent();
                                let queued = if automatic_abort_sent {
                                    Ok(())
                                } else if automatic_abort {
                                    match crate::gse::queue_automatic_abort_for_generation(&state, &router,
                                        automatic_generation.expect("automatic abort has generation"),
                                        "Automatic zero failure abort") {
                                        Ok(false) => continue,
                                        queued => queued.map(drop),
                                    }
                                } else {
                                    queue_abort_packet(&router, "Manual Abort Command Issued")
                                };
                                if let Err(e) = queued {
                                    log_telemetry_error("failed to log Abort command", e);
                                } else {
                                    flush_command_tx(&router, "Abort command tx");
                                    gs_debug_println!("Abort command accepted for delivery");
                                }
                                emit_error(&state, if automatic_abort { "Automatic zero failure abort triggered!" } else { "Manual abort triggered!" }.to_string());

                            }
                        TelemetryCommand::Igniter => {
                                let key = ActuatorBoardCommands::IgniterOn as u8;
                                let is_on = effective_umbilical_valve_state(&state, key).unwrap_or(false);
                                let cmd = if is_on {
                                    ActuatorBoardCommands::IgniterOff
                                } else {
                                    ActuatorBoardCommands::IgniterOn
                                };
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                    key,
                                    !is_on,
                                    cmd as u8,
                                    "Igniter command",
                                );
                                if !is_on {
                                    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::IgniterCommand);
                                }
                                gs_debug_println!("Igniter command sent {:?}", cmd);
                            }
                        TelemetryCommand::IgniterSequence if crate::runtime_mode::is_hitl() => {
                                let payload = [ActuatorBoardCommands::IgniterSequence as u8];
                                match crate::gse::queue_controller_with_stop_fence(&state, &router, crate::telemetry_schema::data_type("ACTUATOR_COMMAND"), &payload) {
                                  Err(e) => log_telemetry_error("failed to log IgniterSequence command", e),
                                  Ok(false) => emit_notification_warning(&state, "Manual Stop is pending; igniter sequence not queued"),
                                  Ok(true) => {
                                    log_command_dispatch(
                                        "IgniterSequence command",
                                        "umbilical_comms",
                                        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                        &payload,
                                    );
                                    flush_command_tx(&router, "IgniterSequence command tx");
                                    crate::igniter_fire_confirm::note_fire(&state, crate::igniter_fire_confirm::Evidence::IgniterSequence);
                                  }
                                }
                                gs_debug_println!("IgniterSequence command processed");
                            }
                        TelemetryCommand::Pilot => {
                                let key = ValveBoardCommands::PilotOpen as u8;
                                let is_on = effective_umbilical_valve_state(&state, key).unwrap_or(false);
                                let cmd = if is_on {
                                    ValveBoardCommands::PilotClose
                                } else {
                                    ValveBoardCommands::PilotOpen
                                };
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("VALVE_COMMAND"),
                                    key,
                                    !is_on,
                                    cmd as u8,
                                    "Pilot command",
                                );
                                gs_debug_println!("Pilot command sent {:?}", cmd);
                            }
                        TelemetryCommand::NormallyOpen => {
                                let key = ValveBoardCommands::NormallyOpenOpen as u8;
                                let effective_state = effective_umbilical_valve_state(&state, key);
                                let should_close_for_armed_launch = effective_state.is_none()
                                    && state.local_flight_state_snapshot() == FlightState::Armed;
                                let is_on = effective_state.unwrap_or(false);
                                let target = !(is_on || should_close_for_armed_launch);
                                let cmd = if target {
                                    ValveBoardCommands::NormallyOpenOpen
                                } else {
                                    ValveBoardCommands::NormallyOpenClose
                                };
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("VALVE_COMMAND"),
                                    key,
                                    target,
                                    cmd as u8,
                                    "NormallyOpen command",
                                );
                                gs_debug_println!("Tanks command sent {:?}", cmd);
                            }
                        TelemetryCommand::Nitrogen => {
                                let cmd_id = ActuatorBoardCommands::NitrogenOpen as u8;
                                let is_on = effective_umbilical_valve_state(&state, cmd_id).unwrap_or(false);
                                let cmd = if is_on {
                                    ActuatorBoardCommands::NitrogenClose
                                } else {
                                    ActuatorBoardCommands::NitrogenOpen
                                };
                                // An open during a seeded FC hold goes only with
                                // the operator's confirmation admitted for it.
                                if !is_on
                                    && let Some(reason) =
                                        crate::gse::overpressure::supply_open_dispatch_refusal(&state, supply_permit)
                                {
                                    emit_notification_warning(&state, format!("Nitrogen not sent: {reason}"));
                                    continue;
                                }
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                    cmd_id,
                                    !is_on,
                                    cmd as u8,
                                    "Nitrogen command",
                                );
                                gs_debug_println!("Nitrogen command sent {:?}", cmd);
                            }
                        TelemetryCommand::NitrogenClose => {
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                    ActuatorBoardCommands::NitrogenOpen as u8,
                                    false,
                                    ActuatorBoardCommands::NitrogenClose as u8,
                                    "NitrogenClose command",
                                );
                                gs_debug_println!("Nitrogen explicit close command sent");
                            }
                        TelemetryCommand::RetractPlumbing => {
                            queue_guarded_plumbing_motion(&state, &router, plumbing_origin);
                        }
                        TelemetryCommand::Nitrous => {
                                let cmd_id = ActuatorBoardCommands::NitrousOpen as u8;
                                let is_on = effective_umbilical_valve_state(&state, cmd_id).unwrap_or(false);
                                let cmd = if is_on {
                                    ActuatorBoardCommands::NitrousClose
                                } else {
                                    ActuatorBoardCommands::NitrousOpen
                                };
                                // An open during a seeded FC hold goes only with
                                // the operator's confirmation admitted for it.
                                if !is_on
                                    && let Some(reason) =
                                        crate::gse::overpressure::supply_open_dispatch_refusal(&state, supply_permit)
                                {
                                    emit_notification_warning(&state, format!("Nitrous not sent: {reason}"));
                                    continue;
                                }
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                    cmd_id,
                                    !is_on,
                                    cmd as u8,
                                    "Nitrous command",
                                );
                                gs_debug_println!("Nitrous command sent: {:?}", cmd);
                            }
                        TelemetryCommand::NitrousClose => {
                                queue_guarded_fill_command(
                                    &state,
                                    &router,
                                    crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                                    ActuatorBoardCommands::NitrousOpen as u8,
                                    false,
                                    ActuatorBoardCommands::NitrousClose as u8,
                                    "NitrousClose command",
                                );
                                gs_debug_println!("Nitrous explicit close command sent");
                            }
                        TelemetryCommand::ResetSim => {}
                        TelemetryCommand::ContinueFillSequence => {
                                state.request_fill_sequence_continue();
                                gs_debug_println!("ContinueFillSequence command accepted");
                            }
                        TelemetryCommand::Postinit => {
                                if let Err(e) = queue_locally_routed_flight_command(
                                    &state,
                                    &router,
                                    "Postinit command",
                                    &[FlightComputerCommands::Postinit as u8],
                                ) {
                                    log_telemetry_error("failed to log Postinit command", e);
                                } else {
                                    flush_command_tx(&router, "Postinit command tx");
                                }
                                gs_debug_println!("Postinit command sent to flight computer");
                            }
                        TelemetryCommand::Launch => {
                                // Valves and igniter by hand stay locked from here.
                                let _locked = crate::launch_lock::press(&state);
                                if hold_launch_for_loadcell_zero(&state, &router, HeldLaunch {
                                    command: TelemetryCommand::Launch, launch_revision, recovery_origin, queued_generation,
                                    pressed: crate::gse::LaunchAdmission::capture(&state),
                                    _launch_hold: launch_hold.clone(),
                                    _locked: crate::launch_lock::press(&state),
                                }) { continue; }
                                if !launch_goes_to_flight_computer() {
                                    handle_local_ground_station_launch_command(state.clone(), router.clone(),launch_revision).await;
                                } else {
                                    handle_flight_computer_launch_command(state.clone(), router.clone(),launch_revision).await;
                                }
                            }
                        TelemetryCommand::GroundStationLaunch if crate::runtime_mode::is_hitl_or_test_fire() => {
                                let _locked = crate::launch_lock::press(&state);
                                if hold_launch_for_loadcell_zero(&state, &router, HeldLaunch {
                                    command: TelemetryCommand::GroundStationLaunch, launch_revision, recovery_origin, queued_generation,
                                    pressed: crate::gse::LaunchAdmission::capture(&state),
                                    _launch_hold: launch_hold.clone(),
                                    _locked: crate::launch_lock::press(&state),
                                }) { continue; }
                                handle_local_ground_station_launch_command(state.clone(), router.clone(),launch_revision).await;
                            }
                        TelemetryCommand::ToggleButtonInterlock if crate::runtime_mode::is_hitl() => {
                                let enabled = state.toggle_hitl_button_interlock();
                                sequences::refresh_action_policy_now(&state);
                                state.broadcast_action_policy_snapshot();
                                gs_debug_println!("HITL button interlock toggled: {enabled}");
                        }
                        TelemetryCommand::ToggleGroundStationControl if crate::runtime_mode::is_hitl() => {
                            // Consumed by gse::handle_command before this match.
                        }
                        TelemetryCommand::ToggleLaunchInterlock if crate::runtime_mode::is_hitl() => {
                                let enabled = state.toggle_hitl_launch_interlock();
                                sequences::refresh_action_policy_now(&state);
                                state.broadcast_action_policy_snapshot();
                                gs_debug_println!("HITL launch interlock toggled: {enabled}");
                        }
                        TelemetryCommand::TogglePlumbingDelayInterlock
                        |TelemetryCommand::ToggleChecklistInterlock
                        |TelemetryCommand::ToggleSupplyInterlock
                        |TelemetryCommand::ToggleBoardStateProofInterlock if crate::runtime_mode::is_hitl() =>unreachable!("pure policy handled before capture/GSE handoff"),
                        TelemetryCommand::TogglePhysicalLaunchMode if crate::runtime_mode::is_hitl() => {
                                let uses_gs = state.toggle_hitl_physical_launch_mode();
                                sequences::refresh_action_policy_now(&state);
                                state.broadcast_action_policy_snapshot();
                                gs_debug_println!("HITL physical launch mode toggled: uses_ground_station={uses_gs}");
                        }
                        TelemetryCommand::ToggleAvBayUnderglow => {
                            match crate::network_variables::toggle_underglow(&router) {
                                Ok(enabled) => {
                                    sequences::refresh_action_policy_now(&state);
                                    state.broadcast_action_policy_snapshot();
                                    gs_debug_println!("AV bay underglow network variable toggled: {enabled}");
                                }
                                Err(err) => {
                                    emit_notification_warning(
                                        &state,
                                        format!("Failed to persist or publish AV bay underglow: {err}"),
                                    );
                                }
                            }
                        }
                        TelemetryCommand::ToggleFlightBuzzer => {
                            match crate::network_variables::toggle_flight_buzzer(&router) {
                                Ok(enabled) => {
                                    sequences::refresh_action_policy_now(&state);
                                    state.broadcast_action_policy_snapshot();
                                    gs_debug_println!("Flight buzzer network variable toggled: {enabled}");
                                }
                                Err(err) => {
                                    emit_notification_warning(
                                        &state,
                                        format!("Failed to persist or publish Flight buzzer: {err}"),
                                    );
                                }
                            }
                        }
                        TelemetryCommand::ResetLaunchLatch if crate::runtime_mode::is_hitl() => {
                                state.set_launch_indicator_latched(false);
                                sequences::refresh_action_policy_now(&state);
                                state.broadcast_action_policy_snapshot();
                                gs_debug_println!("Launch indicator latch reset");
                        }
                        TelemetryCommand::ResetFlightState if crate::runtime_mode::is_hitl() => {
                            reset_operator_flight_state(&state);
                        }
                        TelemetryCommand::ResetTClock => {
                            state.reset_launch_clock();
                        }
                        TelemetryCommand::AdvanceFlightState if crate::runtime_mode::is_hitl() => {
                            let current = *state.state.lock().unwrap();
                            let next = operator_mode_adjacent_flight_state(current, 1);
                            if let Some(cmd_id) = hitl_flight_command_id(&cmd) {
                                if let Err(e) = queue_locally_routed_flight_command_with_launch_revision(
                                    &state,
                                    &router,
                                    "AdvanceFlightState command",
                                    &[cmd_id],launch_revision,
                                ) {
                                    log_telemetry_error("failed to log AdvanceFlightState command", e);
                                } else {
                                    flush_command_tx(&router, "AdvanceFlightState command tx");
                                }
                                gs_debug_println!("AdvanceFlightState command sent to flight computer ({cmd_id})");
                            }
                            set_local_flight_state_for_operator_mode(&state, next,launch_revision).await;
                            gs_debug_println!("Operator-mode flight state advanced: {:?} -> {:?}", current, next);
                        }
                        TelemetryCommand::RewindFlightState if crate::runtime_mode::is_hitl() => {
                            let current = *state.state.lock().unwrap();
                            let next = operator_mode_adjacent_flight_state(current, -1);
                            if let Some(cmd_id) = hitl_flight_command_id(&cmd) {
                                if let Err(e) = queue_locally_routed_flight_command_with_launch_revision(
                                    &state,
                                    &router,
                                    "RewindFlightState command",
                                    &[cmd_id],launch_revision,
                                ) {
                                    log_telemetry_error("failed to log RewindFlightState command", e);
                                } else {
                                    flush_command_tx(&router, "RewindFlightState command tx");
                                }
                                gs_debug_println!("RewindFlightState command sent to flight computer ({cmd_id})");
                            }
                            set_local_flight_state_for_operator_mode(&state, next,launch_revision).await;
                            gs_debug_println!("Operator-mode flight state rewound: {:?} -> {:?}", current, next);
                        }
                        TelemetryCommand::AdvanceFlightState if crate::runtime_mode::is_test_fire() => {
                                let current = *state.state.lock().unwrap();
                                let next = operator_mode_adjacent_flight_state(current, 1);
                                set_local_flight_state_for_operator_mode(&state, next,launch_revision).await;
                                gs_debug_println!("Operator-mode flight state advanced: {:?} -> {:?}", current, next);
                        }
                        TelemetryCommand::RewindFlightState if crate::runtime_mode::is_test_fire() => {
                                let current = *state.state.lock().unwrap();
                                let next = operator_mode_adjacent_flight_state(current, -1);
                                set_local_flight_state_for_operator_mode(&state, next,launch_revision).await;
                                gs_debug_println!("Operator-mode flight state rewound: {:?} -> {:?}", current, next);
                        }
                        TelemetryCommand::DeployParachute
                        | TelemetryCommand::ExpandParachute
                        | TelemetryCommand::KalmanStart if crate::runtime_mode::is_hitl() => {
                            send_operator_flight_command(&state, &router, &cmd, _operator_claim.is_some());
                        }
                        // Sensor re-inits and Kalman stop/reset: every mode with an FC.
                        TelemetryCommand::ReinitSensors
                        | TelemetryCommand::ReinitBarometer
                        | TelemetryCommand::ReinitIMU
                        | TelemetryCommand::DisableIMU
                        | TelemetryCommand::KalmanStop
                        | TelemetryCommand::KalmanReset if !crate::runtime_mode::is_test_fire() => {
                            // The station Launch may have been sent since the press.
                            if let Some(reason) = crate::fc_kalman::refusal(&state, &cmd) {
                                emit_notification_warning(&state, format!("{}: {reason}", crate::sequences::command_name(&cmd)));
                                continue;
                            }
                            send_operator_flight_command(&state, &router, &cmd, _operator_claim.is_some());
                            if matches!(cmd, TelemetryCommand::KalmanStop) {
                                crate::fc_kalman::refresh_fc_after_stop(&state);
                            }
                        }
                        TelemetryCommand::IgtExit => {
                            match crate::igt::command_gate(&state, &cmd) {
                                Some(Ok(())) => {
                                    if let Err(error) = crate::igt::send(&state, &router, &cmd) {
                                        emit_notification_warning(&state, error);
                                    }
                                }
                                Some(Err(reason)) => emit_notification_warning(
                                    &state,
                                    format!("{}: {reason}", crate::sequences::command_name(&cmd)),
                                ),
                                None => {}
                            }
                        }
                        TelemetryCommand::FcSdRetry => {
                            if let Err(error) = crate::igt::fc_sd::send(&state, &router) {
                                emit_notification_warning(&state, format!("FcSdRetry: {error}"));
                            }
                        }
                        // Entering a ground test (its pyros live) is sent only
                        // by the ticketed review (igt::confirm), never from the queue.
                        TelemetryCommand::IgtEnter | TelemetryCommand::IgtThrust => emit_notification_warning(
                            &state,
                            format!(
                                "{} refused: it needs the ground test review (POST /api/igt/prepare, then /api/igt/confirm).",
                                crate::sequences::command_name(&cmd)
                            ),
                        ),
                        // Mode-only commands are refused at deserialization
                        // outside their mode; anything else is reported here.
                        _ => emit_notification_warning(
                            &state,
                            crate::runtime_mode::unavailable(crate::sequences::command_name(&cmd)),
                        ),
                    }
                }
                _ = heartbeat_interval.tick() => {
                    // Ends an igniter fire window whose sense stream stopped.
                    crate::igniter_fire_confirm::service(&state);
                    if !heartbeat_cadence.due(crate::simulation_clock_ms()) { continue; }
                    // Retry only failed durable admission; stable clocks emit nothing.
                    let _ = crate::network_variables::retry_pending_daq_log_clock_for_state(&state, &router);
                    let heartbeat_accepted=heartbeat::queue_station_heartbeat(&router).is_ok();
                    let evidence=crate::alert_condition_producers::heartbeat_enqueue(heartbeat_accepted);
                    let heartbeat_condition=crate::alert_condition_runtime::observe(&state,evidence.key,evidence.state,evidence.message,get_current_timestamp_ms() as i64);
                    crate::alert_condition_runtime::request_repair(&state);
                    if heartbeat_accepted {
                        state.mark_board_seen(
                            Board::GroundStation.sender_id(),
                            get_current_timestamp_ms(),
                        );
                        heartbeat_failed = false;
                    } else if !heartbeat_failed {
                            crate::web::emit_warning_linked(
                                &state,
                                "Warning: Ground Station heartbeat send failed",
                                heartbeat_condition,
                            );
                            heartbeat_failed = true;

                    }
                }
                _ = handle_interval.tick() => {
                    crate::operator_command_resend::service(&state, &router);
                    // A relaying or listening RRLS: a write or readback it
                    // passed on changed the underglow/buzzer rows.
                    if crate::primary_mirror::relayed_outputs::take_changed() {
                        state.broadcast_action_policy_snapshot();
                    }
                    if let Err(err) = crate::network_variables::resend_settled_flight_state(&router) {
                        log::warn!("FLIGHT_STATE: settle re-send failed: {err}");
                    }
                    if crate::network_variables::reconcile_network_outputs_for_state(&state, &router) {
                        sequences::refresh_action_policy_now(&state);
                        state.broadcast_action_policy_snapshot();
                    }
                    let ingress_dropped = state.ring_buffer.lock().unwrap().dropped();
                    if let Some(warning) =
                        ingress_drop_warning.observe(ingress_dropped, get_current_timestamp_ms())
                    {
                        eprintln!("{warning}");
                        emit_warning(&state, warning);
                    }
                    for _ in 0..packet_enqueue_burst {
                        match packet_tx.try_reserve() {
                            Ok(permit) => {
                                let pkt = {
                                    let mut rb = state.ring_buffer.lock().unwrap();
                                    rb.pop_oldest()
                                };
                                let Some(pkt) = pkt else {
                                    break;
                                };
                                state.safety_tap.lock().unwrap().record(&pkt);
                                permit.send(pkt);
                            }
                            Err(TrySendError::Full(_)) => {
                                let now_ms = get_current_timestamp_ms();
                                if now_ms.saturating_sub(last_backpressure_log_ms)
                                    >= BACKPRESSURE_LOG_INTERVAL_MS
                                {
                                    eprintln!(
                                        "Telemetry ingest backpressured: processing queue is full"
                                    );
                                    last_backpressure_log_ms = now_ms;
                                }
                                break;
                            }
                            Err(TrySendError::Closed(_)) => {
                                if !packet_worker_failure_reported {
                                    emit_warning(
                                        &state,
                                        "Warning: telemetry processing worker stopped unexpectedly; restart backend",
                                    );
                                    packet_worker_failure_reported = true;
                                }
                                break;
                            }
                        }
                    }
                }
                recv = shutdown_rx.recv() => {
                    match recv {
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) | Err(broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
        }
    }

    let worker_shutdown_timeout = Duration::from_secs(10);
    let mut shutdown_outcome = TelemetryShutdownOutcome {
        ingress_quiesced: !worker_startup_failed,
    };

    for worker in comms_workers {
        match tokio::time::timeout(
            worker_shutdown_timeout,
            tokio::task::spawn_blocking(move || worker.join()),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(_))) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!("Comms worker panicked during shutdown");
            }
            Ok(Err(e)) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!("Comms worker join task failed: {e}");
            }
            Err(_) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!(
                    "Comms worker did not shut down within {:?}",
                    worker_shutdown_timeout
                );
            }
        }
    }

    if let Some(worker) = router_worker {
        match tokio::time::timeout(
            worker_shutdown_timeout,
            tokio::task::spawn_blocking(move || worker.join()),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(_))) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!("Router worker panicked during shutdown");
            }
            Ok(Err(e)) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!("Router worker join task failed: {e}");
            }
            Err(_) => {
                shutdown_outcome.ingress_quiesced = false;
                eprintln!(
                    "Router worker did not shut down within {:?}",
                    worker_shutdown_timeout
                );
            }
        }
    }

    // Stop intake first, then wait for packet worker to drain packet queue.
    drop(packet_tx);
    match tokio::time::timeout(worker_shutdown_timeout, packet_worker).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            shutdown_outcome.ingress_quiesced = false;
            eprintln!("Packet worker ended with error: {e}");
        }
        Err(_) => {
            shutdown_outcome.ingress_quiesced = false;
            eprintln!(
                "Packet worker did not shut down within {:?}",
                worker_shutdown_timeout
            );
        }
    }

    match tokio::time::timeout(worker_shutdown_timeout, db_worker).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            shutdown_outcome.ingress_quiesced = false;
            eprintln!("DB worker ended with error: {e}");
        }
        Err(_) => {
            shutdown_outcome.ingress_quiesced = false;
            eprintln!(
                "DB worker did not shut down within {:?}",
                worker_shutdown_timeout
            );
        }
    }
    shutdown_outcome
}
