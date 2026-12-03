//! Starting the command proxy service and the command catalog.

use super::*;

pub(crate) fn start(state: Arc<crate::state::AppState>) -> Option<tokio::task::JoinHandle<()>> {
    let pairing = match Pairing::load() {
        Ok(Some(pairing)) => pairing,
        Ok(None) => {
            broker().lock().unwrap().status.reason="Pair this RRLS with the primary (Settings > Ground Station > Station pairing) for authenticated primary commands. Standalone hardware authority is unavailable.".into();
            return None;
        }
        Err(_) => {
            broker().lock().unwrap().status.reason =
                "Station pairing is invalid; primary commands are disabled.".into();
            return None;
        }
    };
    let pairing = Arc::new(pairing);
    let Some(mesh) = crate::rrls::settings_transport() else {
        let mut broker = broker().lock().unwrap();
        broker.status.paired = true;
        broker.status.reason =
            "Paired radio transport is unavailable; no command can be forwarded.".into();
        return None;
    };
    let role = { mesh.lock().unwrap().role };
    let mut runtime = Runtime::new(role);
    if role == Role::Primary && recovery::register(&runtime.admission).is_err() {
        log::error!("A primary proxy is already active; duplicate task was not started");
        return None;
    }
    if role == Role::Primary
        && state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        && let Err(error) = runtime.admission.begin()
    {
        log::error!("Restored recovery proxy closure failed: {error}");
        return None;
    }
    if runtime.peer(&pairing).is_err() {
        let mut broker = broker().lock().unwrap();
        broker.status.paired = true;
        broker.status.reason = "Authenticated primary control requires exactly one paired counterparty of the expected role.".into();
        return None;
    }
    let mut shutdown = state.shutdown_subscribe();
    Some(tokio::spawn(async move {
        let mut retained = if role == Role::Rrls {
            Some(retained_config::Worker::open(pairing.clone()))
        } else {
            None
        };
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut outbox = VecDeque::<([u8; 16], Vec<u8>)>::new();
        let mut query_attempts = 0u8;
        let mut last_query = None;
        let mut query_created_at = None;
        let mut previous_session = None;
        let mut readiness_reply: Option<
            tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
        > = None;
        let mut readiness_started = None::<std::time::Instant>;
        let mut readiness_phase = 0u8;
        let mut readiness_poll_at = None::<std::time::Instant>;
        let mut last_observe_refresh = None::<u64>;
        // RRLS: the last Capability or Result it verified, the copies of the
        // current observe refresh with the last copy's time and retry delay,
        // and the discovery schedule while it holds no capability.
        let mut last_exchange = None::<u64>;
        let mut refresh_copies = 0u8;
        let mut refresh_sent = None::<(u64, u64)>;
        let mut discovery_step = 0u8;
        let mut next_discovery = None::<u64>;
        // RRLS: the last request that timed out unconfirmed (id, contract
        // digest), so a signed result that arrives late still updates it.
        let mut unconfirmed = None::<([u8; 16], Vec<[u8; 16]>)>;

        loop {
            tokio::select! {_=shutdown.recv()=>break,_=tick.tick()=>{}}
            if let Some(retained) = &mut retained {
                retained.service().await;
            }
            let (now, view, frames) = {
                let mut mesh = mesh.lock().unwrap();
                let now = mesh.now();
                (
                    now,
                    mesh.command_proxy_transport(now),
                    (0..4)
                        .filter_map(|_| mesh.take_command_proxy())
                        .collect::<Vec<_>>(),
                )
            };
            if previous_session != view.map(|view| view.session) {
                previous_session = view.map(|view| view.session);
                if let Some(reply) = readiness_reply.take() {
                    let _ = reply.send(Err(
                        "Primary connection changed; request a new readiness check.".into(),
                    ));
                }
                if let Some(reply) = broker().lock().unwrap().readiness_request.take() {
                    let _ = reply.send(Err(
                        "Primary connection changed; request a new readiness check.".into(),
                    ));
                }
                readiness_phase = 0;
                query_attempts = 0;
                last_query = None;
                query_created_at = None;
                discovery_step = 0;
                next_discovery = None;
                last_observe_refresh = None;
                refresh_copies = 0;
                refresh_sent = None;
                unconfirmed = None;
                outbox.clear();
                invalidate_presentation(&state);
                let id = broker()
                    .lock()
                    .unwrap()
                    .pending
                    .as_ref()
                    .map(|pending| pending.id);
                if let Some(id) = id {
                    finish_pending(
                        id,
                        "unknown",
                        false,
                        Some(
                            "Primary connection changed; inspect actual state before retrying."
                                .into(),
                        ),
                    );
                }
            }
            runtime.connect(view);
            if runtime.synchronize_recovery() {
                outbox.clear();
                invalidate_presentation(&state);
            }
            let Some(view) = view else {
                let mut broker = broker().lock().unwrap();
                broker.status.paired = true;
                broker.status.connected = false;
                broker.status.available = false;
                broker.status.reason =
                    "Primary disconnected; standalone hardware authority is unavailable.".into();
                continue;
            };
            let received_at = std::time::Instant::now();
            for bytes in frames {
                if role == Role::Primary {
                    runtime.observation =
                        crate::primary_mirror::encode_control_observation(&state, 96);
                }
                let received =
                    runtime.receive(&pairing, view, crate::station_mode::local_mode(), &bytes);
                if role == Role::Primary && received.is_ok() {
                    mesh.lock().unwrap().note_verified_peer(now);
                }
                match received {
                    Ok(Received::Reply(bytes)) => {
                        if runtime.take_readiness_demand()
                            && let Err(error) =
                                crate::board_abort::request_paired_readiness_queries(&state)
                        {
                            log::debug!("Read-only readiness demand could not be queued: {error}");
                        }
                        if outbox.len() < 4 {
                            outbox.push_back((runtime.boot, bytes));
                        }
                    }
                    Ok(Received::Execute(request)) => {
                        let outcome = execute_primary(state.clone(), &request).await;
                        crate::primary_mirror::note_command_outcome(&state);
                        runtime.observation =
                            crate::primary_mirror::encode_control_observation(&state, 96);
                        log::info!(
                            "Primary paired request issuer={} actor={} operation={} outcome={:?}",
                            request.envelope.issuer,
                            request.actor,
                            operation_name(&request.operation),
                            outcome
                        );
                        if let Ok(reply) = runtime.finish(&pairing, request, outcome)
                            && outbox.len() < 4
                        {
                            outbox.push_back((runtime.boot, reply));
                        }
                    }
                    Ok(Received::Capability {
                        boot,
                        mode,
                        observation,
                    }) => {
                        if let Some(created) = query_created_at {
                            accept_presentation(
                                &state,
                                &observation,
                                elapsed_upper_bound(now, created),
                                boot,
                                view.session,
                            );
                        }
                        if let Some(created) = query_created_at
                            && let Some(retained) = &mut retained
                        {
                            retained.accepted_at(
                                mode,
                                boot,
                                &observation,
                                elapsed_upper_bound(now, created),
                                received_at,
                            );
                        }
                        debug_assert_ne!(boot, [0; 16]);
                        last_exchange = Some(now);
                        refresh_copies = 0;
                        refresh_sent = None;
                        discovery_step = 0;
                        next_discovery = None;
                        broker().lock().unwrap().status.primary_mode = Some(mode);
                        if readiness_phase == 4 {
                            readiness_phase = 0;
                        }
                        if readiness_reply.is_some() {
                            if !crate::primary_mirror::observation_has_board_guard(&observation) {
                                if let Some(reply) = readiness_reply.take() {
                                    let _=reply.send(Err("Primary software does not support verified board readiness. Update both stations; no Launch was sent.".into()));
                                }
                                readiness_phase = 0;
                            } else if readiness_phase == 1 {
                                readiness_phase = 2;
                                readiness_poll_at = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_millis(800),
                                );
                            } else if readiness_phase == 3 {
                                if let Some(reply) = readiness_reply.take() {
                                    let _ = reply.send(Ok(()));
                                }
                                readiness_phase = 0;
                            }
                        }
                    }
                    Ok(Received::Result {
                        boot,
                        request,
                        digest,
                        outcome,
                        observation,
                    }) => {
                        last_exchange = Some(now);
                        if unconfirmed.as_ref().is_some_and(|(id, digests)| {
                            *id == request && digests.contains(&digest)
                        }) {
                            unconfirmed = None;
                            note_late_result(request, &outcome);
                        }
                        let created =
                            broker()
                                .lock()
                                .unwrap()
                                .pending
                                .as_ref()
                                .and_then(|pending| {
                                    result_answers(pending, request, &digest)
                                        .then_some(pending.created_at)
                                });
                        if let Some(created) = created {
                            accept_presentation(
                                &state,
                                &observation,
                                elapsed_upper_bound(now, created),
                                boot,
                                view.session,
                            );
                            // Live observation is stamped BEFORE any persistence await:
                            // slow disk must never freshen proof/source authority.
                            // Mode comes only from this exact accepted capability boot.
                            if let Some((capability_boot, mode, _)) = runtime.capability
                                && capability_boot == boot
                                && let Some(retained) = &mut retained
                            {
                                retained.accepted_at(
                                    mode,
                                    boot,
                                    &observation,
                                    elapsed_upper_bound(now, created),
                                    received_at,
                                );
                            }
                            match outcome {
                                Outcome::Queued => {
                                    finish_pending(request, "accepted_by_primary", true, None)
                                }
                                _ => finish_pending(
                                    request,
                                    "rejected_by_primary",
                                    false,
                                    Some(format!("Primary refused request: {outcome:?}")),
                                ),
                            }
                        }
                    }
                    Ok(Received::Pending) => {}
                    // Invalid metadata never authorizes or refreshes anything,
                    // but say why, at most once per reason every 10 s: a silent
                    // rejection left RRLS commands unavailable with no trace.
                    Err(error) => note_rejected_frame(role, &error.to_string()),
                }
            }
            if role == Role::Rrls {
                if readiness_reply.is_none()
                    && let Some(request) = broker().lock().unwrap().readiness_request.take()
                {
                    readiness_reply = Some(request);
                    readiness_started = Some(std::time::Instant::now());
                    readiness_phase = 1;
                    runtime.query = None;
                    query_attempts = 0;
                    last_query = None;
                    query_created_at = None;
                }
                if readiness_reply.is_some()
                    && readiness_started
                        .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(4))
                {
                    if let Some(reply) = readiness_reply.take() {
                        let _=reply.send(Err("Primary readiness check was unsupported or timed out. Update both stations if needed; no Launch was sent.".into()));
                    }
                    readiness_phase = 4;
                    runtime.query = None;
                    query_attempts = 0;
                    last_query = None;
                    query_created_at = None;
                }
                if readiness_phase == 2
                    && readiness_poll_at.is_some_and(|at| std::time::Instant::now() >= at)
                {
                    readiness_phase = 3;
                    runtime.query = None;
                    query_attempts = 0;
                    last_query = None;
                    query_created_at = None;
                }
                if readiness_phase == 4 && runtime.capability.is_none() && query_attempts >= 3 {
                    // The readiness re-check went unanswered and no capability
                    // is held: ordinary discovery takes over.
                    readiness_phase = 0;
                }
                let mode = crate::station_mode::snapshot();
                let available = runtime.capability.is_some_and(|(_, primary, _)| {
                    mode.synchronized && mode.effective_mode == Some(primary)
                });
                {
                    let mut broker = broker().lock().unwrap();
                    broker.status.paired = true;
                    broker.status.connected = true;
                    broker.status.available = available;
                    broker.status.primary_mode = runtime.capability.map(|(_, mode, _)| mode);
                    broker.status.supported_commands =
                        runtime.capability.map_or_else(Vec::new, |(_, _, mask)| {
                            command_catalog()
                                .iter()
                                .enumerate()
                                .filter(|(index, _)| mask & (1u64 << index) != 0)
                                .map(|(_, name)| (*name).into())
                                .collect()
                        });
                    broker.status.reason=if available {"Requests are checked by the primary; device confirmation still requires actual telemetry."} else if runtime.capability.is_none() && discovery_step >= 3 {"The primary has not answered this RRLS's signed control query yet; discovery keeps retrying every few seconds."} else {"Waiting for signed primary control capability and matching current mode."}.into();
                }
                // Readiness checks keep their own bounded burst (at most three
                // queries 500 ms apart inside the 4 s readiness timeout).
                let readiness_query = matches!(readiness_phase, 1 | 3)
                    || (readiness_phase == 4 && runtime.capability.is_some());
                if readiness_query
                    && query_attempts < 3
                    && last_query.is_none_or(|last| now >= last && now - last >= 500)
                    && let Ok(query) = if readiness_phase == 1 {
                        runtime.query_for_readiness(&pairing, view, true)
                    } else if readiness_phase == 3 {
                        runtime.query_observe(&pairing, view)
                    } else {
                        runtime.query(&pairing, view)
                    }
                    && mesh.lock().unwrap().queue_command_proxy(&query, now)
                {
                    query_created_at.get_or_insert(now);
                    query_attempts += 1;
                    last_query = Some(now);
                }
                if !readiness_query
                    && runtime.capability.is_none()
                    && readiness_phase != 2
                    && next_discovery.is_none_or(|at| now >= at)
                {
                    if query_created_at.is_some_and(|created| {
                        now.checked_sub(created)
                            .is_none_or(|age| age >= DISCOVERY_NONCE_MS)
                    }) {
                        runtime.query = None;
                        query_created_at = None;
                    }
                    if let Ok(query) = runtime.query(&pairing, view)
                        && mesh.lock().unwrap().queue_command_proxy(&query, now)
                    {
                        query_created_at.get_or_insert(now);
                        last_query = Some(now);
                        next_discovery = Some(now.saturating_add(discovery_delay(discovery_step)));
                        discovery_step = discovery_step.saturating_add(1);
                    }
                }
                let idle = runtime.capability.is_some()
                    && readiness_reply.is_none()
                    && !matches!(readiness_phase, 1..=3)
                    && last_query != Some(now)
                    && broker().lock().unwrap().pending.is_none();
                let link_idle_direct = mesh.lock().unwrap().observation_refresh_allowed(now);
                let retry =
                    refresh_retry_due(now, refresh_copies, refresh_sent, link_idle_direct, idle);
                // A new refresh waits for the previous copy's reply window, so
                // retries and the next period never send back to back.
                let period = observe_refresh_period(now, last_exchange);
                if retry
                    || (observe_refresh_due(
                        now,
                        last_observe_refresh,
                        link_idle_direct,
                        idle,
                        period,
                    ) && refresh_sent.is_none_or(|(at, _)| {
                        now.checked_sub(at)
                            .is_none_or(|age| age >= REFRESH_REPLY_MS)
                    }))
                {
                    // Fresh nonce: an unanswered earlier query cannot be replayed.
                    runtime.query = None;
                    if let Ok(query) = runtime.query_observe(&pairing, view) {
                        if mesh.lock().unwrap().queue_command_proxy(&query, now) {
                            query_created_at = Some(now);
                            if !retry {
                                last_observe_refresh = Some(now);
                                refresh_copies = 0;
                            }
                            refresh_copies = refresh_copies.saturating_add(1);
                            refresh_sent = Some((now, refresh_retry_delay()));
                        } else {
                            runtime.query = None;
                        }
                    }
                }
                let pending = broker().lock().unwrap().pending.clone();
                if let Some(mut pending) = pending {
                    if pending.launch_origin.is_some_and(|origin| {
                        origin.local_revision != state.board_abort.abort_revision()
                    }) {
                        finish_pending(pending.id,"unknown",false,Some("A locally observed board Abort superseded the queued Launch. Check readiness and make a new explicit request.".into()));
                        continue;
                    }
                    let sequence_age = view.sequence.wrapping_sub(pending.sequence);
                    // Copies while the sealed sequence is fresh; the result may
                    // still arrive until the request's own timeout
                    // (LATE_REPLY_WINDOW), since a relayed round trip can
                    // outlast the sequence window.
                    if !available
                        || pending.session != view.session
                        || sequence_age > LATE_REPLY_WINDOW
                    {
                        finish_pending(pending.id,"unknown",false,Some("Primary response was not confirmed; inspect actual state before retrying.".into()));
                        // A lost reply ends only this request. The capability is
                        // still the primary's signed, fresh grant: dropping it here
                        // disabled every RRLS control after one lost reply and
                        // waited out a 30 s discovery cooldown on a busy channel.
                        if !available || pending.session != view.session {
                            invalidate_presentation(&state);
                            runtime.capability = None;
                            runtime.query = None;
                            query_attempts = 0;
                            last_query = None;
                            query_created_at = None;
                            discovery_step = 0;
                            next_discovery = None;
                        } else {
                            // Lost air, not a rejection: the primary refuses with a
                            // signed result, and a changed boot or mode arrives in
                            // its next Capability. Re-verify now, and let a late
                            // signed result still report this request's outcome.
                            unconfirmed = (!pending.copy_digests.is_empty())
                                .then(|| (pending.id, pending.copy_digests.clone()));
                            last_observe_refresh = None;
                            refresh_copies = 0;
                            refresh_sent = None;
                        }
                    } else if let Some(copy_sequence) =
                        request_copy_sequence(pending.sequence, view.sequence, pending.attempts)
                        && pending.last_sent.is_none_or(|last| {
                            now >= last
                                && now - last >= request_resend_delay(&pending.id, pending.attempts)
                        })
                    {
                        let required = match pending.operation {
                            Operation::Command(_) => crate::auth::Permission::SendCommands,
                            Operation::NetworkUtc(_) => crate::auth::Permission::SetSystemTime,
                        };
                        let authorized = state
                            .auth
                            .authorize_token(&state.auth_db, Some(&pending.token), required)
                            .await
                            .ok()
                            .is_some_and(|principal| {
                                !principal.anonymous
                                    && principal.username.as_deref().is_some_and(|name| {
                                        name.eq_ignore_ascii_case(&pending.actor)
                                    })
                                    && match &pending.operation {
                                        Operation::Command(name) => {
                                            principal.allows_command_name(name)
                                        }
                                        Operation::NetworkUtc(_) => {
                                            principal.permissions.set_system_time
                                        }
                                    }
                            });
                        if !authorized {
                            finish_revoked(&pending);
                            continue;
                        }
                        {
                            let Some(mode) = mode.effective_mode else {
                                continue;
                            };
                            let encoded = if pending.plumbing_origin_utc_ms.is_some() {
                                runtime.request_with_origins(
                                    &pairing,
                                    Transport {
                                        session: pending.session,
                                        sequence: copy_sequence,
                                    },
                                    mode,
                                    pending.id,
                                    pending.actor.clone(),
                                    pending.operation.clone(),
                                    pending.plumbing_origin_utc_ms,
                                    pending.launch_origin.map(|origin| origin.primary),
                                )
                            } else {
                                runtime.request(
                                    &pairing,
                                    Transport {
                                        session: pending.session,
                                        sequence: copy_sequence,
                                    },
                                    mode,
                                    pending.id,
                                    pending.actor.clone(),
                                    pending.operation.clone(),
                                )
                            };
                            match encoded {
                                Ok(bytes) => {
                                    if pending.copy_digests.len() < usize::from(REQUEST_COPIES) {
                                        pending.copy_digests.push(wire::contract_digest(&bytes));
                                    }
                                    pending.wire = Some(bytes);
                                }
                                Err(_) => {
                                    finish_pending(
                                        pending.id,
                                        "denied",
                                        false,
                                        Some("Primary control contract is unavailable.".into()),
                                    );
                                    continue;
                                }
                            }
                        }
                        if mesh
                            .lock()
                            .unwrap()
                            .queue_command_proxy(pending.wire.as_ref().unwrap(), now)
                        {
                            pending.attempts += 1;
                            pending.last_sent = Some(now);
                        }
                        let mut broker = broker().lock().unwrap();
                        if broker
                            .pending
                            .as_ref()
                            .is_some_and(|original| original.id == pending.id)
                        {
                            broker.pending = Some(pending);
                        }
                    }
                }
            }
            if role == Role::Primary {
                let boot = runtime.admission.boot();
                outbox.retain(|(created_boot, _)| *created_boot == boot);
            }
            if let Some((_, bytes)) = outbox.front()
                && mesh.lock().unwrap().queue_command_proxy(bytes, now)
            {
                outbox.pop_front();
            }
        }
        invalidate_presentation(&state);
        let id = broker()
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .map(|pending| pending.id);
        if let Some(id) = id {
            finish_pending(
                id,
                "unknown",
                false,
                Some("Station shut down before primary confirmation.".into()),
            );
        }
        if let Some(retained) = retained {
            retained.shutdown().await;
        }
    }))
}
// Application protocol catalog, independent of this executable's feature set.
// Append only: bit positions are fixed for the host control protocol version.
// A retired command keeps its slot as "Retired:<name>", which no command
// deserializes to, so its bit is never supported or enabled again.
pub(crate) fn command_catalog() -> &'static [&'static str] {
    &[
        "Postinit",
        "Launch",
        "Dump",
        "Abort",
        "NormallyOpen",
        "Pilot",
        "Igniter",
        "IgniterSequence",
        "RetractPlumbing",
        "Nitrogen",
        "NitrogenClose",
        "Nitrous",
        "NitrousClose",
        "ResetSim",
        "ContinueFillSequence",
        "Retired:MonitorAltitude",
        "Retired:RevokeMonitorAltitude",
        "Retired:ConsecutiveSamples",
        "Retired:RevokeConsecutiveSamples",
        "Retired:ResetFailures",
        "Retired:RevokeResetFailures",
        "Retired:ValidateMeasms",
        "Retired:RevokeValidateMeasms",
        "GroundStationLaunch",
        "ToggleButtonInterlock",
        "ToggleGroundStationControl",
        "ToggleLaunchInterlock",
        "TogglePhysicalLaunchMode",
        "ToggleAvBayUnderglow",
        "ToggleFlightBuzzer",
        "ResetLaunchLatch",
        "ResetFlightState",
        "DeployParachute",
        "ExpandParachute",
        "Retired:EvaluationAbort",
        "ReinitSensors",
        "ReinitBarometer",
        "ReinitIMU",
        "DisableIMU",
        "AdvanceFlightState",
        "RewindFlightState",
        "Retired:AbortAfter100",
        "Retired:AbortAfter40",
        "Retired:AbortAfter250",
        "Retired:ReinitAfter15",
        "Retired:ReinitAfter30",
        "Retired:ReinitAfter50",
        "StartFill",
        "PauseFill",
        "CancelFill",
        "ValveSelfTest",
        "NitrogenTest",
        "Turbocharge",
        "TogglePlumbingDelayInterlock",
        "ToggleChecklistInterlock",
        "ToggleSupplyInterlock",
        "ToggleBoardStateProofInterlock",
        "ClearGseAbort",
        "KalmanStop",
        "KalmanReset",
        "KalmanStart",
    ]
}
/// Proxy-only operations: catalog entries that are primary HTTP actions rather
/// than telemetry commands. Each runs the same primary-side checks as its
/// local endpoint and is authorized by the command that endpoint checks.
pub(crate) fn proxy_only_operation(name: &str) -> Option<&'static str> {
    match name {
        // `/api/gse/abort/clear` is authorized by ValveSelfTest.
        "ClearGseAbort" => Some("ValveSelfTest"),
        _ => None,
    }
}
/// The command name whose account permission authorizes `name`.
pub(crate) fn permission_name(name: &str) -> &str {
    proxy_only_operation(name).unwrap_or(name)
}
pub(super) fn supported_commands_mask() -> u64 {
    command_catalog()
        .iter()
        .enumerate()
        .filter(|(_, name)| {
            proxy_only_operation(name).is_some()
                || serde_json::from_value::<crate::types::TelemetryCommand>(
                    serde_json::Value::String((**name).into()),
                )
                .is_ok()
        })
        .fold(0, |mask, (index, _)| mask | (1u64 << index))
}
pub(super) fn supported_commands_mask_for_peer(launch_origin_supported: bool) -> u64 {
    let mut mask = supported_commands_mask();
    if !launch_origin_supported {
        for (index, name) in command_catalog().iter().enumerate() {
            if matches!(
                *name,
                "Launch" | "GroundStationLaunch" | "AdvanceFlightState" | "RewindFlightState"
            ) {
                mask &= !(1u64 << index);
            }
        }
    }
    mask
}
