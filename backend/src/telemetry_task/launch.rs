//! Launch dispatch: local ground-station launch, the flight-computer launch and held launches.

use super::*;

/// `pressed` is the press-time ticket of a Launch held behind the loadcell
/// zero; `None` is an immediate press.
pub(super) async fn send_local_ground_station_launch(
    state: Arc<AppState>,
    router: Arc<Router>,
    launch_revision: Option<u64>,
    pressed: Option<crate::gse::LaunchAdmission>,
) {
    if let Some(reason) =
        crate::checklists::launch_block().filter(|_| state.checklist_enforcement_enabled())
    {
        emit_notification_warning(&state, reason);
        return;
    }
    if vent_valve_known_open_for_launch(&state) {
        // HITL warns only: the last report may come from a Valve Board that is
        // gone, leaving no way to close it and no way to send Launch.
        if crate::runtime_mode::is_hitl() {
            emit_notification_warning(
                &state,
                "Vent valve is still reported open; sending Launch anyway (HITL).",
            );
        } else {
            warn_launch_blocked_by_vent_valve(&state);
            sequences::refresh_action_policy_now(&state);
            state.broadcast_action_policy_snapshot();
            gs_debug_println!("Launch command ignored because vent valve is reported open");
            return;
        }
    }
    if matches!(
        state.launch_clock_snapshot().kind,
        LaunchClockKind::TMinus | LaunchClockKind::TPlus
    ) {
        emit_notification_warning(
            &state,
            "Launch not sent: the T-clock is already running. Use Reset all boards to send Launch again.",
        );
        return;
    }
    if !state.try_begin_launch_sequence_command() {
        emit_notification_warning(
            &state,
            "Launch not sent: the last Launch is still waiting for the Valve Board to start its sequence. Use Reset all boards to send Launch again.",
        );
        return;
    }
    if state.recording_status_snapshot().mode != RecordingModeWire::Recording {
        let _ = state
            .db_queue_tx
            .send(DbQueueItem::Control(RecordingCommand::StartNow))
            .await;
        gs_debug_println!("Ground-station launch auto-started DB recording");
    }
    // Refuse known missing ignition evidence before recording a sticky Fire
    // intent. Final nonce/epoch/Stop/route checks still run at SDK admission.
    if let Err(reason) = crate::gse::launch_preflight(&state, &router) {
        state.clear_launch_sequence_command_pending();
        emit_notification_warning(&state, reason);
        return;
    }
    let admitted = crate::unpin::blocking(|| {
        if crate::runtime_mode::is_hitl() {
            crate::gse::record_inhibition_for_pressed_launch(&state, launch_revision, pressed)
        } else {
            crate::gse::record_fire_intent_for_pressed_launch(&state, launch_revision, pressed)
        }
    });
    let attempt = match admitted {
        Ok(attempt) => attempt,
        Err(error) => {
            state.clear_launch_sequence_command_pending();
            emit_notification_warning(&state, error);
            return;
        }
    };
    let ticket = attempt.ticket;
    let packet = match build_launch_packet(
        &router,
        "VALVE_COMMAND",
        "VALVE_BOARD",
        &[ValveBoardCommands::Sequence as u8],
    ) {
        Ok(packet) => packet,
        Err(error) => {
            state.clear_launch_sequence_command_pending();
            let refusal = crate::gse::LaunchQueueError {
                admitted: 0,
                message: format!("Launch packet preparation failed: {error}"),
            };
            report_refused_launch(&state, attempt, refusal, launch_packet_count(1));
            return;
        }
    };
    // Station mode changes stay refused until the countdown starts.
    state.launch_mode_gate.mark_sent();
    // Valves and igniter by hand stay locked until the launch ends.
    let lock_sent = crate::launch_lock::sent(&state);
    let queued = crate::unpin::blocking(|| {
        crate::gse::queue_admitted_launch_packets_counted(&state, &router, ticket, vec![packet])
    });
    if let Err(refusal) = queued {
        state.clear_launch_sequence_command_pending();
        state.launch_mode_gate.clear_sent();
        if refusal.admitted == 0 {
            crate::launch_lock::unsent(&state, lock_sent);
        }
        report_refused_launch(&state, attempt, refusal, launch_packet_count(1));
        return;
    }
    state.begin_daq_launch_log();
    log_command_dispatch(
        "Valve launch sequence command",
        "umbilical_comms",
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[ValveBoardCommands::Sequence as u8],
    );
    flush_command_tx(&router, "Valve launch sequence command tx");
    // Zero before Launch already replaced the at-launch capture.
    if pressed.is_none() {
        crate::auto_zero::launch(&state);
    }
    state.set_launch_indicator_latched(true);
    sequences::refresh_action_policy_now(&state);
    state.broadcast_action_policy_snapshot();
    // Recording only, after the Launch was accepted and sent: a HITL run is
    // captured from the press (the countdown below joins it).
    crate::recording_store::observe_launch_press(&state);
    start_hitl_launch_clock_without_valve_board(&state);
    gs_debug_println!(
        "Ground-station launch sequence command sent; waiting for valve-board clock start"
    );
}
/// Packets a Launch has: `commands` and, outside HITL, the FLIGHT_STATE
/// Launch ahead of them.
pub(super) fn launch_packet_count(commands: usize) -> usize {
    commands + usize::from(!crate::runtime_mode::is_hitl())
}
/// Report a Launch that did not go out whole. One none of whose `packets`
/// the SDK took reached no board: what its press recorded is undone so that
/// Launch is available again (unless a newer Stop, Abort or reset, or a
/// changed record, keeps it, which the message then names). Any other keeps
/// its own handling and report.
pub(super) fn report_refused_launch(
    state: &Arc<AppState>,
    attempt: crate::gse::LaunchAttempt,
    refusal: crate::gse::LaunchQueueError,
    packets: usize,
) {
    if refusal.admitted != 0 {
        emit_notification_warning(state, refusal.message);
        return;
    }
    match crate::unpin::blocking(|| {
        crate::gse::undo_unsent_launch(state, attempt, &refusal, packets)
    }) {
        Ok(()) => {
            log::warn!(
                "Launch refused with no packet taken, and undone: {}",
                refusal.message
            );
            let reason = refusal
                .message
                .trim_end_matches(crate::gse::LAUNCH_STAYS_INHIBITED);
            emit_notification_warning(
                state,
                format!("{}. Reason: {reason}", crate::gse::LAUNCH_UNDONE_MESSAGE),
            );
            sequences::refresh_action_policy_now(state);
            state.broadcast_action_policy_snapshot();
        }
        Err(why) => {
            log::error!(
                "Launch refused with no packet taken, not undone ({why}): {}",
                refusal.message
            );
            emit_notification_warning(state, format!("{} (not undone: {why})", refusal.message));
        }
    }
}
pub(super) async fn handle_flight_computer_launch_command(
    state: Arc<AppState>,
    router: Arc<Router>,
    launch_revision: Option<u64>,
) {
    send_flight_computer_launch(state, router, launch_revision, None).await;
}
/// `pressed` is the press-time ticket of a Launch held behind the loadcell
/// zero; `None` is an immediate press.
pub(super) async fn send_flight_computer_launch(
    state: Arc<AppState>,
    router: Arc<Router>,
    launch_revision: Option<u64>,
    pressed: Option<crate::gse::LaunchAdmission>,
) {
    if let Some(reason) =
        crate::checklists::launch_block().filter(|_| state.checklist_enforcement_enabled())
    {
        emit_notification_warning(&state, reason);
        return;
    }
    if vent_valve_known_open_for_launch(&state) {
        // HITL warns only: the last report may come from a Valve Board that is
        // gone, leaving no way to close it and no way to send Launch.
        if crate::runtime_mode::is_hitl() {
            emit_notification_warning(
                &state,
                "Vent valve is still reported open; sending Launch anyway (HITL).",
            );
        } else {
            warn_launch_blocked_by_vent_valve(&state);
            sequences::refresh_action_policy_now(&state);
            state.broadcast_action_policy_snapshot();
            gs_debug_println!("Launch command ignored because vent valve is reported open");
            return;
        }
    }
    if matches!(
        state.launch_clock_snapshot().kind,
        LaunchClockKind::TMinus | LaunchClockKind::TPlus
    ) {
        emit_notification_warning(
            &state,
            "Launch not sent: the T-clock is already running. Use Reset all boards to send Launch again.",
        );
        return;
    }
    if state.recording_status_snapshot().mode != RecordingModeWire::Recording {
        let _ = state
            .db_queue_tx
            .send(DbQueueItem::Control(RecordingCommand::StartNow))
            .await;
        gs_debug_println!("Launch auto-started DB recording");
    }
    // Refuse known missing ignition evidence before recording a sticky Fire
    // intent. Final nonce/epoch/Stop/route checks still run at SDK admission.
    if let Err(reason) = crate::gse::launch_preflight(&state, &router) {
        state.clear_launch_sequence_command_pending();
        emit_notification_warning(&state, reason);
        return;
    }
    let admitted = crate::unpin::blocking(|| {
        if crate::runtime_mode::is_hitl() {
            crate::gse::record_inhibition_for_pressed_launch(&state, launch_revision, pressed)
        } else {
            crate::gse::record_fire_intent_for_pressed_launch(&state, launch_revision, pressed)
        }
    });
    let attempt = match admitted {
        Ok(attempt) => attempt,
        Err(error) => {
            state.clear_launch_sequence_command_pending();
            emit_notification_warning(&state, error);
            return;
        }
    };
    let ticket = attempt.ticket;
    let packets = (|| -> sedsnet::TelemetryResult<Vec<Packet>> {
        Ok(vec![
            build_launch_packet(
                &router,
                "FLIGHT_COMMAND",
                "FLIGHT_CONTROLLER",
                &[FlightComputerCommands::Launch as u8],
            )?,
            build_launch_packet(
                &router,
                "VALVE_COMMAND",
                "VALVE_BOARD",
                &[ValveBoardCommands::Sequence as u8],
            )?,
        ])
    })();
    let packets = match packets {
        Ok(packets) => packets,
        Err(error) => {
            let refusal = crate::gse::LaunchQueueError {
                admitted: 0,
                message: format!("Launch packet preparation failed: {error}"),
            };
            report_refused_launch(&state, attempt, refusal, launch_packet_count(2));
            return;
        }
    };
    let total = launch_packet_count(packets.len());
    // Station mode changes stay refused until the countdown starts. A partly
    // admitted Launch below keeps refusing them: a packet may be on its way.
    state.launch_mode_gate.mark_sent();
    // Valves and igniter by hand stay locked until the launch ends.
    let lock_sent = crate::launch_lock::sent(&state);
    let queued = crate::unpin::blocking(|| {
        crate::gse::queue_admitted_launch_packets_counted(&state, &router, ticket, packets)
    });
    if let Err(refusal) = queued {
        // None taken: it reached no board, the lock ends (a refused press).
        if refusal.admitted == 0 {
            crate::launch_lock::unsent(&state, lock_sent);
        }
        // An accepted first packet remains an honest SDK owner. Only a
        // zero-owner CoreBusy suffix was re-offered (inside the same window);
        // never retry here or undo durable inhibition after partial admission.
        // An Abort ends this hold on mode changes, also one pressed during the
        // save, before the hold was marked. A Launch none of whose packets
        // was taken holds none either: nothing is on its way.
        if state.abort_indicator_latched() || refusal.admitted == 0 {
            state.launch_mode_gate.clear_sent();
        }
        report_refused_launch(&state, attempt, refusal, total);
        flush_command_tx(
            &router,
            "Launch admission failure: progress already accepted owners",
        );
        return;
    }
    if crate::runtime_mode::is_hitl_or_test_fire() || crate::runtime_mode::is_igt() {
        state.begin_daq_launch_log();
    }
    log_command_dispatch(
        "Launch command",
        "broadcast",
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[FlightComputerCommands::Launch as u8],
    );
    log_command_dispatch(
        "Valve launch sequence command",
        "umbilical_comms",
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[ValveBoardCommands::Sequence as u8],
    );
    flush_command_tx(&router, "FC and valve Launch command tx");
    // The thrust source's stream timeline starts at the FC Launch.
    if crate::runtime_mode::is_igt() {
        state
            .igt
            .thrust_stream
            .on_launch(crate::telemetry_task::get_current_timestamp_ms() as i64);
    }
    let flight_command_sent = true;
    let valve_command_sent = true;
    if flight_command_sent || valve_command_sent {
        if (crate::runtime_mode::is_hitl_or_test_fire() || crate::runtime_mode::is_igt())
            && pressed.is_none()
        {
            crate::auto_zero::launch(&state);
        }
        state.set_launch_indicator_latched(true);
        // Recording only, after the Launch was accepted and sent: a HITL run
        // is captured from the press (the countdown below joins it).
        crate::recording_store::observe_launch_press(&state);
        start_hitl_launch_clock_without_valve_board(&state);
        sequences::refresh_action_policy_now(&state);
        state.broadcast_action_policy_snapshot();
    }
    gs_debug_println!(
        "Launch command sent to flight computer: {}; valve board sequence command sent: {}",
        flight_command_sent,
        valve_command_sent
    );
}
/// A Launch press held behind the opt-in loadcell zero, with everything the
/// worker needs to re-run its send-time checks.
pub(super) struct HeldLaunch {
    pub(super) command: TelemetryCommand,
    pub(super) launch_revision: Option<u64>,
    pub(super) recovery_origin: Option<crate::operator_queue::manual_origin::Origin>,
    pub(super) queued_generation: Option<u64>,
    /// Stop/reset ownership at the press; any later Stop or reset refuses it.
    pub(super) pressed: crate::gse::LaunchAdmission,
    /// The press keeps holding station mode changes while it is held.
    pub(super) _launch_hold: Option<crate::launch_mode_gate::LaunchHold>,
    /// Valves and igniter by hand stay locked while it is held (launch_lock).
    pub(super) _locked: crate::launch_lock::Press,
}
/// Refusals a Launch press would meet anyway, checked before the zero so a
/// refused Launch never changes the tare. All are checked again at send time.
pub(super) fn held_launch_precheck(state: &Arc<AppState>) -> Result<(), String> {
    if let Some(reason) =
        crate::checklists::launch_block().filter(|_| state.checklist_enforcement_enabled())
    {
        return Err(reason.to_string());
    }
    if !crate::runtime_mode::is_hitl() && vent_valve_known_open_for_launch(state) {
        return Err(
            "Vent valve is still reported open. Close it before initiating the launch sequence."
                .into(),
        );
    }
    if matches!(
        state.launch_clock_snapshot().kind,
        LaunchClockKind::TMinus | LaunchClockKind::TPlus
    ) {
        return Err("Launch not sent: the T-clock is already running. Use Reset all boards to send Launch again.".into());
    }
    if state.launch_sequence_command_pending.load(Ordering::SeqCst) {
        return Err("Launch not sent: the last Launch is still waiting for the Valve Board to start its sequence. Use Reset all boards to send Launch again.".into());
    }
    if let Some(reason) = crate::gse::launch_journal_block(&state.launch_history.lock().unwrap()) {
        return Err(reason.into());
    }
    if crate::gse::turbocharge_active_nowait(state) {
        return Err(crate::gse::TURBOCHARGE_UNFINISHED_MESSAGE.into());
    }
    crate::ignition_pair::readiness(state).map_err(|reason| reason.to_string())
}
/// Zero before Launch (opt-in). Returns true when this press was taken over:
/// it is either refused now or held and sent later by `send_held_launch`.
pub(super) fn hold_launch_for_loadcell_zero(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    held: HeldLaunch,
) -> bool {
    if !crate::auto_zero::before_launch::enabled(state) {
        return false;
    }
    if crate::auto_zero::before_launch::held(state) {
        emit_notification_warning(state, crate::auto_zero::before_launch::ALREADY_PENDING);
        return true;
    }
    if let Err(reason) = held_launch_precheck(state) {
        emit_notification_warning(state, reason);
        sequences::refresh_action_policy_now(state);
        state.broadcast_action_policy_snapshot();
        return true;
    }
    let owned_state = state.clone();
    let owned_router = router.clone();
    let started = crate::auto_zero::before_launch::start(state, move |outcome| async move {
        if let crate::auto_zero::before_launch::Outcome::Failed(reason) = &outcome {
            emit_notification_warning(
                &owned_state,
                format!(
                    "Loadcell zero before Launch failed: {reason}. Sending Launch with the PREVIOUS loadcell calibration."
                ),
            );
        }
        send_held_launch(owned_state, owned_router, held).await;
    });
    if let Err(reason) = started {
        emit_notification_warning(state, reason);
    }
    true
}
/// The worker's own send-time checks, re-run for a held press, then the
/// ordinary Launch path with the press-time Stop/reset ticket.
pub(super) async fn send_held_launch(state: Arc<AppState>, router: Arc<Router>, held: HeldLaunch) {
    #[cfg(test)]
    held_launch_tests::entered();
    let refuse = |reason: String| {
        emit_notification_warning(&state, format!("Held Launch not sent: {reason}"));
        sequences::refresh_action_policy_now(&state);
        state.broadcast_action_policy_snapshot();
    };
    let _operator_claim = match held.queued_generation {
        Some(generation) => {
            match crate::gse::claim_manual_dispatch(&state, generation, held.recovery_origin) {
                Some(claim) => Some(claim),
                None => return refuse("a reset or recovery closed command admission".into()),
            }
        }
        None => None,
    };
    let Some(cmd) =
        command_at_dispatch_with_manual_origin(&state, held.command, held.recovery_origin)
    else {
        return refuse("command admission is closed".into());
    };
    if let Err(error) = crate::board_abort::validate_launch_revision(&state, held.launch_revision) {
        return refuse(error);
    }
    if !state.is_command_allowed(&cmd) {
        return refuse(format!("Command {cmd:?} blocked by sequence/key interlock"));
    }
    if crate::gse::manual_stop_pending(&state) {
        return refuse("Manual Stop is pending".into());
    }
    #[cfg(test)]
    held_launch_tests::before_send(&state);
    if matches!(
        cmd,
        TelemetryCommand::Launch | TelemetryCommand::GroundStationLaunch
    ) {
        // Display and record only: the fire attempt and its current outcome.
        crate::igniter_fire_confirm::note_fire(
            &state,
            crate::igniter_fire_confirm::Evidence::Launch,
        );
    }
    match cmd {
        TelemetryCommand::Launch => {
            if !launch_goes_to_flight_computer() {
                send_local_ground_station_launch(
                    state,
                    router,
                    held.launch_revision,
                    Some(held.pressed),
                )
                .await;
            } else {
                send_flight_computer_launch(
                    state,
                    router,
                    held.launch_revision,
                    Some(held.pressed),
                )
                .await;
            }
        }
        TelemetryCommand::GroundStationLaunch if crate::runtime_mode::is_hitl_or_test_fire() => {
            send_local_ground_station_launch(
                state,
                router,
                held.launch_revision,
                Some(held.pressed),
            )
            .await;
        }
        _ => {}
    }
}
