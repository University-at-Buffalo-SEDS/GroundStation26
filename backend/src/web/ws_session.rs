//! The per-connection WebSocket session loop.

use super::*;

async fn next_session_hint(
    subscription: &mut Option<tokio::sync::watch::Receiver<()>>,
) -> Option<String> {
    let Some(receiver) = subscription else {
        return std::future::pending().await;
    };
    receiver.changed().await.ok()?;
    serde_json::to_string(&WsOutMsg::SessionChanged).ok()
}

#[cfg(test)]
#[path = "session_hint_tests.rs"]
mod session_hint_tests;

pub(super) async fn handle_ws(
    socket: WebSocket,
    state: Arc<AppState>,
    token: Option<String>,
    principal: crate::auth::AuthPrincipal,
    connection: crate::control_ingress::Lease,
) {
    // Subscribe to all three broadcast channels
    let mut telemetry_rx = state.ws_tx.subscribe();
    let mut warnings_rx = state.warnings_tx.subscribe();
    let mut errors_rx = state.errors_tx.subscribe();
    let mut board_abort_rx = state.board_abort_tx.subscribe();
    let mut state_rx = state.state_tx.subscribe();
    let mut launch_clock_rx = state.launch_clock_tx.subscribe();
    let mut board_status_rx = state.board_status_tx.subscribe();
    let mut notifications_rx = state.notifications_tx.subscribe();
    let mut messages_rx = state.messages_tx.subscribe();
    let mut action_policy_rx = state.action_policy_tx.subscribe();
    let mut fill_targets_rx = state.fill_targets_tx.subscribe();
    let mut recording_status_rx = state.recording_status_tx.subscribe();
    let mut dashboard_reset_rx = state.dashboard_reset_tx.subscribe();
    let mut alert_ack_rx = state.alert_ack_tx.subscribe();
    let mut disconnection_notes_rx = state.disconnection_notes_tx.subscribe();
    let mut alert_reviews_rx = state.alert_reviews_tx.subscribe();
    let mut session_changes = state.auth.subscribe_session_changes(&principal);
    let mut alert_conditions_rx = state.alert_conditions.tx.subscribe();
    let mut mission_phase_rx = crate::mission_phase::subscribe();
    let mut flight_maxima_rx = crate::flight_maxima::subscribe();
    let mut fc_estimator_rx = state.fc_estimator.subscribe();
    let mut igt_rx = state.igt.subscribe();
    let mut proximity_rx = state.proximity.subscribe();
    let mut station_mode_rx = crate::runtime_mode::subscribe();
    station_mode_rx.borrow_and_update();

    let cmd_tx = state.cmd_tx.clone();
    let state_for_send = state.clone();
    let state_for_recv = state.clone();
    let (mut socket_sender, mut receiver) = socket.split();
    let ws_out_queue_cap: usize = std::env::var("GS_WS_OUT_QUEUE_CAP")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(512)
        .clamp(32, 8192);
    let (ws_out_tx, mut ws_out_rx) = mpsc::channel::<String>(ws_out_queue_cap);

    let live_telemetry = Arc::new(LatestWsTelemetry::default());
    let live_telemetry_writer = live_telemetry.clone();
    // One live display slot plus the ordered control queue. Bound a stalled
    // socket write so reconnect can reseed rather than replay an old backlog.
    let mut write_task = tokio::spawn(async move {
        while let Some(text) = next_ws_output(&mut ws_out_rx, &live_telemetry_writer).await {
            if !matches!(
                tokio::time::timeout(
                    WS_WRITE_TIMEOUT,
                    socket_sender.send(Message::Text(Utf8Bytes::from(text)))
                )
                .await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
    });

    // Task: collect, batch, and enqueue outbound messages.
    let send_task = async move {
        // Pushed status routes: the snapshot (this session's capability and
        // every body it may read) goes first, then changes as they happen.
        let resource_hub = state_for_send.resource_push.clone();
        let (resource_snapshot, mut resources) =
            resource_hub.connect(&state_for_send, &principal).await;
        if ws_out_tx.send(resource_snapshot).await.is_err() {
            return;
        }
        let notification_history = state_for_send.notifications_snapshot();
        let mut last_notification_id = notification_history.iter().map(|n| n.id).max().unwrap_or(0);
        let initial_notifications =
            serde_json::to_string(&WsOutMsg::Notifications(notification_history))
                .unwrap_or_default();
        if ws_out_tx.send(initial_notifications).await.is_err() {
            return;
        }
        let initial_messages =
            serde_json::to_string(&WsOutMsg::Messages(state_for_send.messages_snapshot()))
                .unwrap_or_default();
        if ws_out_tx.send(initial_messages).await.is_err() {
            return;
        }
        crate::sequences::refresh_action_policy_now(&state_for_send);
        let initial_action_policy = serde_json::to_string(&WsOutMsg::ActionPolicy(
            state_for_send.action_policy_snapshot(),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_action_policy).await.is_err() {
            return;
        }
        let initial_flight_state =
            serde_json::to_string(&WsOutMsg::FlightState(FlightStateWire::new(
                state_for_send.local_flight_state_snapshot(),
                &state_for_send,
            )))
            .unwrap_or_default();
        if ws_out_tx.send(initial_flight_state).await.is_err() {
            return;
        }
        let initial_estimator = state_for_send
            .fc_estimator
            .status(std::time::Instant::now());
        fc_estimator_rx.borrow_and_update();
        if ws_out_tx
            .send(
                serde_json::to_string(&WsOutMsg::FcEstimator(initial_estimator))
                    .unwrap_or_default(),
            )
            .await
            .is_err()
        {
            return;
        }
        igt_rx.borrow_and_update();
        // Sent at connect in every mode (the image notice and the Launch
        // latch matter in normal and test fire too), and on every change.
        if ws_out_tx
            .send(
                serde_json::to_string(&WsOutMsg::IgtStatus(state_for_send.igt.status()))
                    .unwrap_or_default(),
            )
            .await
            .is_err()
        {
            return;
        }
        proximity_rx.borrow_and_update();
        if ws_out_tx
            .send(
                serde_json::to_string(&WsOutMsg::ProximityLock(crate::proximity_lock::status(
                    &state_for_send,
                )))
                .unwrap_or_default(),
            )
            .await
            .is_err()
        {
            return;
        }
        let initial_maxima = flight_maxima_rx.borrow_and_update().clone();
        if ws_out_tx
            .send(
                serde_json::to_string(&WsOutMsg::FlightMaxima(initial_maxima)).unwrap_or_default(),
            )
            .await
            .is_err()
        {
            return;
        }
        let initial_phase = mission_phase_rx.borrow_and_update().clone();
        if ws_out_tx
            .send(serde_json::to_string(&WsOutMsg::MissionPhase(initial_phase)).unwrap_or_default())
            .await
            .is_err()
        {
            return;
        }
        let initial_fill_targets = serde_json::to_string(&WsOutMsg::FillTargets(
            state_for_send.fill_targets_snapshot(),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_fill_targets).await.is_err() {
            return;
        }
        let model_clock_enabled = crate::telemetry_task::procedure_clock::now()
            .model_monotonic_ms()
            .is_some();
        let mut model_clock_samples =
            crate::telemetry_task::procedure_clock::HeldSamples::default();
        let initial_clock = state_for_send.launch_clock_presentation_snapshot();
        model_clock_samples.remember(&initial_clock);
        let initial_launch_clock =
            serde_json::to_string(&WsOutMsg::LaunchClock(initial_clock)).unwrap_or_default();
        if ws_out_tx.send(initial_launch_clock).await.is_err() {
            return;
        }
        let initial_board_status = serde_json::to_string(&WsOutMsg::BoardStatus(
            state_for_send.board_status_snapshot(crate::telemetry_task::get_current_timestamp_ms()),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_board_status).await.is_err() {
            return;
        }
        let initial_recording_status = serde_json::to_string(&WsOutMsg::RecordingStatus(
            state_for_send.recording_status_snapshot(),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_recording_status).await.is_err() {
            return;
        }
        let initial_board_abort = serde_json::to_string(&WsOutMsg::BoardAbort(
            crate::board_abort::snapshot_for_state(&state_for_send),
        ))
        .unwrap();
        if ws_out_tx.send(initial_board_abort).await.is_err() {
            return;
        }
        if ws_out_tx
            .send(
                serde_json::to_string(&WsOutMsg::AlertConditions(
                    state_for_send.alert_conditions.display_snapshot(),
                ))
                .unwrap(),
            )
            .await
            .is_err()
        {
            return;
        }
        let initial_alert_ack_state = serde_json::to_string(&WsOutMsg::AlertAckState(
            state_for_send.alert_ack_state_snapshot(),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_alert_ack_state).await.is_err() {
            return;
        }
        let initial_network_topology = serde_json::to_string(&WsOutMsg::NetworkTopology(
            state_for_send
                .network_topology_snapshot(crate::telemetry_task::get_current_timestamp_ms()),
        ))
        .unwrap_or_default();
        if ws_out_tx.send(initial_network_topology).await.is_err() {
            return;
        }
        let initial_network_time = serde_json::to_string(&WsOutMsg::NetworkTime(NetworkTimeMsg {
            timestamp_ms: crate::telemetry_task::displayed_network_utc_ms(),
        }))
        .unwrap_or_default();
        if ws_out_tx.send(initial_network_time).await.is_err() {
            return;
        }

        let adaptive_rate = std::env::var("GS_WS_ADAPTIVE_RATE").ok().as_deref() != Some("0");
        let mut last_chart_calibration = String::new();
        let mut network_time_tick = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut model_clock_tick = tokio::time::interval(std::time::Duration::from_millis(250));
        model_clock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let telemetry_flush_ms: u64 = std::env::var("GS_WS_TELEMETRY_FLUSH_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(20)
            .clamp(5, 1000);
        let max_telemetry_per_flush_cap: usize = std::env::var("GS_WS_MAX_TELEMETRY_PER_FLUSH")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(256)
            .clamp(8, 2048);
        let min_telemetry_per_flush: usize = std::env::var("GS_WS_MIN_TELEMETRY_PER_FLUSH")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(1, max_telemetry_per_flush_cap);
        let telemetry_pending_cap: usize = std::env::var("GS_WS_PENDING_CAP")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(16_384)
            .clamp(256, 262_144);
        let mut dynamic_max_per_flush = ((max_telemetry_per_flush_cap * 3) / 4)
            .clamp(min_telemetry_per_flush, max_telemetry_per_flush_cap);
        let mut telemetry_pending: VecDeque<TelemetryRow> = VecDeque::new();
        let mut telemetry_flush =
            tokio::time::interval(std::time::Duration::from_millis(telemetry_flush_ms));
        let ws_diagnostics = crate::ws_diagnostics_enabled();
        let mut last_ws_diag_log = Instant::now();
        let ws_diag_interval = StdDuration::from_secs(2);

        loop {
            tokio::select! {

                texts = resources.recv() => {
                    let Some(texts) = texts else { break };
                    for text in texts {
                        if ws_out_tx.send(text.to_string()).await.is_err() {
                            return;
                        }
                    }
                }

                recv = warnings_rx.recv() => {
                    match recv {
                        Ok(warn) => {
                            let msg = WsOutMsg::Warning(warn);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = board_abort_rx.recv() => {
                    if let Ok(snapshot)=recv
                        && let Ok(msg)=serde_json::to_string(&WsOutMsg::BoardAbort(snapshot))
                            && ws_out_tx.send(msg).await.is_err(){break;}
                }
                recv = errors_rx.recv() => {
                    match recv {
                        Ok(err) => {
                            let msg = WsOutMsg::Error(err);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = dashboard_reset_rx.recv() => {
                    match recv {
                        Ok(()) => {
                            let msg = WsOutMsg::DashboardReset;
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                changed = flight_maxima_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let maxima = flight_maxima_rx.borrow_and_update().clone();
                    let text = serde_json::to_string(&WsOutMsg::FlightMaxima(maxima)).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }
                changed = fc_estimator_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let status = fc_estimator_rx.borrow_and_update().clone();
                    let text = serde_json::to_string(&WsOutMsg::FcEstimator(status)).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }
                changed = igt_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let status = igt_rx.borrow_and_update().clone();
                    let text = serde_json::to_string(&WsOutMsg::IgtStatus(status)).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }
                changed = proximity_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let status = proximity_rx.borrow_and_update().clone();
                    let text = serde_json::to_string(&WsOutMsg::ProximityLock(status)).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }
                changed = mission_phase_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let phase = mission_phase_rx.borrow_and_update().clone();
                    let text = serde_json::to_string(&WsOutMsg::MissionPhase(phase)).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }
                recv=alert_conditions_rx.recv()=>{
                    let snapshot=match recv {Ok(snapshot)=>snapshot,Err(tokio::sync::broadcast::error::RecvError::Lagged(_))=>state_for_send.alert_conditions.display_snapshot(),Err(tokio::sync::broadcast::error::RecvError::Closed)=>break};
                    if ws_out_tx.send(serde_json::to_string(&WsOutMsg::AlertConditions(snapshot)).unwrap()).await.is_err(){break;}
                }
                hint = next_session_hint(&mut session_changes) => {
                    let Some(text) = hint else { break; };
                    if ws_out_tx.send(text).await.is_err() { break; }
                }
                notification = disconnection_notes_rx.recv() => {
                    if matches!(notification, Err(tokio::sync::broadcast::error::RecvError::Closed)) { break; }
                    let message = serde_json::to_string(&WsOutMsg::DisconnectionNotesChanged).unwrap_or_default();
                    if ws_out_tx.send(message).await.is_err() { break; }
                }
                notification = alert_reviews_rx.recv() => {
                    if matches!(notification, Err(tokio::sync::broadcast::error::RecvError::Closed)) { break; }
                    let message = serde_json::to_string(&WsOutMsg::AlertReviewsChanged).unwrap_or_default();
                    if ws_out_tx.send(message).await.is_err() { break; }
                }
                recv = alert_ack_rx.recv() => {
                    match recv {
                        Ok(ack) => {
                            let msg = WsOutMsg::AlertAckState(ack);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = WsOutMsg::AlertAckState(state_for_send.alert_ack_state_snapshot());
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = state_rx.recv() => {
                    match recv {
                        Ok(fs) => {
                            let msg = WsOutMsg::FlightState(FlightStateWire::new(fs.state, &state_for_send));
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = WsOutMsg::FlightState(FlightStateWire::new(
                                state_for_send.local_flight_state_snapshot(),
                                &state_for_send,
                            ));
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = launch_clock_rx.recv() => {
                    match recv {
                        Ok(clock) => {
                            let clock = if model_clock_enabled {
                                state_for_send.launch_clock_presentation_snapshot()
                            } else {
                                crate::telemetry_task::procedure_clock::with_countdown_length(clock)
                            };
                            model_clock_samples.remember(&clock);
                            let msg = WsOutMsg::LaunchClock(clock);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let clock=state_for_send.launch_clock_presentation_snapshot();
                            model_clock_samples.remember(&clock);
                            let msg = WsOutMsg::LaunchClock(clock);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = board_status_rx.recv() => {
                    match recv {
                        Ok(status) => {
                            let msg = WsOutMsg::BoardStatus(status);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                            let topology = WsOutMsg::NetworkTopology(
                                state_for_send.network_topology_snapshot(
                                    crate::telemetry_task::get_current_timestamp_ms(),
                                ),
                            );
                            let text = serde_json::to_string(&topology).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let now_ms = crate::telemetry_task::get_current_timestamp_ms();
                            let msg = WsOutMsg::BoardStatus(state_for_send.board_status_snapshot(now_ms));
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                            let topology = WsOutMsg::NetworkTopology(
                                state_for_send.network_topology_snapshot(now_ms),
                            );
                            let text = serde_json::to_string(&topology).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = notifications_rx.recv() => {
                    match recv {
                        Ok(snapshot) => {
                            // A snapshot is history, never a popup. Announce only
                            // events observed live after this connection began.
                            for event in new_notification_events(&snapshot, &mut last_notification_id) {
                                let text = serde_json::to_string(&WsOutMsg::Notification(event)).unwrap_or_default();
                                if ws_out_tx.send(text).await.is_err() { return; }
                            }
                            let msg = WsOutMsg::Notifications(snapshot);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let snapshot = state_for_send.notifications_snapshot();
                            // Events missed by a slow client belong only in its
                            // Notification Center, not a burst of stale popups.
                            last_notification_id = snapshot.iter().map(|n| n.id).max().unwrap_or(last_notification_id);
                            let msg = WsOutMsg::Notifications(snapshot);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = messages_rx.recv() => {
                    match recv {
                        Ok(snapshot) => {
                            let msg = WsOutMsg::Messages(snapshot);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = WsOutMsg::Messages(state_for_send.messages_snapshot());
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                changed = station_mode_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    station_mode_rx.borrow_and_update();
                    if let Some(change) = crate::station_mode_switch::last_change() {
                        let text = serde_json::to_string(&WsOutMsg::StationModeChanged(change)).unwrap_or_default();
                        if ws_out_tx.send(text).await.is_err() {
                            break;
                        }
                    }
                    let msg = WsOutMsg::ActionPolicy(state_for_send.action_policy_snapshot());
                    let text = serde_json::to_string(&msg).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                }

                recv = action_policy_rx.recv() => {
                    match recv {
                        Ok(policy) => {
                            let msg = WsOutMsg::ActionPolicy(policy);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            crate::sequences::refresh_action_policy_now(&state_for_send);
                            let msg = WsOutMsg::ActionPolicy(state_for_send.action_policy_snapshot());
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = fill_targets_rx.recv() => {
                    match recv {
                        Ok(targets) => {
                            let msg = WsOutMsg::FillTargets(targets);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = WsOutMsg::FillTargets(state_for_send.fill_targets_snapshot());
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                recv = recording_status_rx.recv() => {
                    match recv {
                        Ok(status) => {
                            let msg = WsOutMsg::RecordingStatus(status);
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let msg = WsOutMsg::RecordingStatus(
                                state_for_send.recording_status_snapshot(),
                            );
                            let text = serde_json::to_string(&msg).unwrap_or_default();
                            if ws_out_tx.send(text).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                _ = model_clock_tick.tick(), if model_clock_enabled => {
                    // UI-only250ms polling, deduplicated while paused. Never call
                    // set_launch_clock or the SEDSnet/DAQ publisher from here.
                    if let Some(clock)=model_clock_samples.changed(state_for_send.launch_clock_presentation_snapshot()) {
                        let text=serde_json::to_string(&WsOutMsg::LaunchClock(clock)).unwrap_or_default();
                        if ws_out_tx.send(text).await.is_err() { break; }
                    }
                }

                _ = network_time_tick.tick() => {
                    let calibration = serde_json::to_string(&*state_for_send.loadcell_calibration.lock().unwrap()).unwrap_or_default();
                    if calibration != last_chart_calibration {
                        last_chart_calibration = calibration;
                        telemetry_pending.clear();
                        let msg = serde_json::to_string(&WsOutMsg::CalibrationChanged).unwrap_or_default();
                        if ws_out_tx.send(msg).await.is_err() { break; }
                    }
                    let msg = WsOutMsg::NetworkTime(NetworkTimeMsg {
                        timestamp_ms: crate::telemetry_task::displayed_network_utc_ms(),
                    });
                    let text = serde_json::to_string(&msg).unwrap_or_default();
                    if ws_out_tx.send(text).await.is_err() {
                        break;
                    }
                    // Keep traffic rates current even when every router side is idle.
                    let topology = WsOutMsg::NetworkTopology(state_for_send.network_topology_snapshot(
                        crate::telemetry_task::get_current_timestamp_ms(),
                    ));
                    if ws_out_tx.send(serde_json::to_string(&topology).unwrap_or_default()).await.is_err() {
                        break;
                    }
                }

                recv = telemetry_rx.recv() => {
                    match recv {
                        Ok(pkt) => {
                            telemetry_pending.push_back(pkt);
                            while telemetry_pending.len() > telemetry_pending_cap {
                                telemetry_pending.pop_front();
                            }
                            if ws_diagnostics && last_ws_diag_log.elapsed() >= ws_diag_interval {
                                eprintln!(
                                    "ws telemetry enqueue: pending={} dynamic_max_per_flush={} out_queue_cap={}",
                                    telemetry_pending.len(),
                                    dynamic_max_per_flush,
                                    ws_out_queue_cap,
                                );
                                last_ws_diag_log = Instant::now();
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if ws_diagnostics {
                                eprintln!(
                                    "ws telemetry broadcast lagged; pending_before_reseed={}",
                                    telemetry_pending.len()
                                );
                            }
                            let mut snapshot = state_for_send.recent_telemetry_snapshot();
                            let snapshot_cap =
                                telemetry_pending_cap.min(max_telemetry_per_flush_cap.saturating_mul(4));
                            if snapshot.len() > snapshot_cap {
                                let drop_n = snapshot.len() - snapshot_cap;
                                snapshot.drain(0..drop_n);
                            }
                            snapshot.sort_by_key(|row| row.timestamp_ms);
                            telemetry_pending = snapshot.into_iter().collect();
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }

                _ = telemetry_flush.tick() => {
                    if telemetry_pending.is_empty() {
                        continue;
                    }

                    let pending_before = telemetry_pending.len();

                    let max_this_flush = if adaptive_rate {
                        dynamic_max_per_flush
                    } else {
                        max_telemetry_per_flush_cap
                    };
                    if telemetry_pending.len() > max_this_flush {
                        let drop_n = telemetry_pending.len() - max_this_flush;
                        telemetry_pending.drain(0..drop_n);
                    }
                    let mut rows: Vec<TelemetryRow> = telemetry_pending.drain(..).collect();
                    rows.sort_by_key(|r| r.timestamp_ms);
                    let row_count = rows.len();

                    if ws_diagnostics && last_ws_diag_log.elapsed() >= ws_diag_interval {
                        eprintln!(
                            "ws telemetry flush: rows={} pending_before={} dynamic_max_per_flush={}",
                            row_count,
                            pending_before,
                            dynamic_max_per_flush,
                        );
                        last_ws_diag_log = Instant::now();
                    }
                    let queue_was_full = live_telemetry.publish(rows);
                    if ws_diagnostics && queue_was_full {
                        eprintln!(
                            "ws telemetry coalesced unsent display batch: rows={}",
                            row_count
                        );
                    }

                    if adaptive_rate {
                        let congested = queue_was_full && pending_before >= max_this_flush;
                        if congested {
                            dynamic_max_per_flush = (dynamic_max_per_flush / 2).max(min_telemetry_per_flush);
                        } else if pending_before >= max_this_flush.saturating_sub(1)
                        {
                            dynamic_max_per_flush = (dynamic_max_per_flush + 8).min(max_telemetry_per_flush_cap);
                        }
                    }
                }
            }
        }
    };

    // Session close is observed only between frames. An authenticated/manual
    // frame already running is allowed to finish and retains its own receipt.
    let mut registry_closing = state.control_ingress.subscribe();
    let (session_close, mut session_closing) = tokio::sync::watch::channel(false);
    let receive_registry = state.control_ingress.clone();
    let mut recv_task = tokio::spawn(async move {
        // Frames are handled in order, except an Abort: the frame before it may
        // be waiting for a disk.
        let (queue, mut queued) = mpsc::channel::<QueuedFrame>(WS_FRAME_QUEUE);
        let handle: FrameHandler = {
            let (state, source) = (state_for_recv.clone(), session_closing.clone());
            Arc::new(move |text| {
                let source = source.clone();
                Box::pin(handle_ws_control_text_with_source(
                    state.clone(),
                    token.clone(),
                    cmd_tx.clone(),
                    text,
                    Arc::new(move || !*source.borrow()),
                ))
            })
        };
        let ordered = {
            let (state, handle) = (state_for_recv.clone(), handle.clone());
            let (registry, session) = (registry_closing.clone(), session_closing.clone());
            tokio::spawn(async move {
                while let Some(QueuedFrame {
                    lease,
                    text,
                    abort_epoch,
                }) = queued.recv().await
                {
                    // Not begun before the session or the station closed.
                    if *registry.borrow()
                        || *session.borrow()
                        || overtaken_by_abort(&state, &text, abort_epoch)
                    {
                        lease.finish();
                        continue;
                    }
                    lease.run(handle(text)).await;
                }
            })
        };
        let mut aborts = tokio::task::JoinSet::new();
        loop {
            if *registry_closing.borrow() || *session_closing.borrow() {
                break;
            }
            let message = tokio::select! {biased;
                _=registry_closing.changed()=>break,
                _=session_closing.changed()=>break,
                message=receiver.next()=>message,
            };
            let Some(Ok(message)) = message else {
                break;
            };
            if let Message::Text(text) = message {
                let Some(lease) = receive_registry.handler() else {
                    break;
                };
                let text = text.to_string();
                if ws_command_name(&text).as_deref() == Some("Abort") {
                    let handle = handle.clone();
                    aborts.spawn(async move { lease.run(handle(text)).await });
                    continue;
                }
                let abort_epoch = state_for_recv.manual_abort_intent.epoch();
                if let Err(refused) = queue.try_send(QueuedFrame {
                    lease,
                    text,
                    abort_epoch,
                }) {
                    refused.into_inner().lease.finish();
                    emit_notification_warning(
                        &state_for_recv,
                        "Command not handled: earlier commands are still waiting.",
                    );
                }
            }
        }
        drop(queue);
        while let Some(abort) = aborts.join_next().await {
            abort.expect("an Abort frame's handler failed");
        }
        ordered.await.expect("a frame's handler failed");
    });
    let received = tokio::select! {
        _=send_task=>false,
        result=&mut recv_task=>{if result.is_err(){write_task.abort();let _=write_task.await;return;}true},
        _=&mut write_task=>false,
    };
    session_close.send_replace(true);
    let healthy = received || recv_task.await.is_ok();
    write_task.abort();
    // The writer emits no controls but must not outlive the terminal session.
    // Join only if it was not already consumed by select.
    if !write_task.is_finished() {
        let _ = write_task.await;
    }
    if healthy {
        connection.finish();
    }
}
