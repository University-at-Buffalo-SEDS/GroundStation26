//! The dedicated radio I/O threads and uplink-window draining.

use super::*;

pub(in crate::telemetry_task) fn spawn_dedicated_radio_io_threads(
    router: Arc<Router>,
    state: Arc<AppState>,
    mut comms_handle: CommsWorkerHandle,
) -> std::io::Result<Vec<thread::JoinHandle<()>>> {
    state.ignition_observer.register_connection(
        comms_handle.side_id,
        comms_handle.comms.lock().unwrap().connection_generation(),
    );
    let worker_name = comms_handle.name;
    let side_id = comms_handle.side_id;
    let comms = comms_handle.comms;
    let (incoming_tx, incoming_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let io_state = state.clone();

    let io_thread = thread::Builder::new()
        .name(format!("{}_radio_io", worker_name))
        .spawn(move || {
            let mut comms_shutdown_rx = io_state.shutdown_subscribe();
            let transport_observation = crate::ignition_pair::observer::SideWatcher::new(&io_state,side_id);
            let mut last_send_error_log_ms = 0;
            let mut suppressed_send_errors = 0;
            let mut last_recv_error_log_ms = 0;
            let mut suppressed_recv_errors = 0;
            let radio_follow_timeout = Duration::from_millis(radio_follow_timeout_ms());
            let radio_rx_idle_poll = Duration::from_millis(radio_rx_poll_idle_ms());
            let radio_rx_uplink_poll = Duration::from_millis(radio_rx_poll_uplink_ms());
            let radio_rx_downlink_poll = Duration::from_millis(radio_rx_poll_downlink_ms());
            let radio_rx_idle_packets = radio_rx_packets_idle();
            let radio_rx_uplink_packets = radio_rx_packets_uplink();
            let radio_rx_downlink_packets = radio_rx_packets_downlink();
            let radio_window_max_age = Duration::from_millis(radio_window_max_age_ms());
            let radio_tx_backlog_limit = radio_tx_backlog_limit();
            let radio_tx_window_packets = radio_tx_packets_per_window();
            let radio_uplink_window = Duration::from_millis(radio_uplink_window_ms());
            let radio_uplink_turnaround = Duration::from_millis(radio_uplink_turnaround_ms());
            let radio_uplink_tx_guard = Duration::from_millis(radio_uplink_tx_guard_ms());
            let radio_uplink_yield_grace = Duration::from_millis(radio_uplink_yield_grace_ms());
            let mut command_backlog: VecDeque<(u8, Vec<u8>)> = VecDeque::new();
            let mut telemetry_backlog: VecDeque<(u8, Vec<u8>)> = VecDeque::new();
            let mut last_window_update_at: Option<std::time::Instant> = None;
            let mut follow_window_opened_at: Option<std::time::Instant> = None;
            let mut follow_window_until: Option<std::time::Instant> = None;
            let mut follow_window_is_uplink = false;
            let mut follow_window_seq = 0u8;
            let mut follow_window_credit = radio_tx_window_packets;
            let mut follow_window_turnaround = radio_uplink_turnaround;
            let mut has_seen_window_update = false;
            let mut sent_in_current_uplink_window = 0usize;
            let mut sent_uplink_yield = false;
            let mut last_uplink_tx_at: Option<std::time::Instant> = None;
            let mut next_uplink_tx_at: Option<std::time::Instant> = None;
            let mut last_uplink_log_at: Option<std::time::Instant> = None;

            loop {
                match comms_shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                if !drain_radio_tx_queue(
                    &mut comms_handle.tx_rx,
                    worker_name,
                    &mut command_backlog,
                    &mut telemetry_backlog,
                    radio_tx_backlog_limit,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
) {
                    return;
                }

                let mut comms = comms.lock().expect("failed to get lock");
                let now = std::time::Instant::now();
                let follow_mode_active = last_window_update_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= radio_follow_timeout);
                let in_active_window =
                    has_seen_window_update && follow_mode_active && follow_window_until.is_some();
                let rx_poll_timeout = if follow_window_is_uplink {
                    radio_rx_uplink_poll
                } else if in_active_window {
                    radio_rx_downlink_poll
                } else {
                    radio_rx_idle_poll
                };
                let rx_packet_budget = if follow_window_is_uplink {
                    radio_rx_uplink_packets
                } else if in_active_window {
                    radio_rx_downlink_packets
                } else {
                    radio_rx_idle_packets
                };
                if follow_window_is_uplink && !command_backlog.is_empty() {
                    let _ = send_while_uplink_window_open(
                        comms.as_mut(),
                        worker_name,
                        &mut command_backlog,
                        &mut telemetry_backlog,
                        follow_window_credit,
                        radio_follow_timeout,
                        has_seen_window_update,
                        last_window_update_at,
                        follow_window_opened_at,
                        follow_window_turnaround,
                        radio_uplink_tx_guard,
                        &mut follow_window_until,
                        &mut follow_window_is_uplink,
                        &mut sent_in_current_uplink_window,
                        &mut last_uplink_tx_at,
                        &mut next_uplink_tx_at,
                        &mut last_send_error_log_ms,
                        &mut suppressed_send_errors,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
);
                }
                match comms.recv_serialized_packets_with_budget(
                    &mut |payload| {
                        let _ = incoming_tx.send(payload);
                    },
                    rx_poll_timeout,
                    rx_packet_budget,
                ) {
                    Ok(()) => {}
                    Err(e) => {
                        transport_observation.receive_error(&e);
                        if !handle_worker_recv_error(
                            &format!("{worker_name} radio io recv_serialized_packets failed"),
                            &format!("{e:?}"),
                            &mut last_recv_error_log_ms,
                            &mut suppressed_recv_errors,
                        ) {
                            break;
                        }
                    }
                }
                if !drain_radio_tx_queue(
                    &mut comms_handle.tx_rx,
                    worker_name,
                    &mut command_backlog,
                    &mut telemetry_backlog,
                    radio_tx_backlog_limit,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
) {
                    return;
                }
                while let Some(update) = comms.take_radio_window_update() {
                    if !drain_radio_tx_queue(
                        &mut comms_handle.tx_rx,
                        worker_name,
                        &mut command_backlog,
                        &mut telemetry_backlog,
                        radio_tx_backlog_limit,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
) {
                        return;
                    }
                    let now = std::time::Instant::now();
                    if now.saturating_duration_since(update.received_at) > radio_window_max_age {
                        if crate::radio_diagnostics_enabled() {
                            eprintln!(
                                "{worker_name}: radio scheduler dropped stale {:?} seq={} age_ms={}",
                                update.kind,
                                update.seq,
                                now.saturating_duration_since(update.received_at).as_millis()
                            );
                        }
                        continue;
                    }
                    let opened_at = update.received_at;
                    let deadline = opened_at
                        + if matches!(update.kind, RadioWindowKind::UplinkOpen) {
                            radio_follow_timeout.min(radio_uplink_window)
                        } else {
                            radio_follow_timeout
                        };
                    has_seen_window_update = true;
                    last_window_update_at = Some(opened_at);
                    follow_window_opened_at = Some(opened_at);
                    follow_window_until = Some(deadline);
                    follow_window_seq = update.seq;
                    follow_window_credit = update.credit.min(radio_tx_window_packets).max(1);
                    follow_window_turnaround =
                        radio_uplink_turnaround.max(Duration::from_millis(update.turnaround_ms));
                    sent_uplink_yield = false;
                    match update.kind {
                        RadioWindowKind::DownlinkOpen => {
                            // Window kinds are emitted from the RF-board perspective.
                            // RF-board downlink means the board is transmitting to GS.
                            follow_window_is_uplink = false;
                            sent_in_current_uplink_window = 0;
                            sent_uplink_yield = false;
                            last_uplink_tx_at = None;
                            next_uplink_tx_at = None;
                        }
                        RadioWindowKind::UplinkOpen => {
                            // RF-board uplink means GS may transmit to the board.
                            follow_window_is_uplink = true;
                            sent_in_current_uplink_window = 0;
                            last_uplink_tx_at = None;
                            next_uplink_tx_at = None;
                            let uplink_log_now = std::time::Instant::now();
                            let should_log = !(command_backlog.is_empty()
                                && telemetry_backlog.is_empty())
                                && last_uplink_log_at
                                    .map(|last| {
                                        uplink_log_now.saturating_duration_since(last)
                                            >= Duration::from_millis(500)
                                    })
                                    .unwrap_or(true);
                            if should_log {
                                log_radio_uplink_available(
                                    worker_name,
                                    update.credit,
                                    command_backlog.len() + telemetry_backlog.len(),
                                );
                                last_uplink_log_at = Some(uplink_log_now);
                            }
                            let _ = send_while_uplink_window_open(
                                comms.as_mut(),
                                worker_name,
                                &mut command_backlog,
                                &mut telemetry_backlog,
                                follow_window_credit,
                                radio_follow_timeout,
                                has_seen_window_update,
                                last_window_update_at,
                                follow_window_opened_at,
                                follow_window_turnaround,
                                radio_uplink_tx_guard,
                                &mut follow_window_until,
                                &mut follow_window_is_uplink,
                                &mut sent_in_current_uplink_window,
                                &mut last_uplink_tx_at,
                                &mut next_uplink_tx_at,
                                &mut last_send_error_log_ms,
                                &mut suppressed_send_errors,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
);
                        }
                    }
                }
                if !drain_radio_tx_queue(
                    &mut comms_handle.tx_rx,
                    worker_name,
                    &mut command_backlog,
                    &mut telemetry_backlog,
                    radio_tx_backlog_limit,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
) {
                    return;
                }
                let _ = send_while_uplink_window_open(
                    comms.as_mut(),
                    worker_name,
                    &mut command_backlog,
                    &mut telemetry_backlog,
                    follow_window_credit,
                    radio_follow_timeout,
                    has_seen_window_update,
                    last_window_update_at,
                    follow_window_opened_at,
                    follow_window_turnaround,
                    radio_uplink_tx_guard,
                    &mut follow_window_until,
                    &mut follow_window_is_uplink,
                    &mut sent_in_current_uplink_window,
                    &mut last_uplink_tx_at,
                    &mut next_uplink_tx_at,
                    &mut last_send_error_log_ms,
                    &mut suppressed_send_errors,

                    comms_handle.transport_activity.as_deref(),
                    comms_handle.tx_budget.as_deref(),
);
                let uplink_turnaround_elapsed = follow_window_opened_at
                    .map(|opened_at| {
                        std::time::Instant::now()
                            >= opened_at
                                .checked_add(follow_window_turnaround)
                                .unwrap_or(opened_at)
                    })
                    .unwrap_or(true);
                let uplink_yield_grace_elapsed =
                    if sent_in_current_uplink_window >= follow_window_credit {
                        true
                    } else {
                        last_uplink_tx_at
                            .or(follow_window_opened_at)
                            .map(|started_at| {
                                std::time::Instant::now()
                                    >= started_at
                                        .checked_add(radio_uplink_yield_grace)
                                        .unwrap_or(started_at)
                            })
                            .unwrap_or(true)
                    };
                let uplink_airtime_elapsed = next_uplink_tx_at
                    .map(|next_tx_at| std::time::Instant::now() >= next_tx_at)
                    .unwrap_or(true);
                if follow_window_is_uplink
                    && !sent_uplink_yield
                    && uplink_turnaround_elapsed
                    && uplink_yield_grace_elapsed
                    && uplink_airtime_elapsed
                    && (command_backlog.is_empty() && telemetry_backlog.is_empty()
                        || sent_in_current_uplink_window >= follow_window_credit)
                {
                    match comms.send_radio_scheduler_status(
                        follow_window_seq,
                        !(command_backlog.is_empty() && telemetry_backlog.is_empty()),
                    ) {
                        Ok(()) => {
                            sent_uplink_yield = true;
                            follow_window_is_uplink = false;
                            follow_window_until =
                                Some(std::time::Instant::now() + radio_follow_timeout);
                            sent_in_current_uplink_window = 0;
                            last_uplink_tx_at = None;
                            next_uplink_tx_at = None;
                        }
                        Err(e) => {
                            log_repeated_worker_error(
                                &format!("{worker_name} radio io scheduler yield failed"),
                                &e.to_string(),
                                &mut last_send_error_log_ms,
                                &mut suppressed_send_errors,
                            );
                        }
                    }
                }
                drop(comms);
            }
        })?;

    let ingress_state = state.clone();
    let ingress_thread = thread::Builder::new()
        .name(format!("{}_radio_ingress", worker_name))
        .spawn(move || {
            let mut shutdown_rx = ingress_state.shutdown_subscribe();
            let mut last_ingress_error_log_ms = 0;
            let mut suppressed_ingress_errors = 0;
            loop {
                match shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                let payload = match incoming_rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(payload) => payload,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // Frames the ingress queue refused as busy go now.
                        crate::comms::ingress_hold::pass_logged(&router, side_id);
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };

                let records = if sedsnet::wire_bundle::is_bundle(&payload) {
                    sedsnet::wire_bundle::unpack_bundle_frames(&payload).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let frames: Vec<&[u8]> = if records.is_empty() {
                    vec![&payload[..]]
                } else {
                    records.iter().map(Vec::as_slice).collect()
                };
                for frame in frames {
                    let Ok(pkt) = serialize::unpack_packet(frame) else {
                        continue;
                    };
                    let ingress_generation = crate::gse::automatic_generation(&ingress_state);
                    ingress_state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
                    ingress_state.mark_packet_received(get_current_timestamp_ms());
                    if pkt.data_type() == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER")
                    {
                        let mut rb = ingress_state.ring_buffer.lock().unwrap();
                        rb.push(crate::ring_buffer::ReceivedPacket::Telemetry {
                            packet: pkt,
                            ingress_generation,
                        });
                    }
                }

                // A busy or full ingress queue keeps the frame, in order, for
                // the next pass instead of dropping it.
                if let Err(err) =
                    crate::comms::ingress_hold::queue(&router, side_id, &payload, None)
                {
                    log_repeated_worker_error(
                        &format!("{worker_name} radio ingress queue failed"),
                        &format!("{err:?}"),
                        &mut last_ingress_error_log_ms,
                        &mut suppressed_ingress_errors,
                    );
                }
            }
        })?;

    Ok(vec![io_thread, ingress_thread])
}
pub(super) fn drain_radio_tx_queue(
    tx_rx: &mut mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
    worker_name: &str,
    command_backlog: &mut VecDeque<(u8, Vec<u8>)>,
    telemetry_backlog: &mut VecDeque<(u8, Vec<u8>)>,
    radio_tx_backlog_limit: usize,
    transport_activity: Option<&TransportTxActivity>,
    tx_budget: Option<&TxQueueBudget>,
) -> bool {
    loop {
        match tx_rx.try_recv() {
            Ok((priority, payload)) => {
                log_radio_command_event("radio TX backlog", worker_name, &payload);
                let repeats =
                    if worker_name == "rocket_comms" && is_flight_command_payload(&payload) {
                        radio_flight_command_repeats()
                    } else {
                        1
                    };
                let command = is_command_payload(&payload);
                // Preserve the accepted Vec identity through queue pop. Extra
                // legacy flight-command copies get their own conservative owner.
                for _ in 1..repeats {
                    let copy = payload.clone();
                    if let Some(activity) = transport_activity {
                        let _ = activity.try_enqueue_owned(true, copy, |owned| {
                            command_backlog.push_back((priority, owned));
                            Ok(())
                        });
                    } else {
                        command_backlog.push_back((priority, copy));
                    }
                }
                if command {
                    command_backlog.push_back((priority, payload));
                } else {
                    telemetry_backlog.push_back((priority, payload));
                }
                while telemetry_backlog.len() > radio_tx_backlog_limit {
                    if let Some((priority, payload)) = telemetry_backlog.pop_front() {
                        if let Some(budget) = tx_budget {
                            budget.complete(priority, &payload);
                        }
                        if let Some(activity) = transport_activity {
                            activity.complete_frame(&payload);
                        }
                    }
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => return true,
            Err(mpsc::error::TryRecvError::Disconnected) => return false,
        }
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "Independent mutable transport, queue and radio window accounting must retain ownership"
)]
pub(super) fn send_while_uplink_window_open(
    comms: &mut dyn CommsDevice,
    worker_name: &str,
    command_backlog: &mut VecDeque<(u8, Vec<u8>)>,
    telemetry_backlog: &mut VecDeque<(u8, Vec<u8>)>,
    max_packets_per_window: usize,
    radio_follow_timeout: Duration,
    has_seen_window_update: bool,
    last_window_update_at: Option<std::time::Instant>,
    follow_window_opened_at: Option<std::time::Instant>,
    uplink_turnaround: Duration,
    uplink_tx_guard: Duration,
    follow_window_until: &mut Option<std::time::Instant>,
    follow_window_is_uplink: &mut bool,
    sent_in_current_uplink_window: &mut usize,
    last_uplink_tx_at: &mut Option<std::time::Instant>,
    next_uplink_tx_at: &mut Option<std::time::Instant>,
    last_send_error_log_ms: &mut u64,
    suppressed_send_errors: &mut u64,
    transport_activity: Option<&TransportTxActivity>,
    tx_budget: Option<&TxQueueBudget>,
) -> bool {
    command_backlog.retain(|(priority, bytes)| {
        !discard_retired_write(tx_budget, transport_activity, *priority, bytes)
    });
    telemetry_backlog.retain(|(priority, bytes)| {
        !discard_retired_write(tx_budget, transport_activity, *priority, bytes)
    });
    let mut sent_any = false;
    loop {
        let now = std::time::Instant::now();
        let follow_mode_active = last_window_update_at
            .is_some_and(|t| now.saturating_duration_since(t) <= radio_follow_timeout);
        if !has_seen_window_update {
            break;
        }
        if !follow_mode_active {
            *follow_window_until = None;
            *follow_window_is_uplink = false;
            *sent_in_current_uplink_window = 0;
            break;
        }
        let Some(deadline) = *follow_window_until else {
            break;
        };
        if now >= deadline {
            if crate::radio_diagnostics_enabled()
                && *follow_window_is_uplink
                && *sent_in_current_uplink_window == 0
                && !(command_backlog.is_empty() && telemetry_backlog.is_empty())
            {
                eprintln!(
                    "{worker_name}: radio uplink window closed without TX queued_commands={}",
                    command_backlog.len() + telemetry_backlog.len()
                );
            }
            *follow_window_until = None;
            *follow_window_is_uplink = false;
            *sent_in_current_uplink_window = 0;
            break;
        }
        if !*follow_window_is_uplink
            || (command_backlog.is_empty() && telemetry_backlog.is_empty())
            || *sent_in_current_uplink_window >= max_packets_per_window
        {
            break;
        }
        let mut tx_start = now;
        if let Some(opened_at) = follow_window_opened_at {
            let earliest_tx_at = opened_at + uplink_turnaround;
            if earliest_tx_at > tx_start {
                tx_start = earliest_tx_at;
            }
        }
        if let Some(next_tx_at) = *next_uplink_tx_at
            && next_tx_at > tx_start
        {
            tx_start = next_tx_at;
        }
        if now < tx_start {
            break;
        }

        let sending_command = !command_backlog.is_empty();
        let Some((_, payload)) = (if sending_command {
            command_backlog.front()
        } else {
            telemetry_backlog.front()
        }) else {
            break;
        };
        let air_time = radio_air_time_for_payload(payload.len());
        let latest_finish = deadline.checked_sub(uplink_tx_guard).unwrap_or(deadline);
        if now.checked_add(air_time).unwrap_or(now) > latest_finish {
            break;
        }

        let Some((priority, payload)) = (if sending_command {
            command_backlog.pop_front()
        } else {
            telemetry_backlog.pop_front()
        }) else {
            break;
        };
        log_radio_packet_event("radio TX pop", worker_name, &payload);
        maybe_log_green_radio_command_send(worker_name, &payload);
        if discard_retired_write(tx_budget, transport_activity, priority, &payload) {
            continue;
        }
        match send_owned_write(comms, tx_budget, priority, &payload) {
            Ok(()) => {
                if let Some(budget) = tx_budget {
                    budget.complete(priority, &payload);
                }
                if let Some(activity) = transport_activity {
                    activity.complete_frame(&payload);
                }
                log_radio_command_event("radio TX sent", worker_name, &payload);
                *sent_in_current_uplink_window += 1;
                let sent_at = std::time::Instant::now();
                *last_uplink_tx_at = Some(sent_at);
                *next_uplink_tx_at = Some(sent_at.checked_add(air_time).unwrap_or(sent_at));
                sent_any = true;
                if *suppressed_send_errors > 0 {
                    eprintln!(
                        "{worker_name} radio io send_data recovered after suppressing {suppressed_send_errors} repeated errors"
                    );
                    *suppressed_send_errors = 0;
                    *last_send_error_log_ms = 0;
                }
            }
            Err(e) => {
                log_radio_packet_event("radio TX send_data failed for", worker_name, &payload);
                if sending_command {
                    command_backlog.push_front((priority, payload));
                } else {
                    telemetry_backlog.push_front((priority, payload));
                }
                log_repeated_worker_error(
                    &format!("{worker_name} radio io send_data failed"),
                    &e.to_string(),
                    last_send_error_log_ms,
                    suppressed_send_errors,
                );
                break;
            }
        }
    }
    sent_any
}
