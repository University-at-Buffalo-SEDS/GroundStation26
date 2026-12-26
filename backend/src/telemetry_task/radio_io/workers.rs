//! Spawning the comms worker threads.

use super::*;

pub(in crate::telemetry_task) fn spawn_comms_worker_threads(
    router: Arc<Router>,
    state: Arc<AppState>,
    mut comms_handle: CommsWorkerHandle,
) -> std::io::Result<Vec<thread::JoinHandle<()>>> {
    state.ignition_observer.register_connection(
        comms_handle.side_id,
        comms_handle.comms.lock().unwrap().connection_generation(),
    );
    if comms_handle.dedicated_radio_io {
        return spawn_dedicated_radio_io_threads(router, state, comms_handle);
    }
    if comms_handle.legacy_single_worker {
        return spawn_legacy_comms_worker_thread(router, state, comms_handle);
    }
    if comms_handle.prioritize_rx {
        return spawn_rx_priority_comms_worker_thread(router, state, comms_handle);
    }

    let worker_name = comms_handle.name;
    let side_id = comms_handle.side_id;
    let comms = comms_handle.comms;
    let tx_worker_state = state.clone();
    // UART reads can wait for incoming bytes while a write drains a long
    // frame. Independent handles keep either direction from holding up the
    // other; I2C and other shared-bus transports retain their single lock.
    let tx_worker_comms = if let Some(writer) = comms_handle.tx_comms.clone() {
        writer
    } else {
        let writer = comms.lock().expect("failed to get lock").try_clone_tx()?;
        writer
            .map(|writer| Arc::new(Mutex::new(writer)))
            .unwrap_or_else(|| comms.clone())
    };
    let tx_worker_router = router.clone();
    let tx_worker = thread::Builder::new()
        .name(format!("{}_comms_tx", worker_name))
        .spawn(move || {
            if worker_name == "rocket_comms" {
                // No modem turn scheduling: this only bounds bytes offloaded
                // at UART speed into a slower finite-capacity radio modem.
                tx_worker_comms.lock().unwrap().enable_radio_capacity_control();
            }
            let mut comms_shutdown_rx = tx_worker_state.shutdown_subscribe();
            let transport_observation = crate::ignition_pair::observer::SideWatcher::new(&tx_worker_state,side_id);
            let mut last_send_error_log_ms = 0;
            let mut suppressed_send_errors = 0;
            let mut next_tx_allowed_at = TxDeadline::now();
            // Pico-Fi and radio sides both use stateful SDT dictionaries.
            // Preserve their relative order on every generic packed link.
            let mut backlog = WireBacklog::new(true);
            let mut ordinary_balance = OrdinaryServiceBalance::default();
            // Last radio write that carried the station HEARTBEAT.
            let mut radio_heartbeat_written: Option<TxDeadline> = None;
            // Station clock (simulation_clock_ms in a sim), as the backlog's own deadlines.
            let mut last_owed_settings_turn: Option<TxDeadline> = None;
            let mut failed_writes=retained_write_retries::Retained::default();
            let mut peer_watch = PeerLinkWatch::default();
            // Checked once: a transport without a presence signal never pays
            // for the gate below.
            let reports_presence = tx_worker_comms
                .lock()
                .expect("failed to get lock")
                .peer_connected()
                .is_some();
            let mut peer_was_away = false;
            let mut away_drops = AwayDrops::default();
            loop {
                match comms_shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                if !next_tx_allowed_at.ready() {
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }

                // Absent peer (Pico-Fi umbilical unplugged): no write attempts.
                // Every queued frame moves into the backlog, as the old retry
                // loop did, so the first writes after the return follow the
                // same priority order as before (checked every millisecond).
                // While away, the commands among the frames moved are
                // dropped (away_drops; ABORT and the others are kept).
                if reports_presence {
                    let present = peer_watch.allows_write(
                        worker_name,
                        &**tx_worker_comms.lock().expect("failed to get lock"),
                        &transport_observation,
                    );
                    if !present && !peer_was_away {
                        // First pass of an absence: commands moved while the
                        // peer was there but not yet written.
                        backlog.drop_queued_commands(
                            comms_handle.tx_budget.as_deref(),
                            comms_handle.transport_activity.as_deref(),
                            &mut away_drops,
                        );
                    }
                    if !present || peer_was_away {
                        // Away, or the first pass back: drain the whole channel.
                        let still_away = || {
                            !present
                                && tx_worker_comms
                                    .lock()
                                    .expect("failed to get lock")
                                    .peer_connected()
                                    != Some(true)
                        };
                        if !backlog.move_queue_while_away(
                            &mut comms_handle.tx_rx,
                            still_away,
                            comms_handle.tx_budget.as_deref(),
                            comms_handle.transport_activity.as_deref(),
                            &mut away_drops,
                        ) {
                            return;
                        }
                        away_drops.report(worker_name, &tx_worker_state, present);
                        if present {
                            // Back: the held operator ABORTs go out now.
                            tx_worker_state.abort_resend.note_held_aborts_written(
                                side_id,
                                backlog.held_operator_aborts(),
                            );
                        }
                    }
                    peer_was_away = !present;
                    if !present {
                        thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
                        continue;
                    }
                }

                let mut sent_any = false;
                for _ in 0..GENERAL_COMMS_TX_BURST {
                    // Pick up newly queued commands before every frame, not
                    // after transmitting an entire burst of large schemas.
                    // Bound draining so a busy producer cannot starve writes.
                    let mut drain_remaining = 256;
                    if !backlog.refill(&mut comms_handle.tx_rx, &mut drain_remaining) {
                        return;
                    }
                    if let Some(budget) = &comms_handle.tx_budget {
                        backlog.control_burst = budget.control_burst_bytes();
                        backlog.prune_retired(budget, comms_handle.transport_activity.as_deref());
                        failed_writes.retain(|frame| {
                            !discard_retired_write(
                                Some(budget),
                                comms_handle.transport_activity.as_deref(),
                                frame.priority,
                                &frame.bytes,
                            )
                        });
                    }
                    let mut comms = tx_worker_comms.lock().expect("failed to get lock");
                    // Mesh HEALTH/READY must not depend on receiving another
                    // radio byte. Service protected egress before SDK queue
                    // ownership/priority selection, even when SDK is idle.
                    if let Err(error) = comms.service_transmit() {
                        log_repeated_worker_error(
                            &format!("{worker_name} comms worker transport service failed"),
                            &error.to_string(), &mut last_send_error_log_ms,
                            &mut suppressed_send_errors,
                        );
                        break;
                    }
                    backlog.refill(&mut comms_handle.tx_rx, &mut drain_remaining);
                    // Include accepted channel-tail and active owners, whose
                    // byte charge survives until completion or retirement.
                    let sdk_ordinary_ready = !backlog.ordered.is_empty() || !backlog.priorities.is_empty();
                    #[cfg(all(test, target_os="linux"))]
                    let sdk_ordinary_owned = sdk_ordinary_ready || comms_handle.tx_budget.as_ref()
                        .is_some_and(|budget| budget.pending_ordinary.load(Ordering::Acquire) != 0);
                    let fully_drained = backlog.empty()
                        && comms_handle
                            .tx_budget
                            .as_ref()
                            .is_some_and(|b| b.pending.load(Ordering::Acquire) == 0);
                    failed_writes.observe_complete_drain(fully_drained);
                    let mut retained_protocol_turn = false;
                    if !failed_writes.blocked()
                        && backlog.paid_budget_admission_allowed(comms_handle.tx_budget.as_deref())
                    {
                        match comms.service_paid_budget_transmit_counted() {
                            Ok(Some(progress)) if progress.physical_completed => {
                                continue;
                            }
                            Ok(Some(_)) => {
                                retained_protocol_turn = true;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                log_repeated_worker_error(
                                    &format!("{worker_name} paid recovery protocol failed"),
                                    &error.to_string(),
                                    &mut last_send_error_log_ms,
                                    &mut suppressed_send_errors,
                                );
                                break;
                            }
                        }
                    }
                    // A primary whose receipt lane never empties never passes
                    // background admission, so its settings framing offer and
                    // station-mode reply starved (RRLS commands unavailable),
                    // and so did its HOST_CONTROL replies (rrls_idle: 12 of 28
                    // written). One such frame is owed every SETTINGS_TURN_MS
                    // while no control is pending: receipts wait at most one
                    // settings quantum (92 B) or one reply per turn, and
                    // control is never preempted.
                    if !retained_protocol_turn
                        && !failed_writes.blocked()
                        && last_owed_settings_turn
                            .as_ref()
                            .is_none_or(|at| at.after(Duration::from_millis(SETTINGS_TURN_MS)).ready())
                        && backlog.owed_settings_turn_allowed(comms_handle.tx_budget.as_deref())
                        && comms.transmit_ready()
                    {
                        last_owed_settings_turn = Some(TxDeadline::now());
                        match comms.service_owed_settings_turn() {
                            Ok(true) => {
                                if let Some(budget) = comms_handle.tx_budget.as_deref() {
                                    budget.owed_settings_turns.fetch_add(1, Ordering::Relaxed);
                                }
                                continue;
                            }
                            Ok(false) => {}
                            Err(error) => log_repeated_worker_error(
                                &format!("{worker_name} owed settings turn failed"),
                                &error.to_string(),
                                &mut last_send_error_log_ms,
                                &mut suppressed_send_errors,
                            ),
                        }
                    }
                    let mesh_ordinary_state = comms.ordinary_background_state();
                    let mut retained_mesh_turn = retained_protocol_turn;
                    if !retained_protocol_turn
                        && !failed_writes.blocked()
                        && backlog.background_admission_allowed(comms_handle.tx_budget.as_deref())
                    {
                        // A critical-only cohort is not an ordinary idle period:
                        // it may neither spend nor erase completed ordinary service.
                        if let Some(state) = mesh_ordinary_state {
                            // An unavailable shared UART is backpressure, not a
                            // genuine idle lane between SDK cursor offers.
                            if comms.transmit_ready() {
                                #[cfg(all(test, target_os="linux"))]
                                let before = ordinary_balance.bytes;
                                ordinary_balance.observe(state);
                                #[cfg(all(test, target_os="linux"))]
                                if (crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim")) && before != ordinary_balance.bytes {
                                    root_ordinary_turn_tests::record_service("ordinary_idle_reset",serde_json::json!({"before":before,"after":ordinary_balance.bytes,"sdk_owned":sdk_ordinary_owned,"sdk_ready":sdk_ordinary_ready,"mesh_state":format!("{state:?}"),"transport_ready":true}));
                                }
                            }
                        }
                        let allow_mesh = ordinary_balance.allow_mesh(sdk_ordinary_ready);
                        match comms.service_background_transmit_counted(allow_mesh) {
                            Ok(Some(progress)) if progress.physical_completed => {
                                ordinary_balance.mesh_complete(progress.ordinary_charge, sdk_ordinary_ready);
                                #[cfg(all(test, target_os="linux"))]
                                if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
                                    root_ordinary_turn_tests::record_service("mesh_completed_service",serde_json::json!({"ordinary_charge":progress.ordinary_charge,"sdk_ready":sdk_ordinary_ready,"balance":ordinary_balance.bytes}));
                                }
                                // Refill and recheck critical/tail ownership after EACH physical owner.
                                continue;
                            }
                            Ok(Some(_)) => {
                                // Capacity can become ready after the background
                                // attempt but before SDK selection. Preserve an
                                // owed, still-ready Mesh turn across that edge;
                                // blocked handshakes and generic transports do
                                // not hold up independent SDK ordinary work.
                                retained_mesh_turn = allow_mesh
                                    && mesh_ordinary_state == Some(crate::comms::OrdinaryLaneState::Ready)
                                    && comms.ordinary_background_state() == Some(crate::comms::OrdinaryLaneState::Ready);
                            },
                            Ok(None) => {},
                            Err(error) => {
                                log_repeated_worker_error(
                                    &format!("{worker_name} comms worker background transmit service failed"),
                                    &error.to_string(), &mut last_send_error_log_ms,
                                    &mut suppressed_send_errors,
                                );
                                break;
                            }
                        }
                    }
                    let selected_ordinary = !retained_mesh_turn
                        && backlog.background_admission_allowed(comms_handle.tx_budget.as_deref());
                    let selection_state = (
                        backlog.application_bytes,
                        backlog.ordered_metadata_next,
                        backlog.priority_bytes,
                        backlog.control_bytes,
                    );
                    let mut retry_id = None;
                    let selected = if failed_writes.has_owner() {
                        backlog.pop_critical().or_else(|| {
                            failed_writes.take().map(|frame| {
                                retry_id = Some(frame.id);
                                (frame.priority, frame.bytes)
                            })
                        })
                    } else if !retained_mesh_turn && comms.transmit_ready() {
                        backlog.pop()
                    } else {
                        backlog.pop_critical()
                    };
                    let Some((priority, payload)) = selected else {
                        break;
                    };
                    if discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), priority, &payload) {
                        continue;
                    }
                    if !comms.transmit_ready_for(priority, &payload) {
                        (
                            backlog.application_bytes,
                            backlog.ordered_metadata_next,
                            backlog.priority_bytes,
                            backlog.control_bytes,
                        ) = selection_state;
                        if let Some(id) = retry_id {
                            failed_writes.restore(retained_write_retries::Frame { id, priority, bytes: payload });
                        } else {
                            backlog.push(priority, payload, true);
                        }
                        break;
                    }
                    if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some() {
                        log::info!("full-bay transport selected side={worker_name} sim={:?} priority={priority} len={} type={:?}", crate::simulation_clock_ms(), payload.len(), serialize::peek_frame_info_unchecked(&payload).map(|info| info.envelope.ty));
                    }
                    // Compact bundle: frames that would be written next anyway,
                    // in the backlog's own priority order, of the first frame's
                    // pacing class. Only while the radio link negotiated bundles.
                    // An Abort's FLIGHT_STATE=15 leaves in its ABORT's write,
                    // right behind it, never at the station's next gap.
                    let abort_pair = if retry_id.is_none()
                        && is_abort_frame(&payload)
                        && comms.supports_abort_pair()
                    {
                        backlog.refill(&mut comms_handle.tx_rx, &mut drain_remaining);
                        backlog.take_abort_flight_state().filter(|(p, b)| {
                            !discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), *p, b)
                        })
                    } else {
                        None
                    };
                    let bundling = abort_pair.is_none()
                        && retry_id.is_none()
                        && tx_worker_router.side_compact_bundle_active(side_id)
                        && comms.bundle_frame_len(priority, &payload, None).is_some();
                    let mut extras: Vec<(u8, Vec<u8>)> = if let Some(pair) = abort_pair {
                        vec![pair]
                    } else if bundling {
                        backlog.refill(&mut comms_handle.tx_rx, &mut drain_remaining);
                        backlog
                            .bundle_followers(&**comms, (priority, &payload))
                            .into_iter()
                            .filter(|(p, b)| !discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), *p, b))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    if !bundling && extras.is_empty() {
                        let follower = if retry_id.is_none() {
                            backlog.batch_follower(&**comms, (priority, &payload))
                        } else {
                            None
                        }
                        .filter(|(p, b)| !discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), *p, b));
                        backlog.refill(&mut comms_handle.tx_rx, &mut drain_remaining);
                        let third = follower.as_ref().and_then(|(next_priority, next_payload)| {
                            let bytes = comms.command_batch_frame_len(priority, &payload)?
                                .checked_add(comms.command_batch_frame_len(*next_priority, next_payload)?)?;
                            backlog.batch_tail_follower_after_bytes(&**comms, bytes)
                        })
                        .filter(|(p, b)| !discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), *p, b));
                        extras.extend(follower.into_iter().chain(third));
                    }
                    // A HEARTBEAT that shares the write with other station
                    // traffic is dropped while the last one on the radio is
                    // younger than RADIO_HEARTBEAT_MAX_GAP_MS (see there).
                    let since_heartbeat_ms = radio_heartbeat_written
                        .map(|at| at.elapsed_ms());
                    let drop = if bundling && radio_heartbeat_skip_enabled() {
                        let all: Vec<&[u8]> = core::iter::once(&payload[..])
                            .chain(extras.iter().map(|(_, f)| &f[..]))
                            .collect();
                        radio_heartbeats_to_drop(&all, since_heartbeat_ms)
                    } else {
                        Vec::new()
                    };
                    let mut all: Vec<(u8, Vec<u8>)> = core::iter::once((priority, payload)).chain(extras).collect();
                    for index in drop.into_iter().rev() {
                        let (p, f) = all.remove(index);
                        complete_skipped_heartbeat(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), p, &f);
                    }
                    let extras = all.split_off(1);
                    let (priority, payload) = all.pop().expect("the first frame is never dropped alone");
                    let carries_heartbeat = is_station_heartbeat_frame(&payload)
                        || extras.iter().any(|(_, f)| is_station_heartbeat_frame(f));
                    let mut frames = vec![(priority, &payload[..])];
                    frames.extend(extras.iter().map(|(p, b)| (*p, &b[..])));
                    let leases: Vec<_> = frames.iter().filter_map(|(_, bytes)|
                        comms_handle.tx_budget.as_ref().and_then(|budget| budget.write_lease(bytes))).collect();
                    let result = comms.send_tracked_counted(&frames, &leases);
                    if let Err(error)=&result {transport_observation.send_error(error.as_ref());}
                    match result {
                        Ok(completed_charge) => {
                            // None already sent through the generic path; never send twice.
                            if selected_ordinary
                                && let (Some(charge), Some(state)) = (completed_charge, mesh_ordinary_state) {
                                    ordinary_balance.sdk_complete(charge, state);
                                }
                            #[cfg(all(test, target_os="linux"))]
                            if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
                                root_ordinary_turn_tests::record_service("sdk_completed_service",serde_json::json!({"priority":priority,"ordinary":selected_ordinary,"actual_charge":completed_charge,"mesh_state":format!("{mesh_ordinary_state:?}"),"balance":ordinary_balance.bytes,"prefix":&payload[..payload.len().min(4)],"payload_bytes":payload.len()}));
                            }
                            if let Some(budget) = &comms_handle.tx_budget {
                                budget.complete(priority, &payload);
                            }
                            if let Some(activity) = &comms_handle.transport_activity {
                                activity.complete_frame(&payload);
                            }
                            log_link_control_send(worker_name, &payload);
                            log_radio_command_event("radio TX sent", worker_name, &payload);
                            if carries_heartbeat {
                                radio_heartbeat_written = Some(TxDeadline::now());
                            }
                            for (next_priority, next_payload) in extras.iter() {
                                if let Some(budget) = &comms_handle.tx_budget {
                                    budget.complete(*next_priority, next_payload);
                                }
                                if let Some(activity) = &comms_handle.transport_activity {
                                    activity.complete_frame(next_payload);
                                }
                                log_link_control_send(worker_name, next_payload);
                                log_radio_command_event("radio TX sent", worker_name, next_payload);
                            }
                            sent_any = true;
                            if suppressed_send_errors > 0 {
                                eprintln!(
                                    "{worker_name} comms worker send_data recovered after suppressing {suppressed_send_errors} repeated errors"
                                );
                                suppressed_send_errors = 0;
                                last_send_error_log_ms = 0;
                            }
                            // RFD firmware owns MAC/turn scheduling. The UART
                            // device enforces shared capacity before UART offload;
                            // no LoRa cooldown, AUX or receive window is used.
                            next_tx_allowed_at = TxDeadline::now();
                        }
                        Err(e) => {
                            // Logical completion is unconfirmed: a partial UART
                            // write may already be on wire. Preserve every owner
                            // and retry their original IDs in the original order.
                            if !comms.recovery_budget_configured() {
                                let mut extras = extras;
                                let follower = if extras.is_empty() { None } else { Some(extras.remove(0)) };
                                for (next_priority, next_payload) in extras.into_iter().rev() {
                                    backlog.push(next_priority, next_payload, true);
                                }
                                backlog.restore_selected(selection_state, (priority, payload), follower);
                            } else {
                                backlog.restore_selection(selection_state);
                                if let Some(id) = retry_id {
                                    failed_writes.restore(retained_write_retries::Frame {
                                        id,
                                        priority,
                                        bytes: payload,
                                    });
                                } else {
                                    let mut overflow: Vec<Option<(u8, Vec<u8>)>> = vec![None; 1 + extras.len()];
                                    for (index, (p, bytes)) in core::iter::once((priority, payload))
                                        .chain(extras)
                                        .enumerate()
                                    {
                                        if let Err(frame) = failed_writes.hold_new(p, bytes) {
                                            overflow[index] = Some(frame);
                                        }
                                    }
                                    for frame in overflow.into_iter().rev().flatten() {
                                        backlog.push(frame.0, frame.1, true);
                                    }
                                }
                            }
                            // On the radio slot grid: retry by the next slot opening.
                            let retry_ms = comms.radio_retry_gap_ms().unwrap_or(COMMS_TX_GAP_MS);
                            next_tx_allowed_at = TxDeadline::now().after(Duration::from_millis(retry_ms));
                            if !peer_watch.absorbs_send_error(worker_name, &**comms, e.as_ref()) {
                                log_repeated_worker_error(
                                    &format!("{worker_name} comms worker send_data failed"),
                                    &e.to_string(),
                                    &mut last_send_error_log_ms,
                                    &mut suppressed_send_errors,
                                );
                            }
                            break;
                        }
                    }
                }

                if sent_any {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
                }
            }
        })?;

    let rx_worker_state = state.clone();
    let rx_worker_router = router.clone();
    let rx_worker = thread::Builder::new()
        .name(format!("{}_comms_rx", worker_name))
        .spawn(move || {
            let mut comms_shutdown_rx = rx_worker_state.shutdown_subscribe();
            let transport_observation =
                crate::ignition_pair::observer::SideWatcher::new(&rx_worker_state, side_id);
            let mut last_recv_error_log_ms = 0;
            let mut suppressed_recv_errors = 0;
            loop {
                match comms_shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                let tap_state = rx_worker_state.clone();
                let mut packet_tap = |pkt: &Packet| {
                    let ingress_generation = crate::gse::automatic_generation(&tap_state);
                    tap_state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
                    tap_state.mark_packet_received(get_current_timestamp_ms());
                    // Overpressure protection reads every tank pressure as received.
                    crate::gse::overpressure::watch::receive(&tap_state, pkt);
                    let mut rb = tap_state.ring_buffer.lock().unwrap();
                    rb.push(crate::ring_buffer::ReceivedPacket::Telemetry {
                        packet: pkt.clone(),
                        ingress_generation,
                    });
                };

                let mut comms = comms.lock().expect("failed to get lock");
                let received = comms.recv_packet(&rx_worker_router, &mut packet_tap);
                if let Err(error) = &received {
                    transport_observation.receive_error(error);
                }
                match received {
                    Ok(_) => {}
                    Err(e) => {
                        if !handle_worker_recv_error(
                            &format!("{worker_name} comms worker recv_packet failed"),
                            &format!("{e:?}"),
                            &mut last_recv_error_log_ms,
                            &mut suppressed_recv_errors,
                        ) {
                            break;
                        }
                    }
                }
                let busy = comms.receive_budget_exhausted();
                drop(comms);
                // Release the shared I2C lock between bounded bursts so TX can
                // compete. Do not add a millisecond of latency to busy RX.
                if busy {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
                }
            }
        })?;

    Ok(vec![tx_worker, rx_worker])
}
pub(super) fn spawn_legacy_comms_worker_thread(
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
    let worker = thread::Builder::new()
        .name(format!("{}_comms_worker", worker_name))
        .spawn(move || {
            let mut comms_shutdown_rx = state.shutdown_subscribe();
            let transport_observation = crate::ignition_pair::observer::SideWatcher::new(&state,side_id);
            let mut last_send_error_log_ms = 0;
            let mut suppressed_send_errors = 0;
            let mut last_recv_error_log_ms = 0;
            let mut suppressed_recv_errors = 0;
            let mut pending_tx = None;
            let mut peer_watch = PeerLinkWatch::default();
            loop {
                match comms_shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                let mut sent_any = false;
                let tap_state = state.clone();
                let mut packet_tap = |pkt: &Packet| {
                    let ingress_generation = crate::gse::automatic_generation(&tap_state);
                    tap_state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
                    tap_state.mark_packet_received(get_current_timestamp_ms());
                    // Overpressure protection reads every tank pressure as received.
                    crate::gse::overpressure::watch::receive(&tap_state, pkt);
                    let mut rb = tap_state.ring_buffer.lock().unwrap();
                    rb.push(crate::ring_buffer::ReceivedPacket::Telemetry { packet: pkt.clone(), ingress_generation });
                };
                let mut comms = comms.lock().expect("failed to get lock");
                // Absent peer: no write attempts; queued frames wait in order.
                let tx_allowed = peer_watch.allows_write(worker_name, &**comms, &transport_observation);
                if !tx_allowed && comms_handle.tx_rx.is_closed() && comms_handle.tx_rx.is_empty() {
                    return;
                }
                for _ in 0..COMMS_TX_BURST {
                    if !tx_allowed {
                        break;
                    }
                    let selected = pending_tx.take().map(Ok).unwrap_or_else(|| comms_handle.tx_rx.try_recv());
                    match selected {
                        Ok((priority, payload)) => {
                            sent_any = true;
                            if discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), priority, &payload) { continue; }
                            match send_owned_write(&mut **comms, comms_handle.tx_budget.as_deref(), priority, &payload) {
                                Ok(()) => {
                                    if let Some(budget) = &comms_handle.tx_budget { budget.complete(priority, &payload); }
                                    if let Some(activity) = &comms_handle.transport_activity { activity.complete_frame(&payload); }
                                    log_link_control_send(worker_name, &payload);
                                    log_radio_command_event("radio TX sent", worker_name, &payload);
                                    if suppressed_send_errors > 0 {
                                        eprintln!(
                                            "{worker_name} comms worker send_data recovered after suppressing {suppressed_send_errors} repeated errors"
                                        );
                                        suppressed_send_errors = 0;
                                        last_send_error_log_ms = 0;
                                    }
                                }
                                Err(e) => {
                                    transport_observation.send_error(e.as_ref());
                                    pending_tx = Some((priority, payload));
                                    if peer_watch.absorbs_send_error(worker_name, &**comms, e.as_ref()) {
                                        break;
                                    }
                                    log_repeated_worker_error(
                                        &format!("{worker_name} comms worker send_data failed"),
                                        &e.to_string(),
                                        &mut last_send_error_log_ms,
                                        &mut suppressed_send_errors,
                                    );
                                }
                            }
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => return,
                    }
                }

                let received=comms.recv_packet(&router, &mut packet_tap);
                if let Err(error)=&received {transport_observation.receive_error(error);}
                match received {
                    Ok(_) => {}
                    Err(e) => {
                        if !handle_worker_recv_error(
                            &format!("{worker_name} comms worker recv_packet failed"),
                            &format!("{e:?}"),
                            &mut last_recv_error_log_ms,
                            &mut suppressed_recv_errors,
                        ) {
                            break;
                        }
                    }
                }
                drop(comms);

                if sent_any {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
                }
            }
        })?;

    Ok(vec![worker])
}
