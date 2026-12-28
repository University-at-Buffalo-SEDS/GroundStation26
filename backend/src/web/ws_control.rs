//! WebSocket control-text handling.

use super::*;

pub(crate) async fn handle_ws_control_text_with_source(
    state_for_recv: Arc<AppState>,
    token: Option<String>,
    cmd_tx: mpsc::Sender<TelemetryCommand>,
    text: String,
    source_current: Arc<dyn Fn() -> bool + Send + Sync>,
) {
    // Each frame retains its origin across authentication/database waits.
    let frame_name = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value.get("cmd").and_then(|v| v.as_str()).map(str::to_owned));
    let phase_origin = match serde_json::from_str::<WsCommand>(&text) {
        Ok(cmd) => Some(crate::operator_phase::seal_waiting(&state_for_recv, cmd.cmd).await),
        Err(_) => None,
    };
    let safe_manual = phase_origin
        .as_ref()
        .and_then(|cmd| crate::operator_queue::safe_manual::Intent::capture(&state_for_recv, cmd));
    let mut recovery_origin = phase_origin.as_ref().and_then(|cmd| {
        crate::operator_queue::manual_origin::Origin::capture(&state_for_recv, cmd)
    });
    let fill_origin = (frame_name.as_deref() == Some("StartFill"))
        .then(|| crate::fill_recording::Captured::capture(&state_for_recv));
    let admission_generation = if frame_name.as_deref() == Some("Abort") {
        0
    } else {
        crate::gse::capture_operator_origin(&state_for_recv)
            .or_else(|| recovery_origin.map(|origin| origin.generation()))
            .unwrap_or(0)
    };
    let launch_revision = frame_name
        .as_deref()
        .and_then(|name| crate::board_abort::capture_launch_revision_named(&state_for_recv, name));
    let remote_launch_origin = frame_name
        .as_deref()
        .and_then(|name| crate::command_proxy::capture_rrls_launch_origin(&state_for_recv, name));
    let plumbing_source_ms =
        if crate::rrls::is_rrls() && frame_name.as_deref() == Some("RetractPlumbing") {
            state_for_recv.topology_router.get().and_then(|router| {
                crate::system_clock::required_control_network_utc_ms(router).ok()
            })
        } else {
            None
        };
    let plumbing_origin = serde_json::from_str::<WsCommand>(&text)
        .ok()
        .and_then(|command| {
            crate::actuator_plumbing::capture_motion_origin(&state_for_recv, &command.cmd)
        });
    #[cfg(test)]
    command_dispatch_tests::notify_ws_command_received(&state_for_recv);
    let principal = match state_for_recv
        .auth
        .authorize_token(
            &state_for_recv.auth_db,
            token.as_deref(),
            Permission::SendCommands,
        )
        .await
    {
        Ok(principal) => principal,
        Err(_) => {
            emit_notification_warning(
                &state_for_recv,
                "Command session expired or no longer has permission.",
            );
            return;
        }
    };
    if crate::rrls::is_rrls()
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(name) = value.get("cmd").and_then(|value| value.as_str())
        && !crate::command_proxy::rrls_runs_locally(name)
    {
        let response = crate::command_proxy::submit_with_origins(
            &state_for_recv,
            &principal,
            token.as_deref(),
            crate::command_proxy::Operation::Command(name.into()),
            if name == "RetractPlumbing" {
                plumbing_source_ms
            } else {
                None
            },
            remote_launch_origin,
        )
        .await;
        if !response.status().is_success() {
            emit_notification_warning(
                &state_for_recv,
                "Primary command request was not admitted; inspect RRLS control status.",
            );
        }
        return;
    }
    match serde_json::from_str::<WsCommand>(&text) {
        Ok(mut cmd) => {
            if let Some(original) = phase_origin {
                cmd.cmd = original;
            }
            if !principal.permissions.send_commands {
                emit_warning(
                    &state_for_recv,
                    format!(
                        "Rejected websocket command {:?}: authenticated session lacks send-command permission",
                        cmd.cmd
                    ),
                );
                return;
            }
            let cmd_name = command_name(&cmd.cmd);
            if !principal.allows_command_name(cmd_name) {
                emit_warning(
                    &state_for_recv,
                    format!(
                        "Rejected websocket command {:?}: session is not allowed to send {}",
                        cmd.cmd, cmd_name
                    ),
                );
                return;
            }
            if let Some(intent) = safe_manual {
                if !source_current() {
                    return;
                }
                let work = state_for_recv.clone();
                tokio::spawn(async move {
                    let (status, message) = crate::operator_queue::safe_manual::dispatch(
                        work.clone(),
                        &principal,
                        intent,
                        Some(source_current),
                    )
                    .await;
                    if !status.is_success() {
                        emit_notification_warning(&work, message);
                    }
                });
                return;
            }
            if matches!(cmd.cmd, TelemetryCommand::Abort) && !crate::rrls::is_rrls() {
                state_for_recv.manual_abort_intent.request();
                return;
            }
            if !crate::operator_phase::is_local(&cmd.cmd)
                && crate::board_abort::launch_command(command_name(&cmd.cmd))
            {
                if let Err(error) =
                    crate::board_abort::validate_launch_revision(&state_for_recv, launch_revision)
                {
                    emit_notification_warning(&state_for_recv, error);
                    return;
                }
                if let Some(message) = crate::board_abort::blocked_message(&state_for_recv) {
                    emit_notification_warning(&state_for_recv, message);
                    return;
                }
            }
            if let Some(message) = crate::proximity_lock::admission_refusal(
                &state_for_recv,
                &cmd.cmd,
                principal.username.as_deref(),
            ) {
                log::warn!("{message}");
                return;
            }
            // A supply open during a seeded FC hold needs the operator's
            // confirmation; closes are never gated.
            if let Some(reason) = crate::gse::overpressure::supply_open_refusal(
                &state_for_recv,
                &cmd.cmd,
                cmd.confirm.as_deref(),
            ) {
                emit_notification_warning(
                    &state_for_recv,
                    format!("{cmd_name} not sent: {reason}"),
                );
                return;
            }
            // The zero warning before a fill needs the operator's Continue.
            if let Some(reason) = crate::gse::fill_zero::start_refusal(
                &state_for_recv,
                &cmd.cmd,
                cmd.confirm.as_deref(),
            ) {
                emit_notification_warning(
                    &state_for_recv,
                    format!("{cmd_name} not sent: {reason}"),
                );
                return;
            }
            if !command_allowed_waiting_out_core(&state_for_recv, &cmd.cmd).await {
                emit_notification_warning(
                    &state_for_recv,
                    command_disabled_message(&state_for_recv, &cmd.cmd),
                );
                return;
            }
            if let Some(message) =
                crate::firmware_update::command_refusal(&state_for_recv, &cmd.cmd)
            {
                emit_notification_warning(&state_for_recv, message);
                return;
            }
            let launch_hold = match admit_launch_press(&state_for_recv, &cmd.cmd) {
                Ok(hold) => hold,
                Err(message) => {
                    emit_notification_warning(&state_for_recv, message);
                    return;
                }
            };
            let now_ms = software_command_clock_ms();
            let mut admission_rejection = None;
            match crate::gse::record_operator_command_with_recovery_origin_diagnostic(
                &state_for_recv,
                admission_generation,
                &cmd.cmd,
                now_ms,
                software_command_dedup_ms(),
                launch_revision,
                crate::gse::RecoveryAdmissionDiagnostic {
                    origin: &mut recovery_origin,
                    rejection: &mut admission_rejection,
                },
            ) {
                Err(message) => {
                    emit_notification_warning(&state_for_recv, message);
                    return;
                }
                Ok(crate::gse::OperatorCommandAdmission::Stale) => {
                    let message = admission_rejection
                        .unwrap_or(crate::operator_queue::manual_origin::Rejection::MissingOrigin)
                        .message();
                    log::warn!("Command {} was not admitted: {}", cmd_name, message);
                    emit_notification_warning(&state_for_recv, message);
                    return;
                }
                Ok(crate::gse::OperatorCommandAdmission::Duplicate) => {
                    let fill_retry = matches!(cmd.cmd, TelemetryCommand::StartFill)
                        && state_for_recv.fill_recording.ready_instance() == 0;
                    if !fill_retry {
                        gs_debug_println!("Ignored duplicate websocket command {:?}", cmd.cmd);
                        return;
                    }
                    if state_for_recv
                        .fill_recording
                        .preparation
                        .available_permits()
                        == 0
                    {
                        crate::fill_recording::notify_failure(
                            &state_for_recv,
                            &crate::fill_recording::Error::Busy,
                        );
                        return;
                    }
                }
                Ok(crate::gse::OperatorCommandAdmission::Fresh) => {}
            }
            if matches!(cmd.cmd, TelemetryCommand::ResetTClock) {
                let reset_state = state_for_recv.clone();
                // Do not stall this WebSocket's Abort/command receiver on disk or radio.
                tokio::spawn(async move {
                    let result = if crate::rrls::is_rrls() {
                        crate::launch_clock_sync::request_reset(&reset_state).await
                    } else {
                        let work = reset_state.clone();
                        match tokio::task::spawn_blocking(move || {
                            reset_primary_clock_for_origin(&work, admission_generation)
                        })
                        .await
                        {
                            Ok(Ok(())) => Ok(true),
                            Ok(Err((_, error))) => Err(error),
                            Err(error) => Err(error.into()),
                        }
                    };
                    match result {
                        Ok(true) => {
                            reset_state.add_notification("Primary T clock reset saved");
                        }
                        Ok(false) => {
                            reset_state.add_notification(
                                "Primary T clock reset pending; retained clock unchanged",
                            );
                        }
                        Err(error) => {
                            reset_state
                                .add_notification(format!("T clock reset not confirmed: {error}"));
                        }
                    }
                });
                return;
            }
            if matches!(cmd.cmd, TelemetryCommand::StartFill) {
                let weak = Arc::downgrade(&state_for_recv);
                let authority = crate::fill_recording::Authority::Session {
                    token: token.clone(),
                    actor: principal.username.clone(),
                    admission_current: Arc::new(move || {
                        if !source_current() {
                            return crate::gse::CurrentState::Invalid;
                        }
                        weak.upgrade()
                            .map_or(crate::gse::CurrentState::Invalid, |state| {
                                fill_admission_state(&state)
                            })
                    }),
                };
                let Some(captured) = fill_origin else {
                    return;
                };
                let origin = captured.bind(authority, Some(&principal));
                crate::fill_recording::spawn(state_for_recv.clone(), origin);
                return;
            }
            let received_cmd = cmd.cmd;
            // Past every admission gate: a confirmed supply open may now be
            // sent.
            crate::gse::overpressure::permit_confirmed_supply_open(
                &state_for_recv,
                &received_cmd,
                cmd.confirm.as_deref(),
            );
            eprintln!("Accepted websocket command: {:?}", received_cmd);
            gs_debug_println!(
                "\x1b[32mWebsocket command received: {:?}\x1b[0m",
                received_cmd
            );
            if let Err(e) = cmd_tx
                .send(TelemetryCommand::QueuedOperator {
                    launch_hold,
                    recovery_origin,
                    launch_revision,
                    plumbing_origin,
                    generation: admission_generation,
                    command: Box::new(received_cmd),
                })
                .await
            {
                emit_notification_warning(
                    &state_for_recv,
                    "Command worker unavailable; command was not queued",
                );
                eprintln!("Failed to forward WS command to cmd_tx: {e}");
                gs_debug_println!("Failed to forward WS command to cmd_tx: {e}");
            }
        }
        Err(e) => {
            eprintln!("Invalid WS command JSON {text:?}: {e}");
            gs_debug_println!("Invalid WS command JSON {text:?}: {e}");
        }
    }
}
