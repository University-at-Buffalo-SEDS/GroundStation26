//! Motion origins and stamps, scheduling, motion packets and drive/motion queries.

use super::*;

pub(crate) fn capture_motion_origin(
    state: &AppState,
    command: &crate::types::TelemetryCommand,
) -> Option<MotionOrigin> {
    if !matches!(command, crate::types::TelemetryCommand::RetractPlumbing) {
        return None;
    }
    // Freeze the selected-mode context before the existing SDK clock call.
    // A mode commit while that call waits must invalidate this original intent.
    let revision = state.plumbing_drive.inner.lock().unwrap().desired.revision;
    let router = state.topology_router.get();
    let stamp = router.and_then(|r| crate::system_clock::required_control_network_stamp(r).ok());
    let source_ms = stamp.map(|s| s.ms as u64);
    Some(MotionOrigin {
        source_ms,
        source_epoch: stamp
            .map_or_else(|| router.map_or(0, |r| r.network_time_epoch()), |s| s.epoch),
        fallback_ms: source_ms.unwrap_or_else(crate::telemetry_task::get_current_timestamp_ms),
        revision,
        backend: state.plumbing_drive.issuer,
    })
}
pub(crate) fn capture_remote_motion_origin(state: &AppState, source_ms: u64) -> MotionOrigin {
    let revision = state.plumbing_drive.inner.lock().unwrap().desired.revision;
    // A proxied station stamp is in the network's current time base.
    MotionOrigin {
        source_ms: Some(source_ms),
        source_epoch: state
            .topology_router
            .get()
            .map_or(0, |r| r.network_time_epoch()),
        fallback_ms: source_ms,
        revision,
        backend: state.plumbing_drive.issuer,
    }
}
/// Prepare original motion provenance outside final Stop/board admission.
/// Settings publish their busy flag under the shared RAM admission boundary.
pub(super) fn motion_stamp(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
) -> Result<crate::network_stamp::Stamp, String> {
    let fallback = crate::system_clock::control_packet_stamp(router);
    let stamp = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        motion_ready_inner(state, &inner)?;
        let explicit = inner.desired.revision != 0 || inner.desired.mode != 0 || inner.durable;
        if let Some(context) = origin {
            if context.backend != state.plumbing_drive.issuer
                || context.revision != inner.desired.revision
            {
                return Err(
                    "Drive changed after this motion was requested; submit a fresh motion command."
                        .into(),
                );
            }
        } else if explicit {
            return Err("This motion lacks original drive context; use an updated primary or recovery station and submit a fresh command.".into());
        }
        let stamp = origin
            .and_then(|context| {
                context
                    .source_ms
                    .map(|ms| crate::network_stamp::Stamp::new(context.source_epoch, ms as i64))
            })
            .or_else(|| {
                (!explicit).then(|| {
                    origin.map_or(fallback, |context| {
                        crate::network_stamp::Stamp::new(
                            context.source_epoch,
                            context.fallback_ms as i64,
                        )
                    })
                })
            })
            .ok_or("Original network UTC is required for the selected drive.")?;
        // Ordered and aged as network stamps (epoch, timestamp), so a motion
        // after a network clock step back is newer than the drive selection.
        if explicit
            && (stamp <= inner.desired.source()
                || !crate::network_stamp::is_fresh_on(router, stamp, REQUEST_TTL, 1_000))
        {
            return Err(
                "Motion predates the drive selection or has expired; submit a fresh command."
                    .into(),
            );
        }
        stamp
    };
    Ok(stamp)
}
pub(crate) fn validated_motion_stamp(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
) -> Result<u64, String> {
    motion_stamp(state, router, origin).map(|stamp| stamp.ms as u64)
}
pub(crate) fn validate_motion_origin(
    state: &AppState,
    origin: Option<MotionOrigin>,
) -> Result<(), String> {
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable for plumbing motion")?;
    motion_stamp(state, router, origin).map(|_| ())
}
pub(super) struct MotionWorkerReservation(pub(super) Arc<AppState>);
impl Drop for MotionWorkerReservation {
    fn drop(&mut self) {
        self.0.plumbing_drive.motion_journal.finish();
        self.0.board_abort.changed.notify_one();
    }
}
/// Scheduling is bounded RAM admission. Only the owned blocking worker writes
/// the journal, and durable readback precedes any SDK motion ownership.
pub(crate) fn schedule_motion_under_dispatch(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
    logged: bool,
    ticket: crate::gse::LaunchAdmission,
) -> Result<(), String> {
    let handle = tokio::runtime::Handle::try_current().map_err(|_| "Motion worker unavailable")?;
    let source = motion_stamp(state, router, origin)?;
    let (mode, mode_revision, boot, epoch) = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        let proof = inner
            .motion_observed
            .as_ref()
            .filter(|row| {
                row.after.wall.elapsed().as_millis()
                    <= crate::sim_freshness::wall_ms(FRESH_MS) as u128
                    && row.generation == crate::gse::automatic_generation(state)
                    && row.mode_revision == inner.desired.revision
                    && row.value.setting.ready()
                    && !row.value.setting.busy
                    && row.value.setting.mode.map(|m| m as u8) == Some(inner.desired.mode)
            })
            .ok_or("Refreshing actuator retraction status; try again shortly.")?;
        (
            inner.desired.mode,
            inner.desired.revision,
            proof.value.setting.generation,
            proof.value.setting.epoch,
        )
    };
    let safe = crate::board_recovery::actuator_cached_motion_safe_proof(state)
        .filter(|proof| {
            proof.boot == boot
                && proof.epoch == epoch
                && match mode {
                    0 => proof.outputs & !16 == 0,
                    2 => proof.outputs == 0,
                    _ => false,
                }
        })
        .ok_or("Fresh same-boot actuator safe-state proof is required before retraction.")?;
    let (generation, manual_epoch, observed_manual_epoch) = ticket.original_ownership();
    let record = motion_journal::Record {
        version: 1,
        original_utc_ms: source.ms as u64,
        original_epoch: source.epoch,
        mode,
        mode_revision,
        boot: safe.boot,
        epoch: safe.epoch,
        generation,
        manual_epoch,
        observed_manual_epoch,
    };
    let origin = origin.or(Some(MotionOrigin {
        source_ms: Some(source.ms as u64),
        source_epoch: source.epoch,
        fallback_ms: source.ms as u64,
        revision: mode_revision,
        backend: state.plumbing_drive.issuer,
    }));
    if !record.valid() {
        return Err("Retraction requires finite original UTC, identity and Stop epochs".into());
    }
    if !crate::gse::reserve_plumbing_worker_under_dispatch(state, ticket, || {
        state.plumbing_drive.motion_journal.reserve()
    }) {
        return Err("Retraction journal is closed/busy or original admission changed. Inspect status before an explicit retry.".into());
    }
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        inner.retract_failure = None;
        inner.retract_sent = None;
    }
    let state = state.clone();
    let reservation = MotionWorkerReservation(state.clone());
    handle.spawn_blocking(move || {
        let _reservation = reservation;
        let result = (|| -> Result<(),String> {
            let _claim = crate::gse::claim_operator_dispatch(&state,generation)
                .ok_or("Recovery closed admission before the retraction worker started")?;
            crate::gse::with_motion_context(&state,ticket,||()).map_err(str::to_owned)?;
            state.plumbing_drive.motion_journal.write_pending(&record)?;
            let router=state.topology_router.get().ok_or("Telemetry router unavailable")?;
            // Sender, clock/schema lookup, endpoints, allocation and Packet ID
            // are prepared outside every final Stop/board admission mutex.
            let prepared = prepare_motion_packet(&state,router,origin,logged)?;
            if prepared.packet.timestamp()!=record.original_utc_ms || prepared.packet.time_epoch()!=record.original_epoch {
                return Err("Original retraction timestamp changed; no motion sent".into());
            }
            let deadline = prepared.deadline;
            #[cfg(test)]
            crate::gse::nonwaiting_admission_tests::record_prepared_packet(&state, &prepared.packet);
            let mut queued = router.prepare_tx_queue(prepared.packet)
                .map_err(|failure| format!("Motion preparation refused: {}", failure.error))?;
            let retry_started = Instant::now();
            let retry_budget = std::time::Duration::from_millis(100);
            let blocked = crate::telemetry_schema::types::ABORT;
            let mut first_attempt = true;
            loop {
                if Instant::now() > deadline {
                    return Err("Original retraction deadline expired; no motion sent".into());
                }
                let attempt: Result<Result<(), sedsnet::router::TryQueuedPacketError>, String> = crate::gse::with_prepared_motion_admission(&state,ticket,first_attempt,|| {
                    if state.local_flight_state_snapshot() as u8 >= 7 {
                        return Err("Launch superseded the retraction worker; no motion sent".into());
                    }
                    {
                        let inner=state.plumbing_drive.inner.lock().unwrap();
                        if inner.desired.revision!=record.mode_revision || inner.desired.mode!=record.mode
                            ||inner.settings_busy||inner.pending_setting.is_some()||inner.storage_error.is_some()
                            ||Instant::now()>deadline
                        {return Err("Original drive context expired before SDK admission; no motion sent".into());}
                    }
                    #[cfg(test)]
                    if let Some(error) = http_tests::injected_motion_admission_refusal(&state) {
                        return Ok(Err(error));
                    }
                    Ok(router.try_tx_queue_unless_pending_reliable_type(&mut queued, blocked))
                }).map_err(str::to_owned)?;
                first_attempt = false;
                match attempt? {
                    Ok(()) => break,
                    Err(contention @ (sedsnet::router::TryQueuedPacketError::CoreBusy
                        | sedsnet::router::TryQueuedPacketError::SchemaBusy)) => {
                        #[cfg(test)]
                        if contention == sedsnet::router::TryQueuedPacketError::CoreBusy {
                            crate::gse::motion_core_busy_refused_for_test(&state);
                        }
                        let remaining = retry_budget.checked_sub(retry_started.elapsed())
                            .and_then(|budget| deadline.checked_duration_since(Instant::now()).map(|life| budget.min(life)))
                            .filter(|left| !left.is_zero())
                            .ok_or_else(|| format!("Motion SDK admission remained {contention:?} through the original contention budget; no SDK owner was created"))?;
                        // All dispatch/board/Stop guards were dropped above.
                        // Retain THIS exact prepared Packet, identity and ticket.
                        std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
                    }
                    Err(error) => return Err(format!("Motion SDK admission refused: {error:?}; no SDK owner was created")),
                }
            }
            {
                let mut inner=state.plumbing_drive.inner.lock().unwrap();
                if record.original() > inner.last_motion() {
                    inner.last_motion_stamp=record.original_utc_ms;
                    inner.last_motion_epoch=record.original_epoch;
                }
                inner.retract_sent=Some(RetractSent{at:Instant::now(),mode:record.mode,
                    mode_revision:record.mode_revision,generation:record.generation});
            }
            crate::telemetry_task::flush_command_tx(router,"Durable original retraction intent");
            schedule_post_motion_queries(state.clone(),record.clone());
            Ok(())
        })();
        if let Err(error)=result {
            state.plumbing_drive.inner.lock().unwrap().retract_failure =
                Some(RetractFailure { at: Instant::now(), message: format!("Retraction was not sent: {error}") });
            crate::web::emit_notification_warning(&state,format!("Retraction was not confirmed: {error}. Launch remains inhibited; inspect status before an explicit retry."));
        }
    });
    Ok(())
}
/// At most two read-only observations per admitted original intent. No lease
/// survives either sleep, and neither a reply nor an estimate queues motion.
pub(super) fn schedule_post_motion_queries(state: Arc<AppState>, record: motion_journal::Record) {
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.post_motion_query_record.as_ref() == Some(&record) {
            return;
        }
        inner.post_motion_query_record = Some(record.clone());
    }
    tokio::spawn(async move {
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if !post_motion_query_current(&state, &record) {
                return;
            }
            let Some(_claim) = crate::gse::claim_operator_dispatch(&state, record.generation)
            else {
                return;
            };
            if !post_motion_query_current(&state, &record) {
                return;
            }
            let _ = request_motion_query(&state);
        }
    });
}
pub(super) fn post_motion_query_current(state: &AppState, record: &motion_journal::Record) -> bool {
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
        || record.generation != crate::gse::automatic_generation(state)
        || record.manual_epoch != state.manual_abort_intent.epoch()
        || record.observed_manual_epoch != state.deferred_abort.manual_epoch()
        || crate::gse::manual_stop_pending(state)
    {
        return false;
    }
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.post_motion_query_record.as_ref() == Some(record)
        && inner.desired.revision == record.mode_revision
        && inner.desired.mode == record.mode
        && !inner.settings_busy
        && inner.pending_setting.is_none()
        && inner.storage_error.is_none()
}
pub(super) struct PreparedMotion {
    pub(super) packet: Packet,
    pub(super) deadline: Instant,
}
pub(super) fn prepare_motion_packet(
    state: &AppState,
    router: &sedsnet::router::Router,
    origin: Option<MotionOrigin>,
    logged: bool,
) -> Result<PreparedMotion, String> {
    let stamp = motion_stamp(state, router, origin)?;
    // Its age on the network clock, translated across any step.
    let age = match crate::network_stamp::age_on(router, stamp) {
        sedsnet::timesync::NetworkStampAge::Age(age) => age,
        sedsnet::timesync::NetworkStampAge::NewerEpoch { since_ms } => since_ms as i64,
        _ => i64::MAX,
    };
    if stamp.ms <= 0 || age > REQUEST_TTL as i64 || age < -1_000 {
        return Err("Original retraction UTC expired; submit a fresh explicit request".into());
    }
    let kind = crate::telemetry_schema::data_type("ACTUATOR_COMMAND");
    let endpoints: Arc<[sedsnet::config::DataEndpoint]> = if logged {
        sedsnet::endpoints_from_datatype(kind)
    } else {
        Arc::from([
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
        ])
    };
    let packet = Packet::new(
        kind,
        &endpoints,
        &router.sender(),
        stamp.ms as u64,
        Arc::from([crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8]),
    )
    .map_err(|e| e.to_string())?
    .with_time_epoch(stamp.epoch);
    let remaining = REQUEST_TTL.saturating_sub(age.max(0) as u64);
    Ok(PreparedMotion {
        packet,
        deadline: Instant::now() + std::time::Duration::from_millis(remaining),
    })
}
pub(super) fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":message.into()}))).into_response()
}
pub(super) fn primary(state: &AppState) -> bool {
    !crate::rrls::is_rrls()
        && state
            .topology_router
            .get()
            .is_some_and(|r| r.sender().as_ref() == "GS")
}
pub(super) fn fresh(state: &AppState, observation: &Observation) -> bool {
    observation.recovery_generation == crate::gse::automatic_generation(state)
        && observation.after.age().is_some_and(|age| age <= FRESH_MS)
        && !matches!(observation.value.generation, 0 | u64::MAX)
        && !matches!(observation.value.epoch, 0 | u32::MAX)
}
pub(super) fn configuration_state(state: &AppState) -> bool {
    matches!(
        state.local_flight_state_snapshot(),
        FlightState::Startup | FlightState::Idle
    )
}
pub(super) fn view(state: &AppState, commands: bool) -> Value {
    let is_primary = primary(state);
    let idle = configuration_state(state);
    let proof = crate::board_recovery::actuator_configuration_proof(state);
    let retraction = retraction_gate(state);
    let history_fault = state.plumbing_drive.motion_journal.fault_context();
    let inner = state.plumbing_drive.inner.lock().unwrap();
    let observed = inner.observed.as_ref();
    let valid = observed.is_some_and(|row| fresh(state, row));
    let board = observed.map(|row| {let s=row.value;json!({
        "mode":s.mode.map(Mode::name),"generation":format!("{:016x}",s.generation),"epoch":s.epoch,
        "fresh":fresh(state,row),"ready":s.ready(),"age_ms":row.after.age(),"result":s.result_name(),"busy":s.busy,
        "active_action":(["none","retract","extend"][s.active_action as usize]),"remaining_ms":s.remaining_ms,
        "capabilities":{"stepper":s.capabilities&1!=0,"h_bridge":false,"auxiliary":s.capabilities&4!=0,"extend":false}
    })});
    let blocked_reason = if !is_primary {
        Some("Change drives from the primary GroundStation.")
    } else if !commands {
        Some("Fill-line control permission is required.")
    } else if !idle {
        Some("Drive selection is available in Startup or Idle.")
    } else if inner.storage_error.is_some() {
        Some("Saved drive settings require repair.")
    } else if !valid {
        Some("Waiting for fresh actuator drive readback.")
    } else if proof.is_none_or(|p| {
        observed.is_none_or(|r| p.boot != r.value.generation || p.epoch != r.value.epoch)
    }) {
        Some("Waiting for matching actuator state and output readback.")
    } else if proof.is_some_and(|p| p.outputs & !16 != 0) {
        Some("Switch off actuator outputs before changing drives.")
    } else if inner.settings_busy || observed.is_some_and(|row| row.value.busy) {
        Some("Wait for the drive to stop before changing modes.")
    } else if observed.is_none_or(|row| !matches!(row.value.result, 0 | 6)) {
        Some("Actuator drive settings are unavailable.")
    } else {
        None
    };
    json!({"primary":is_primary,"can_configure":blocked_reason.is_none(),"blocked_reason":blocked_reason,
        "backend_instance":format!("{:016x}",state.plumbing_drive.issuer),"reset_epoch":format!("{:016x}",crate::gse::automatic_generation(state)),
        "desired":{"mode":Mode::decode(inner.desired.mode).map(Mode::name),"revision":inner.desired.revision,"durable":inner.durable},
        "board":board,"pending":inner.pending_setting.is_some()||!valid||observed.is_none_or(|row|!row.value.ready()||row.value.mode.map(|m|m as u8)!=Some(inner.desired.mode)),
        "retraction_interlock":retraction,
        "retraction_history_fault":history_fault,
        "motion":motion_view(state,&inner),
        "apply":set_resend::view(&inner),
        "settings_inflight":inner.settings_busy,"message":inner.storage_error.as_ref().unwrap_or(&inner.message)})
}
/// Shared UI/background read-only drive query. Preserve the original nonce
/// and receipt clock; an unanswered request is never re-dated or replaced.
pub(crate) fn request_drive_query(state: &AppState) -> Result<(), String> {
    if !primary(state) {
        return Err("Drive queries require the current primary GS.".into());
    }
    {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        // A drive SET awaiting its reply pauses the query: that reply is the
        // readback (set_resend).
        if inner.settings_busy
            || inner
                .set_track
                .as_ref()
                .is_some_and(|track| track.in_flight())
            || inner.requests.back().is_some_and(|context| {
                context
                    .sent
                    .age()
                    .is_some_and(|age| age < 1_000 || (!context.complete && age <= REQUEST_TTL))
            })
        {
            return Ok(());
        }
    }
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    queue(
        state,
        Request {
            mode: None,
            nonce: rand::random::<u64>().max(1),
            generation: 0,
            epoch: 0,
            issuer: state.plumbing_drive.issuer,
        },
        crate::system_clock::control_packet_stamp(router),
    )
}
/// Nonce-correlated read-only observation, shared by background refresh and
/// explicit readiness checks. A failed/legacy peer never becomes ready.
pub(crate) fn request_motion_query(state: &AppState) -> Result<(), String> {
    if !primary(state) {
        return Err("Motion provenance checks require the primary GS".into());
    }
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let nonce = rand::random::<u64>().max(1);
    let payload =
        motion_wire::query(nonce, state.plumbing_drive.issuer).ok_or("Invalid motion query")?;
    let stamp = crate::system_clock::control_packet_timestamp_ms(router);
    let packet = Packet::new(
        crate::telemetry_schema::data_type(REQUEST_TYPE),
        &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
        &router.sender(),
        stamp,
        Arc::from(payload),
    )
    .map_err(|e| e.to_string())?;
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        // It shares the drive SET's Ordered stream; a drive change happens
        // only with the fill drive idle (set_resend).
        if inner
            .set_track
            .as_ref()
            .is_some_and(|track| track.in_flight())
        {
            return Ok(());
        }
        if inner.motion_queries.back().is_some_and(|q| {
            q.sent.age().is_some_and(|age| {
                age < 1_000
                    || (!q.complete
                        && age <= REQUEST_TTL
                        && q.mode_revision == inner.desired.revision
                        && q.generation == crate::gse::automatic_generation(state))
            })
        }) {
            return Ok(());
        }
        if inner.motion_queries.len() >= 4 {
            inner.motion_queries.pop_front();
        }
        let mode_revision = inner.desired.revision;
        inner.motion_queries.push_back(MotionQuery {
            nonce,
            sent: Moment::now(),
            complete: false,
            generation: crate::gse::automatic_generation(state),
            mode_revision,
        });
    }
    if let Err(error) = router.tx_queue(packet) {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .motion_queries
            .retain(|q| q.nonce != nonce);
        return Err(error.to_string());
    }
    Ok(())
}
/// Margin after the actuator's reported remaining motion time during which
/// a retraction still counts as running (its completion report, sent once,
/// may take one report period plus transit).
pub(super) const RETRACT_ACTIVE_MARGIN_MS: u64 = 3_000;
/// The actuator reports an accepted retraction still running: its motion
/// status said busy with the retract action, and the remaining time it then
/// reported (the auxiliary drive's timed 25 s move) has not yet run out.
/// The plumbing report says "retracted" only once that move completes, so
/// without this the station would show an accepted, running retraction as
/// unconfirmed and then not triggered. This is display and pending-intent
/// retention only: it never confirms a retraction or admits Launch.
pub(crate) fn retract_motion_active(state: &AppState) -> bool {
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.motion_observed.as_ref().is_some_and(|row| {
        retract_row_active(
            row,
            generation,
            inner.desired.revision,
            row.received.elapsed(),
        )
    })
}
/// A fresh motion status reports the accepted retraction COMPLETED.
pub(crate) fn retract_motion_completed(state: &AppState) -> bool {
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    inner.motion_observed.as_ref().is_some_and(|row| {
        row.generation == generation
            && row.mode_revision == inner.desired.revision
            && row.value.completed_retract()
            && row.received.elapsed().as_millis() <= u128::from(gse_sequence::VALVE_REPORT_FRESH_MS)
    })
}
/// How long a retraction that never reached the actuator shows as failed.
pub(super) const RETRACT_FAILURE_SHOWN_MS: u128 = 60_000;
/// The auxiliary drive's timed retraction move (the actuator's
/// FILL_DURATION_MS). A retraction the station sent with no actuator motion
/// report is shown running for this long, then unconfirmed.
pub(super) const RETRACT_MOVE_MS: u32 = wire::TIMED_MOVE_MS;
/// The stepper (main) drive's retraction move: PLUMBING_RETRACT_STEPS
/// (200000 x 100) at PLUMBING_RETRACT_STEP_PERIOD_US (30 us). The actuator
/// reports the plumbing retracted when this move starts, so that report
/// does not end a stepper retraction the station sent within this time.
pub(super) const STEPPER_RETRACT_MOVE_MS: u32 = 600_000;
