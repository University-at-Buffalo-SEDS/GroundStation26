//! Received packet handling.

use super::*;

/// Direct unit invocation has its own immediate entry; production bulk work
/// must supply the original immutable SDK ingress generation instead.
#[cfg(test)]
pub(super) async fn handle_packet(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: Packet,
) -> Vec<TelemetryRow> {
    let original = crate::gse::automatic_generation(state);
    handle_packet_at_ingress(state, db_tx, db_overflow, pkt, original).await
}
pub(super) async fn handle_packet_at_ingress(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: Packet,
    receive_generation: u64,
) -> Vec<TelemetryRow> {
    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        crate::recovery_pending_probe::receive_entry(state, &pkt);
    }
    #[cfg(test)]
    local_stop_phase_tests::after_original_entry(state).await;
    let primary_role = !crate::rrls::is_rrls();
    // Capture ORIGINAL Stop/generation before resolving a compact source:
    // identity lookup can wait on SDK state and must never freshen this owner.
    let original_entry = (receive_generation == crate::gse::automatic_generation(state))
        .then(|| {
            crate::automatic_startup_idle::Captured::capture(state, primary_role)
                .filter(|captured| captured.generation == receive_generation)
        })
        .flatten();
    let automatic_origin = original_entry.filter(|_| {
        matches!(state.board_from_network_sender(pkt.sender()), Some(board) if board != Board::GroundStation)
    });
    let source = crate::telemetry_provenance::canonical_source_on(
        network_time_router(),
        crate::network_stamp::Stamp::of(&pkt),
        procedure_clock::timestamp_ms(),
    );
    let rows = handle_packet_inner(
        state,
        db_tx,
        db_overflow,
        pkt,
        primary_role,
        automatic_origin,
        receive_generation,
    )
    .await;
    for row in &rows {
        crate::telemetry_provenance::note(row, source);
    }
    rows
}
pub(super) async fn handle_packet_inner(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: Packet,
    primary_role: bool,
    automatic_origin: Option<crate::automatic_startup_idle::Captured>,
    receive_generation: u64,
) -> Vec<TelemetryRow> {
    let umbilical_capture =
        if pkt.data_type() == crate::telemetry_schema::data_type("UMBILICAL_STATUS") {
            match validate_umbilical_status(state, &pkt) {
                Ok(capture) => Some(capture),
                Err(detail) => {
                    // A board's link-hold report shares the type; it is no valve
                    // report. Ingress observed it already (umbilical_status.rs).
                    if !crate::link_hold::is_report(&pkt) {
                        report_parse_error(state, pkt.sender(), &pkt.data_type().as_str(), detail);
                    }
                    queue_db_write(
                        state,
                        db_tx,
                        db_overflow,
                        DbWrite::Telemetry {
                            timestamp_ms: get_current_timestamp_ms() as i64,
                            source_timestamp_ms: Some(pkt.timestamp() as i64),
                            data_type: pkt.data_type().as_str().to_string(),
                            sender_id: pkt.sender().to_string(),
                            values_json: None,
                            payload_json: payload_json_from_pkt(&pkt),
                        },
                    )
                    .await;
                    return Vec::new();
                }
            }
        } else {
            None
        };
    if let Some(capture) = &umbilical_capture {
        state.mark_board_seen_at(
            capture.owner.sender_id(),
            capture.received_ms,
            capture.receipt.monotonic_at,
            capture.receipt.simulation_ms,
        );
    } else {
        state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
    }
    observe_board_clock(state, &pkt);
    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        crate::recovery_pending_probe::before_automatic(state, &pkt).await;
    }
    if crate::runtime_mode::is_test_fire()
        && state.all_required_boards_seen()
        && let Some(original) = automatic_origin
    {
        crate::automatic_startup_idle::publish(state, original).await;
    }
    let sender_id = umbilical_capture
        .as_ref()
        .map(|capture| capture.owner.sender_id().to_string())
        .unwrap_or_else(|| state.canonical_network_sender_id(pkt.sender()));

    if pkt.data_type() == crate::telemetry_schema::data_type("DAQ_LAUNCH_LOG_STATUS") {
        if let Ok(words) = pkt.data_as_u32() {
            let accepted = state
                .network_health
                .lock()
                .unwrap()
                .observe_launch_log_status(
                    &sender_id,
                    &words,
                    std::time::Instant::now(),
                    get_current_timestamp_ms(),
                    pkt.timestamp(),
                    crate::network_stamp::receipt_ms_for_packet(
                        &pkt,
                        recording_network_utc_ms()
                            .unwrap_or_else(|| get_current_timestamp_ms() as i64),
                    )
                    .max(0) as u64,
                );
            if accepted {
                recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
            }
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("DAQ_INPUT_HEALTH") {
        if let Ok(words) = pkt.data_as_u32() {
            // Station setting: without a chamber PT its no-signal fault is not
            // listed or announced (the DAQ cannot tell an absent 0-5 V PT).
            let (chamber_pt_installed, station_mcp_vref_v) = {
                let cfg = state.loadcell_calibration.lock().unwrap();
                (cfg.chamber_pt_installed, cfg.mcp_vref_v)
            };
            let report = {
                let mut health = state.network_health.lock().unwrap();
                health.set_chamber_pt_installed(chamber_pt_installed);
                health.observe_input_health(
                    &sender_id,
                    &words,
                    std::time::Instant::now(),
                    get_current_timestamp_ms(),
                )
            };
            if let Some(report) = report {
                recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
                let now_ms = get_current_timestamp_ms() as i64;
                let context = crate::daq_input_health::Context {
                    chamber_pt_installed,
                    station_mcp_vref_mv: (station_mcp_vref_v.is_finite()
                        && station_mcp_vref_v > 0.0)
                        .then(|| (station_mcp_vref_v * 1000.0).round() as u16),
                    in_burn: crate::daq_input_health::in_burn_window(
                        launch_clock_t0_ms(&state.launch_clock_snapshot()),
                        now_ms,
                    ),
                };
                for alert in crate::daq_input_health::observe_alerts(
                    &sender_id,
                    &report,
                    now_ms,
                    context,
                    |sensor| derived::claim_daq_rail_alert(&sender_id, sensor, now_ms),
                ) {
                    if alert.critical {
                        crate::web::emit_error(state, alert.text);
                    } else {
                        emit_warning(state, alert.text);
                    }
                }
                // The fire's chamber PT source (display and record only):
                // one lock-free store, after the alerting above.
                if chamber_pt_installed
                    && report.active & crate::daq_input_health::Fault::ChamberNoSignal.bit() != 0
                {
                    crate::htfp_live::chamber_source::note_daq_no_signal();
                }
            }
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("DAQ_SD_HEALTH") {
        if let Ok(words) = pkt.data_as_u32() {
            let accepted = state.network_health.lock().unwrap().observe_sd_status(
                &sender_id,
                &words,
                std::time::Instant::now(),
                get_current_timestamp_ms(),
            );
            if accepted {
                recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
            }
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("DAQ_SD_WRITE_STATS") {
        if let Ok(words) = pkt.data_as_u32() {
            let accepted = state.network_health.lock().unwrap().observe_sd_write_stats(
                &sender_id,
                &words,
                std::time::Instant::now(),
                get_current_timestamp_ms(),
            );
            if accepted {
                recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
            }
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("DAQ_DAC_STATUS") {
        let accepted = state.network_health.lock().unwrap().observe_dac_status(
            &sender_id,
            pkt.payload(),
            std::time::Instant::now(),
            get_current_timestamp_ms(),
        );
        if accepted {
            crate::daq_dac::observe_status(
                state,
                pkt.payload(),
                crate::network_stamp::Stamp::of(&pkt),
            );
            recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
        }
        return Vec::new();
    }

    // The FC's barometer ground reference (shown with its estimator status).
    if pkt.data_type() == crate::telemetry_schema::data_type("BAROMETER_DATA")
        && crate::types::canonical_sender_id(sender_id.trim()) == "FC"
        && let Ok(values) = pkt.data_as_f32()
    {
        crate::fc_estimator::observe_barometer(state, &values);
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("BOARD_HEALTH") {
        if let Ok(words) = pkt.data_as_u32() {
            let accepted = state
                .network_health
                .lock()
                .unwrap()
                .observe_diagnostics_with_source(
                    &sender_id,
                    &words,
                    std::time::Instant::now(),
                    get_current_timestamp_ms(),
                    Some(pkt.timestamp()),
                );
            if accepted {
                recording_diagnostics::raw_health(state, db_tx, &pkt, &sender_id);
                // Information only: a warning row, no command, abort or state.
                // Only boards that report the bit; a late report is not used.
                if let Some(board) = crate::alert_conditions::BoardKey::from_sender(
                    crate::types::canonical_sender_id(sender_id.trim()),
                )
                .filter(|b| crate::alert_conditions::SAFETY_DECLARATION_BOARDS.contains(b))
                    && let Some(word6) = words.get(6)
                    && state
                        .network_health
                        .lock()
                        .unwrap()
                        .admit_safety_fault_report(
                            &sender_id,
                            crate::network_stamp::Stamp::of(&pkt),
                            &words,
                        )
                {
                    let evidence = crate::alert_condition_producers::safety_types_not_urgent(
                        board,
                        crate::network_health::safety_types_not_urgent(*word6),
                    );
                    let _ = crate::alert_condition_runtime::observe(
                        state,
                        evidence.key,
                        evidence.state,
                        evidence.message,
                        get_current_timestamp_ms() as i64,
                    );
                }
                if crate::types::canonical_sender_id(sender_id.trim()) == "RF"
                    && let Some(notice) = crate::comms::rfd_modem::observe_rf_board_health(&words)
                {
                    crate::web::emit_notification_warning(state, notice);
                }
                if crate::types::canonical_sender_id(sender_id.trim()) == "FC"
                    && let Some(word6) = words.get(6)
                {
                    crate::fc_command_gate::observe(state, *word6);
                }
                if crate::types::canonical_sender_id(sender_id.trim()) == "FC" {
                    crate::network_variables::observe_fc_health_outputs(&words);
                    crate::fc_estimator::observe_health(state, &words, Some(pkt.timestamp()));
                    crate::igt::observe_health(state, &words);
                    crate::launch_site::observe_fc_health(state, &words);
                }
                if crate::types::canonical_sender_id(sender_id.trim()) == "AB" {
                    crate::ab_command_gate::observe(state, &words);
                }
                if crate::types::canonical_sender_id(sender_id.trim()) == "DAQ" {
                    crate::board_config_sync::observe_daq_health(state, &words);
                }
            }
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("WARNING") {
        // A test fire has no AV bay; its boards raise no warnings there.
        if crate::station_mode::local_mode() == crate::station_mode::Mode::TestFire
            && crate::alert_conditions::BoardKey::from_sender(crate::types::canonical_sender_id(
                sender_id.trim(),
            ))
            .is_some_and(|board| crate::alert_conditions::AV_BAY.contains(&board))
        {
            return Vec::new();
        }
        if let Ok(msg) = pkt.data_as_string() {
            if sender_id != Board::ValveBoard.sender_id() {
                emit_warning(state, msg.to_string());
            } else if let Some(shown) = crate::gse::auto_vent::board_warning(state, &msg) {
                if let Some(shown) = shown {
                    emit_warning(state, shown);
                }
            } else if let Some(shown) = crate::gse::overpressure::board_warning(state, &msg) {
                emit_warning(state, shown);
            }
        } else {
            emit_warning(state, "Warning packet with invalid UTF-8 payload");
            report_parse_error(
                state,
                &sender_id,
                &pkt.data_type().as_str(),
                "invalid UTF-8 payload",
            );
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("MESSAGE_DATA")
        || pkt.data_type() == crate::telemetry_schema::data_type("ORDERED_MESSAGE")
    {
        let message = match pkt.data_as_string() {
            Ok(msg) => msg.to_string(),
            Err(_) => {
                report_parse_error(
                    state,
                    &sender_id,
                    &pkt.data_type().as_str(),
                    "invalid UTF-8 payload",
                );
                "Telemetry message with invalid UTF-8 payload".to_string()
            }
        };
        if sender_id == Board::FlightComputer.sender_id() {
            crate::recovery_events::observe_fc_message(state, &message, pkt.timestamp() as i64);
            crate::flight_maxima::observe_fc_message(state, &message, pkt.timestamp() as i64);
            crate::flight_review::note(
                pkt.timestamp() as i64,
                crate::flight_review::LiveEntry::Message(format!("FC: {message}")),
            );
        }
        let message = format!("{sender_id}: {message}");
        let (message_id, inserted) = state.add_backend_message(message.clone());
        if inserted
            && let Err(err) = state
                .db_queue_tx
                .try_send(DbQueueItem::Write(DbWrite::Message {
                    id: message_id,
                    timestamp_ms: get_current_timestamp_ms() as i64,
                    message,
                    action_label: None,
                    action_cmd: None,
                }))
        {
            eprintln!("Failed to queue backend message DB write: {err}");
        }
        return Vec::new();
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE") {
        // Before every gate below: the FC's report feeds its post-launch hold
        // and is recorded even while a required board is missing (a lost
        // board after launch only makes the hold more conservative).
        fc_flight_state_report(
            state,
            db_tx,
            db_overflow,
            &pkt,
            &sender_id,
            receive_generation,
        )
        .await;
        if !crate::runtime_mode::is_testing() && !state.all_required_boards_seen() {
            return Vec::new();
        }
        let pkt_data = match pkt.data_as_u8() {
            Ok(data) => *data.first().expect("index 0 does not exist"),
            Err(_) => {
                report_parse_error(
                    state,
                    &sender_id,
                    &pkt.data_type().as_str(),
                    "expected u8 flight-state payload",
                );
                return Vec::new();
            }
        };
        // Set (a) only; a retired value from old firmware maps to its nearest
        // network value and is logged once. A network value equal to the
        // current one keeps the GS-internal detail (the fill sub-phase).
        let new_flight_state =
            match crate::types::network_flight_state_from_wire(pkt_data, &sender_id) {
                Some(network) => {
                    let current = state.local_flight_state_snapshot();
                    if current.network() == network {
                        current
                    } else {
                        network.local()
                    }
                }
                None => {
                    report_parse_error(
                        state,
                        &sender_id,
                        &pkt.data_type().as_str(),
                        "unknown flight-state code",
                    );
                    return Vec::new();
                }
            };
        // FC is the flight-state authority; local GS publications carry the host
        // state. Other boards retain their own state telemetry in every phase,
        // including Startup/Idle: their reports never rewrite the global master,
        // clock or an explicitly verified global reset.
        let authority = state.board_from_network_sender(&sender_id);
        let gs = authority == Some(Board::GroundStation);
        let fc = authority == Some(Board::FlightComputer);
        // Attribution only, outside every final owner gate. A relay's own
        // fallback/echo is no more phase authority than a primary's own echo.
        let self_echo = state.topology_router.get().is_some_and(|router| {
            router.sender_matches_hostname(pkt.sender(), router.hostname().as_ref())
        });
        let current = state.local_flight_state_snapshot();
        #[cfg(test)]
        local_stop_phase_tests::after_phase_snapshot(state).await;
        let prelaunch = |value| {
            matches!(
                value,
                FlightState::Startup
                    | FlightState::Idle
                    | FlightState::PreFill
                    | FlightState::FillTest
                    | FlightState::NitrogenFill
                    | FlightState::NitrousFill
                    | FlightState::Armed
            )
        };
        // Retired ingress and explicit-model local reflections remain raw
        // historical observations. They are not authoritative FlightState
        // events and cannot update the aggregate, clock or desired JSON.
        let retired_ingress = receive_generation != crate::gse::automatic_generation(state);
        // The FC's own report feeds its detailed phase (shown beside "In
        // flight") whether or not it moves the station's state.
        if fc && !retired_ingress && !self_echo {
            crate::fc_phase::observe(
                state,
                pkt_data,
                crate::fc_phase::Source::FcFlightState,
                pkt.timestamp() as i64,
            );
        }
        if retired_ingress
            || ((self_echo || (gs && primary_role))
                && procedure_clock::now().model_monotonic_ms().is_some())
        {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: get_current_timestamp_ms() as i64,
                    source_timestamp_ms: Some(pkt.timestamp() as i64),
                    data_type: "FLIGHT_STATE".into(),
                    sender_id: sender_id.clone(),
                    values_json: Some(
                        serde_json::to_string(&[pkt_data as f32]).expect("finite flight state"),
                    ),
                    payload_json: payload_json_from_pkt(&pkt),
                },
            )
            .await;
        }
        if retired_ingress
            || self_echo
            || (gs && primary_role)
            || (!gs
                && (!fc
                    || new_flight_state == FlightState::Aborted
                    || (fc
                        && prelaunch(new_flight_state)
                        && crate::operator_phase::fc_prelaunch_is_raw(state))
                    || (!prelaunch(current) && prelaunch(new_flight_state))
                    || current == FlightState::Aborted))
        {
            return vec![TelemetryRow {
                timestamp_ms: get_current_timestamp_ms() as i64,
                data_type: "FLIGHT_STATE".into(),
                sender_id,
                values: vec![Some(pkt_data as f32)],
                over_range: 0,
                over_range_low: 0,
            }];
        }
        let relay_landed = {
            let mut fs = state.state.lock().unwrap();
            // The original snapshot is not final authority across a local Stop
            // admission or reset. A delayed FC phase must not undo either owner.
            if receive_generation != crate::gse::automatic_generation(state)
                || (!gs
                    && (!fc
                        || new_flight_state == FlightState::Aborted
                        || (fc
                            && prelaunch(new_flight_state)
                            && crate::operator_phase::fc_prelaunch_is_raw(state))
                        || (!prelaunch(*fs) && prelaunch(new_flight_state))
                        || *fs == FlightState::Aborted))
            {
                return vec![TelemetryRow {
                    timestamp_ms: get_current_timestamp_ms() as i64,
                    data_type: "FLIGHT_STATE".into(),
                    sender_id,
                    values: vec![Some(pkt_data as f32)],
                    over_range: 0,
                    over_range_low: 0,
                }];
            }
            let previous = *fs;
            *fs = new_flight_state;
            relay_fc_landed(fc, previous, new_flight_state)
        };
        // The FC's own FLIGHT_STATE reaches the station over the radio only, and
        // the ground boards follow the station alone (the DAQ refuses any other
        // writer): without this the DAQ stayed in Launch after the landing and
        // never served its SD launch file. The station writes Landed itself once.
        if relay_landed
            && !crate::rrls::is_rrls()
            && let Some(router) = state.topology_router.get()
        {
            match crate::network_variables::set_flight_state(router, FlightState::Landed as u8) {
                Ok(()) => log::info!("FC reported Landed: published Landed to the ground boards"),
                Err(err) => log::warn!(
                    "FC reported Landed but the Landed FLIGHT_STATE was not published: {err}"
                ),
            }
        }
        // Deployments follow the FC's detailed phase (fc_phase); an accepted
        // prelaunch report still starts a new deployment cycle.
        if fc && (new_flight_state as u8) <= FlightState::Armed as u8 {
            crate::recovery_events::rearm_for_new_cycle(state);
        }
        let purpose = procedure_clock::now();
        let explicit_model = purpose.model_monotonic_ms().is_some();
        // Recording/replay's primary timeline is receipt wall time. Keep the
        // model network UTC separately, just like sensor telemetry rows.
        let ts_ms = if explicit_model {
            get_current_timestamp_ms() as i64
        } else {
            pkt.timestamp() as i64
        };
        let launch_clock_ts_ms = if explicit_model {
            purpose.timestamp_ms()
        } else if sender_id == Board::GroundStation.sender_id() {
            ts_ms
        } else {
            get_current_timestamp_ms() as i64
        };
        // Only an actually received prelaunch phase can re-arm a reset clock;
        // a process's initial local Idle is not a new launch transition.
        if matches!(
            new_flight_state,
            FlightState::Startup
                | FlightState::Idle
                | FlightState::PreFill
                | FlightState::FillTest
                | FlightState::NitrogenFill
                | FlightState::NitrousFill
                | FlightState::Armed
        ) {
            state.confirm_new_launch_cycle();
        }
        state.update_launch_clock_for_state(new_flight_state, launch_clock_ts_ms);
        queue_db_write(
            state,
            db_tx,
            db_overflow,
            DbWrite::FlightState {
                timestamp_ms: ts_ms,
                state_code: pkt_data as i64,
            },
        )
        .await;

        if explicit_model {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: ts_ms,
                    source_timestamp_ms: Some(pkt.timestamp() as i64),
                    data_type: "FLIGHT_STATE".into(),
                    sender_id: sender_id.clone(),
                    values_json: Some(
                        serde_json::to_string(&[pkt_data as f32]).expect("finite flight state"),
                    ),
                    payload_json: payload_json_from_pkt(&pkt),
                },
            )
            .await;
        }

        let _ = state.state_tx.send(FlightStateMsg {
            state: new_flight_state,
        });
        state.broadcast_fill_targets_snapshot();
        return Vec::new();
    }

    if let Some(capture) = umbilical_capture {
        if let Some(row) = apply_captured_status_inner(state, capture) {
            persist_umbilical_status(state, db_tx, db_overflow, &pkt, &row).await;
            return vec![row];
        }
        return Vec::new();
    }

    // Legacy wire names are recorded and published under their canonical name.
    let data_type_str =
        crate::telemetry_schema::canonical_type_name(&pkt.data_type().as_str()).to_string();
    let ts_ms = get_current_timestamp_ms() as i64;

    let payload_json = payload_json_from_pkt(&pkt);

    if pkt.data_type() == crate::telemetry_schema::data_type("AB_IGNITER_SENSE") {
        // Keep boot/sequence words exact; f32 cannot carry their identities.
        let source_is_actuator = state.board_from_network_sender(&sender_id)
            == Some(Board::ActuatorBoard)
            && pkt.endpoints() == [crate::telemetry_schema::endpoint("GROUND_STATION")];
        // Network time now in the packet's own time base (its true age).
        let source_now = crate::network_stamp::receipt_ms_for_packet(
            &pkt,
            recording_network_utc_ms().unwrap_or_else(|| get_current_timestamp_ms() as i64),
        )
        .max(0) as u64;
        let receipt = std::time::Instant::now();
        let (mut fired, mut missed) = (None, None);
        let observation = pkt.data_as_u32().ok().and_then(|words| {
            // All SDK/config/clock work precedes this short pure tracker lock.
            let mut tracker = state.igniter_sense.lock().unwrap();
            let observed = tracker.observe(
                source_is_actuator,
                &words,
                pkt.timestamp(),
                source_now,
                receipt,
            );
            // Each new sample (never a republication) feeds the display-only
            // "Igniter fired" pairing; only a fresh one carries a current.
            if let Some(signal) = observed.as_ref().and_then(|o| {
                o.signal.as_ref().map(|s| {
                    s.amps
                        .filter(|_| o.status == crate::igniter_sense::Status::Fresh)
                })
            }) {
                fired = tracker.fire.sample(receipt, signal);
            }
            missed = tracker.fire.expire(receipt);
            observed
        });
        crate::igniter_fire_confirm::report(state, fired, missed);
        let mut rows = Vec::new();
        if let Some(observed) = observation {
            // Six16-bit limbs retain boot+sequence exactly in JSON f32 values;
            // display can pair a status with its original ADC sample.
            let owner = [0_u32, 16, 32, 48]
                .into_iter()
                .map(|shift| Some(((observed.boot >> shift) & 0xffff) as f32))
                .chain([
                    Some((observed.sequence & 0xffff) as f32),
                    Some((observed.sequence >> 16) as f32),
                ])
                .collect::<Vec<_>>();
            let mut status_values = vec![
                Some(observed.status as u8 as f32),
                observed.total_sample_age_ms.map(|n| n as f32),
                (observed.reference_age_ms != u32::MAX).then_some(observed.reference_age_ms as f32),
                observed.capability.map(f32::from),
            ];
            status_values.extend(owner.iter().copied());
            status_values.extend(
                [0_u32, 16, 32, 48]
                    .into_iter()
                    .map(|shift| Some(((source_now >> shift) & 0xffff) as f32)),
            );
            rows.push(TelemetryRow {
                timestamp_ms: ts_ms,
                data_type: "IGNITER_SENSE_STATUS".into(),
                sender_id: sender_id.clone(),
                // Capability1:model_supply_mismatch is information, not an Abort/error producer.
                values: status_values,
                over_range: 0,
                over_range_low: 0,
            });
            if let Some(signal) = observed.signal {
                let mut signal_values = vec![signal.raw_counts, signal.volts, signal.amps];
                signal_values.extend(owner.iter().copied());
                let row = TelemetryRow {
                    timestamp_ms: signal.source_utc_ms.unwrap_or(ts_ms),
                    data_type: "IGNITER_SENSE_SIGNAL".into(),
                    sender_id: sender_id.clone(),
                    values: signal_values,
                    over_range: 0,
                    over_range_low: 0,
                };
                crate::telemetry_provenance::note(&row, signal.source_utc_ms);
                rows.push(row);
            }
        }
        // Exact original wire metadata is available to recording/export/replay.
        if should_persist_telemetry_sample(&data_type_str, &sender_id, ts_ms) {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: ts_ms,
                    source_timestamp_ms: i64::try_from(pkt.timestamp()).ok(),
                    data_type: data_type_str,
                    sender_id: sender_id.clone(),
                    values_json: None,
                    payload_json: payload_json.clone(),
                },
            )
            .await;
        }
        for row in &rows {
            if should_persist_telemetry_sample(&row.data_type, &sender_id, row.timestamp_ms) {
                queue_db_write(
                    state,
                    db_tx,
                    db_overflow,
                    DbWrite::Telemetry {
                        timestamp_ms: row.timestamp_ms,
                        source_timestamp_ms: if row.data_type == "IGNITER_SENSE_SIGNAL" {
                            crate::telemetry_provenance::source(row)
                        } else {
                            i64::try_from(pkt.timestamp()).ok()
                        },
                        data_type: row.data_type.clone(),
                        sender_id: sender_id.clone(),
                        values_json: telemetry_values_json(&row.values),
                        payload_json: payload_json.clone(),
                    },
                )
                .await;
            }
        }
        return rows;
    }

    // Integrated ground test: replayed data is recorded under its own type and
    // feeds only the separate SIM_* live series, never the real ones.
    if pkt.data_type() == crate::telemetry_schema::data_type("SIM_SAMPLE") {
        let values = telemetry_f32_values(&pkt).unwrap_or_default();
        if should_persist_telemetry_sample(&data_type_str, &sender_id, ts_ms) {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: ts_ms,
                    source_timestamp_ms: Some(pkt.timestamp() as i64),
                    data_type: data_type_str.clone(),
                    sender_id: sender_id.clone(),
                    values_json: telemetry_values_json(&values),
                    payload_json: payload_json.clone(),
                },
            )
            .await;
        }
        return crate::igt::sim_rows(state, &sender_id, ts_ms, &values);
    }

    // The FC's LAUNCH_SITE echo (docs/integrated-ground-test.md 7.4); the row
    // is recorded like any other.
    if pkt.data_type() == crate::telemetry_schema::data_type("LAUNCH_SITE")
        && crate::types::canonical_sender_id(sender_id.trim()) == "FC"
        && let Some(values) = telemetry_f32_values(&pkt)
    {
        crate::launch_site::observe_echo(state, &values);
    }

    // The thrust source's stream status (docs/integrated-ground-test.md 13);
    // recorded like any other row.
    if pkt.data_type() == crate::telemetry_schema::data_type("GT_THRUST_STATUS")
        && crate::types::canonical_sender_id(sender_id.trim()) == "FC"
    {
        let now_ms = get_current_timestamp_ms() as i64;
        if state
            .igt
            .thrust_stream
            .observe_status_entered_fallback(pkt.payload(), now_ms)
        {
            crate::igt::thrust_stream::note_fallback(state, now_ms);
        }
    }

    if pkt.data_type() == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER") {
        return handle_gps_satellite_count_packet(state, db_tx, db_overflow, &pkt, &payload_json)
            .await
            .into_iter()
            .collect();
    }

    if let Some(values_vec) = telemetry_f32_values_marked(&pkt, &sender_id) {
        {
            // Over-range markers are not samples for the DAC analysis.
            let mut plain = values_vec.clone();
            crate::over_range::split(&mut plain);
            crate::daq_dac::observe_values(
                state,
                &sender_id,
                pkt.data_type(),
                crate::network_stamp::Stamp::of(&pkt),
                &plain,
            );
        }
        let rows = telemetry_rows_from_packet_values(state, &pkt, &sender_id, values_vec);
        let live_receipt = live_receipt(&pkt, ts_ms);
        let tare_source_fresh = tare_source_fresh(&pkt, live_receipt.network_ms);
        let gateway_condition = if pkt.data_type()
            == crate::telemetry_schema::data_type("BATTERY_VOLTAGE")
            && is_fill_system_battery_sender(&sender_id)
        {
            crate::alert_condition_producers::gateway_voltage(
                &pkt,
                &sender_id,
                live_receipt.network_ms,
                state
                    .alert_conditions
                    .current_state(crate::alert_conditions::Key::GatewayLowVoltage),
                FILL_SYSTEM_LOW_VOLTAGE_WARN_THRESHOLD,
                FILL_SYSTEM_LOW_VOLTAGE_RELATCH_THRESHOLD,
            )
            .and_then(|evidence| {
                crate::alert_condition_runtime::observe(
                    state,
                    evidence.key,
                    evidence.state,
                    evidence.message,
                    ts_ms,
                )
            })
        } else {
            None
        };
        // Tare capture is live input, not a recording side effect. A full disk
        // queue must not delay its receipt clock or hide a valid sample.
        {
            let mut zero = state.auto_zero.lock().unwrap();
            for (kind, values) in &rows {
                if tare_source_fresh
                    && sender_id == Board::DaqBoard.sender_id()
                    && matches!(kind.as_str(), "KG1000" | "KG50")
                    && let Some(raw) = values.first().copied().flatten()
                {
                    zero.observe_packet(kind, raw, pkt.packet_id());
                }
            }
        }
        crate::gse::observe_valve_pressure_ingress(
            state,
            &sender_id,
            &rows,
            pkt.timestamp() as i64,
            live_receipt,
        );
        if sender_id == Board::ValveBoard.sender_id()
            && rows
                .iter()
                .any(|(kind, _)| kind == crate::telemetry_schema::OX_TANK_PRESSURE)
        {
            crate::gse::overpressure::evaluate(state);
        }
        // Prepare every live mass/PT row before even the composite raw row
        // can await recorder capacity. Filters and calibration run once.
        let prepared: Vec<_> = rows
            .iter()
            .map(|(kind, values)| {
                if !matches!(
                    kind.as_str(),
                    loadcell::RAW_LOADCELL_DATA_TYPE_1000KG
                        | loadcell::RAW_LOADCELL_DATA_TYPE_50KG
                        | loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE
                        | crate::telemetry_schema::OX_TANK_PRESSURE
                ) {
                    return None;
                }
                let raw_value = match values.first().copied() {
                    Some(Some(value)) => value,
                    // An invalid tank reading (NaN on the wire) still clears
                    // the last good one: nothing may keep deciding on it.
                    Some(None) if kind == crate::telemetry_schema::OX_TANK_PRESSURE => f32::NAN,
                    _ => return None,
                };
                prepare_derived_loadcell_rows(
                    state,
                    &DerivedLoadcellSample {
                        ts_ms,
                        source_timestamp_ms: Some(pkt.timestamp() as i64),
                        sender_id: &sender_id,
                        sensor_id: kind,
                        raw_value,
                        payload_json: &payload_json,
                        receipt: live_receipt,
                    },
                )
            })
            .collect();
        let mut out = Vec::with_capacity(rows.len());

        for ((row_data_type, row_values), prepared) in rows.into_iter().zip(prepared) {
            if should_persist_telemetry_sample(&row_data_type, &sender_id, ts_ms) {
                queue_db_write(
                    state,
                    db_tx,
                    db_overflow,
                    DbWrite::Telemetry {
                        timestamp_ms: ts_ms,
                        source_timestamp_ms: Some(pkt.timestamp() as i64),
                        data_type: row_data_type.clone(),
                        sender_id: sender_id.clone(),
                        values_json: crate::over_range::marked_values_json(&row_values),
                        payload_json: payload_json.clone(),
                    },
                )
                .await;
            }

            if let Some(first_value) = row_values.first().copied().flatten() {
                if row_data_type == *crate::telemetry_schema::data_type("BATTERY_VOLTAGE").as_str()
                    && is_fill_system_battery_sender(&sender_id)
                    && update_fill_system_low_voltage_latch(first_value)
                {
                    crate::web::emit_warning_linked(
                        state,
                        FILL_SYSTEM_LOW_VOLTAGE_WARNING,
                        gateway_condition.clone(),
                    );
                }

                emit_derived_battery_rows(
                    state,
                    db_tx,
                    db_overflow,
                    ts_ms,
                    Some(pkt.timestamp() as i64),
                    &sender_id,
                    &row_data_type,
                    first_value,
                    &payload_json,
                )
                .await;

                if let Some(prepared) = prepared {
                    emit_derived_loadcell_rows(
                        state,
                        db_tx,
                        db_overflow,
                        DerivedLoadcellSample {
                            ts_ms,
                            source_timestamp_ms: Some(pkt.timestamp() as i64),
                            sender_id: &sender_id,
                            sensor_id: &row_data_type,
                            raw_value: first_value,
                            payload_json: &payload_json,
                            receipt: live_receipt,
                        },
                        prepared,
                    )
                    .await;
                }
            }

            if let Some(speed_mps) =
                update_vehicle_speed_estimate(&row_data_type, ts_ms, &row_values)
            {
                emit_derived_vehicle_speed_row(
                    state,
                    db_tx,
                    db_overflow,
                    ts_ms,
                    Some(pkt.timestamp() as i64),
                    speed_mps,
                    &payload_json,
                )
                .await;
            }

            // The FC's attitude as an ENU quaternion and compass heading
            // (crate::vehicle_attitude); GPS_NAV rows give the watch's course fallback.
            if let Some(attitude) =
                crate::vehicle_attitude::observe(&row_data_type, &row_values, ts_ms)
            {
                emit_derived_values_row(
                    state,
                    db_tx,
                    db_overflow,
                    (ts_ms, Some(pkt.timestamp() as i64)),
                    (crate::vehicle_attitude::DATA_TYPE, &sender_id),
                    attitude.values(),
                    &payload_json,
                )
                .await;
            }

            let row = TelemetryRow::marked(ts_ms, row_data_type, sender_id.clone(), row_values);
            if crate::gps_fix::is_rocket_gps_type(&row.data_type) {
                crate::sd_download::fc::note_gps();
                crate::antenna::observe_source_gps(&row, crate::network_stamp::Stamp::of(&pkt));
            }
            out.push(row);
        }

        out
    } else {
        if should_persist_telemetry_sample(&data_type_str, &sender_id, ts_ms) {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: ts_ms,
                    source_timestamp_ms: Some(pkt.timestamp() as i64),
                    data_type: data_type_str.clone(),
                    sender_id: sender_id.clone(),
                    values_json: None,
                    payload_json,
                },
            )
            .await;
        }

        if pkt.data_type() == crate::telemetry_schema::data_type("HEARTBEAT") {
            return vec![TelemetryRow {
                timestamp_ms: ts_ms,
                data_type: data_type_str,
                sender_id,
                values: Vec::new(),
                over_range: 0,
                over_range_low: 0,
            }];
        }

        report_parse_error(
            state,
            &sender_id,
            &pkt.data_type().as_str(),
            "unable to decode telemetry payload as f32 values",
        );

        Vec::new()
    }
}

/// The receipt the live paths (load-cell captures, auto-tare, tank pressure)
/// judge `pkt` by: network time in the packet's time base, less the sender's
/// learned steady clock lag (`network_stamp::board_lag`).
pub(super) fn live_receipt(pkt: &Packet, ts_ms: i64) -> crate::gse::ValveReceipt {
    crate::gse::ValveReceipt {
        network_ms: crate::network_stamp::receipt_ms_for_packet(
            pkt,
            recording_network_utc_ms().unwrap_or(ts_ms),
        ),
        source_epoch: pkt.time_epoch(),
        monotonic_at: std::time::Instant::now(),
        simulation_ms: crate::simulation_clock_ms(),
    }
}

/// Known UTC data retains source age; receipt cannot turn a delayed network
/// batch into fresh independent tare observations. Unsynced boot clocks
/// retain receipt-time compatibility and PacketID dedup.
pub(super) fn tare_source_fresh(pkt: &Packet, tare_receipt: i64) -> bool {
    i64::try_from(pkt.timestamp()).ok().is_some_and(|source| {
        if source >= 1_577_836_800_000 && tare_receipt >= 1_577_836_800_000 {
            tare_receipt
                .checked_sub(source)
                .is_some_and(|age| (-100..=2000).contains(&age))
        } else {
            source >= 0
        }
    })
}

/// The FC's own FLIGHT_STATE, ahead of the required-boards gate and every
/// acceptance gate: it feeds the post-launch hold and is recorded whether or
/// not the station accepts it (an Aborted station accepts none), so a restart
/// can seed the hold from it (`fc_phase::seed`). Nothing else: the detailed
/// phase, notifications and the station's state follow later, as before.
async fn fc_flight_state_report(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: &Packet,
    sender_id: &str,
    receive_generation: u64,
) {
    if state.board_from_network_sender(sender_id) != Some(Board::FlightComputer) {
        return;
    }
    let Some(value) = pkt.data_as_u8().ok().and_then(|data| data.first().copied()) else {
        return;
    };
    let generation = crate::gse::automatic_generation(state);
    let self_echo = state.topology_router.get().is_some_and(|router| {
        router.sender_matches_hostname(pkt.sender(), router.hostname().as_ref())
    });
    if receive_generation != generation || self_echo {
        return;
    }
    state.fc_phase.note_report(value, generation);
    if let Some(write) = state.fc_phase.live_report_write(value) {
        queue_db_write(state, db_tx, db_overflow, write).await;
    }
}
