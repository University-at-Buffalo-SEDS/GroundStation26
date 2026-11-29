//! Motion readiness, drive sync, change blocks and history faults.

use super::*;

pub(super) fn motion_ready_inner(state: &AppState, inner: &Inner) -> Result<(), String> {
    if inner.settings_busy || inner.pending_setting.is_some() || inner.storage_error.is_some() {
        return Err("Drive configuration is not ready.".into());
    }
    if inner.desired.mode == 0
        && inner.desired.revision == 0
        && !inner.durable
        && inner.observed.is_none()
    {
        return Ok(());
    }
    let observed = inner
        .observed
        .as_ref()
        .filter(|row| fresh(state, row))
        .ok_or("Fresh actuator drive readback is required.")?;
    if !observed.value.ready() {
        return Err(format!(
            "Actuator drive is not ready ({}). Check drive settings.",
            observed.value.result_name()
        ));
    }
    if observed.value.busy {
        let action = ["idle", "retracting", "extending"][observed.value.active_action as usize];
        return Err(format!(
            "Actuator is {action} ({} ms remaining). Wait for it to stop.",
            observed.value.remaining_ms
        ));
    }
    if observed.value.mode.map(|mode| mode as u8) != Some(inner.desired.mode) {
        let label = |mode| match mode {
            Some(Mode::Stepper) => "Stepper",
            Some(Mode::Auxiliary) => "Auxiliary",
            Some(Mode::HBridge) => "H-bridge",
            None => "unknown drive",
        };
        return Err(format!(
            "Actuator drive config is out of sync: the actuator reports {}; the station selected {}. \
            The station re-applies its saved drive automatically in Startup or Idle; a drive the station never saved is shown \
            as a conflict under Board config sync.",
            label(observed.value.mode),
            label(Mode::decode(inner.desired.mode))
        ));
    }
    Ok(())
}
/// What the board config resync needs from the drive readback.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DriveSync {
    /// The station saved a selection (otherwise there is nothing to resync).
    pub(crate) managed: bool,
    pub(crate) desired_mode: u8,
    /// Request time of the station's latest write of the saved selection.
    pub(crate) desired_source_ms: u64,
    /// A station drive change is in flight (settings worker or unconfirmed SET).
    pub(crate) pending: bool,
    /// Fresh actuator readback: (result, mode, setting identity, boot, busy).
    pub(crate) board: Option<(u8, Option<Mode>, u16, u64, bool)>,
}
pub(crate) fn drive_sync(state: &AppState) -> DriveSync {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    DriveSync {
        managed: inner.desired.revision != 0 || inner.durable,
        desired_mode: inner.desired.mode,
        desired_source_ms: inner.desired.source_ms,
        pending: inner.settings_busy || inner.pending_setting.is_some(),
        board: inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .map(|row| {
                let v = row.value;
                (v.result, v.mode, v.setting_id, v.generation, v.busy)
            }),
    }
}
pub(crate) fn mode_label(mode: u8) -> &'static str {
    match Mode::decode(mode) {
        Some(Mode::Stepper) => "stepper",
        Some(Mode::HBridge) => "H-bridge",
        Some(Mode::Auxiliary) => "auxiliary",
        None => "unknown",
    }
}
/// Why the station cannot re-apply its saved drive now, or None. The same
/// conditions as an operator drive change, except that switching a
/// stepper-default actuator back to the saved auxiliary drive releases the
/// idle stepper's holding torque (the operator approved that release when
/// saving auxiliary; a wiped or defaulted actuator energizes it at boot).
pub(crate) fn resync_block_reason(state: &AppState) -> Option<String> {
    change_block_reason(state, None, false, false)
}
/// The drive-change gates for a resync (`mode` None: the saved drive) or a
/// re-send of a tracked change (`own`: its own pending SET does not block
/// it; `release`: the operator approved releasing the stepper's holding
/// torque for it).
pub(super) fn change_block_reason(
    state: &AppState,
    mode: Option<Mode>,
    release: bool,
    own: bool,
) -> Option<String> {
    if let Some(reason) = change_state_block(state) {
        return Some(reason);
    }
    let proof = crate::board_recovery::actuator_configuration_proof(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.settings_busy || (!own && inner.pending_setting.is_some()) {
        return Some("A drive change is already in progress.".into());
    }
    let Some(row) = inner.observed.as_ref().filter(|row| fresh(state, row)) else {
        return Some("Waiting for fresh actuator drive readback.".into());
    };
    let current = row.value;
    if current.busy {
        return Some("Deferred: the fill drive is moving.".into());
    }
    let Some(proof) = proof else {
        return Some("Waiting for fresh actuator Startup/Idle and output readback.".into());
    };
    if proof.boot != current.generation || proof.epoch != current.epoch {
        return Some("Waiting for matching actuator state and drive readback.".into());
    }
    let Some(mode) = mode.or_else(|| Mode::decode(inner.desired.mode)) else {
        return Some("Saved drive selection is unsupported.".into());
    };
    if !mode.supported(current.capabilities) {
        return Some("The saved drive is unavailable on this actuator.".into());
    }
    let release = mode == Mode::Auxiliary
        && current.mode != Some(Mode::Auxiliary)
        && (release || current.mode == Some(Mode::Stepper));
    if proof.outputs & !16 != 0 || (proof.outputs & 16 != 0 && !release) {
        return Some("Deferred: actuator outputs are on.".into());
    }
    None
}
/// The station-side drive-change gates that need no actuator readback.
pub(super) fn change_state_block(state: &AppState) -> Option<String> {
    if crate::rrls::is_rrls() || !primary(state) {
        return Some("Only the primary GroundStation re-applies drive settings.".into());
    }
    if !configuration_state(state) {
        return Some(format!(
            "Deferred: drive settings change only in Startup or Idle (station is in {:?}).",
            state.local_flight_state_snapshot()
        ));
    }
    if state.plumbing_drive.motion_journal.pending() || retract_motion_active(state) {
        return Some("Deferred: a retraction is in progress.".into());
    }
    if crate::gse::manual_stop_pending(state) {
        return Some("Deferred: a manual Stop is pending.".into());
    }
    if state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .storage_error
        .is_some()
    {
        return Some("Saved drive settings require repair.".into());
    }
    None
}
/// Re-applies the station's saved drive to an actuator that lost it (reflash,
/// wiped or defaulted storage) or holds an older station write. Keeps the
/// saved revision; records this request time as the selection's source, as
/// the actuator does. The change is then followed (set_resend) until the
/// actuator's readback confirms it.
pub(crate) fn resync_drive(state: &AppState) -> Result<(), String> {
    set_resend::send_set(state, set_resend::SendKind::Resync, Instant::now())
}
/// Operator conflict resolution "keep the actuator's drive": the station
/// saves the actuator's current selection as its own, without a SET.
pub(crate) fn adopt_board_drive(state: &AppState) -> Result<&'static str, String> {
    if !primary(state) {
        return Err("Change drives from the primary GroundStation.".into());
    }
    let _settings = state.plumbing_drive.settings_gate.lock().unwrap();
    let next = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.settings_busy || inner.pending_setting.is_some() || inner.storage_error.is_some() {
            return Err("A drive change is in progress or saved settings need repair.".into());
        }
        let row = inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .ok_or("Waiting for fresh actuator drive readback.")?;
        let mode = row
            .value
            .mode
            .filter(|m| row.value.ready() && *m != Mode::HBridge)
            .ok_or("The actuator reports no usable drive selection to keep.")?;
        Desired {
            version: 1,
            mode: mode as u8,
            revision: inner
                .desired
                .revision
                .checked_add(1)
                .ok_or("Drive revision exhausted.")?,
            source_ms: inner.desired.source_ms,
            source_epoch: inner.desired.source_epoch,
        }
    };
    next.save(&state.plumbing_drive.path, rand::random::<u64>().max(1))?;
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    inner.desired = next;
    inner.durable = true;
    inner.message = "Kept the actuator's drive as the station's saved selection.".into();
    Ok(mode_label(next.mode))
}
#[cfg(test)]
pub(crate) fn set_desired_for_test(state: &AppState, mode: u8, revision: u64, source_ms: u64) {
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    inner.desired = Desired {
        version: 1,
        mode,
        revision,
        source_ms,
        source_epoch: 0,
    };
    inner.durable = true;
}
pub(crate) fn completion_timeout_ms(state: &AppState) -> u64 {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.observed.is_some() {
        // The drive's move plus 5 s for its completion report.
        if inner.desired.mode == 0 {
            u64::from(STEPPER_RETRACT_MOVE_MS) + 5_000
        } else {
            u64::from(RETRACT_MOVE_MS) + 5_000
        }
    } else {
        5_000
    }
}
pub(super) async fn inspect_history_fault(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Inspect retraction history at the primary GS.",
        );
    }
    let worker = state.clone();
    match tokio::task::spawn_blocking(move || worker.plumbing_drive.motion_journal.inspect_fault())
        .await
    {
        Ok(Ok(())) => Json(view(
            &state,
            principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
        ))
        .into_response(),
        Ok(Err(message)) => error(StatusCode::CONFLICT, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Retraction history inspection failed; original evidence remains unchanged.",
        ),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryReset {
    pub(super) backend_instance: String,
    pub(super) reset_epoch: String,
    pub(super) fault_fingerprint: String,
    pub(super) fault_revision: u64,
    pub(super) confirmation: String,
}
pub(super) async fn reset_history_fault(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<HistoryReset>,
) -> Response {
    let generation = crate::gse::capture_operator_origin(&state);
    let ticket = crate::gse::plumbing_admission_ticket(&state);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !principal.permissions.send_commands || !principal.allows_command_name("RetractPlumbing") {
        return error(
            StatusCode::FORBIDDEN,
            "Fill-line command permission is required to reset retraction history.",
        );
    }
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Retraction history reset requires the primary GS.",
        );
    }
    if generation.is_none()
        || body.reset_epoch != format!("{:016x}", generation.unwrap())
        || body.backend_instance != format!("{:016x}", state.plumbing_drive.issuer)
        || body.confirmation != "RESET RETRACTION JOURNAL"
        || body.fault_fingerprint.len() != 64
        || !body
            .fault_fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return error(
            StatusCode::CONFLICT,
            "Retraction history confirmation changed; inspect and confirm again.",
        );
    }
    let fault = state.plumbing_drive.motion_journal.fault_context();
    if !fault.resettable
        || fault.revision != body.fault_revision
        || fault.fingerprint.as_deref() != Some(&body.fault_fingerprint)
    {
        return error(
            StatusCode::CONFLICT,
            "Retraction fault context changed or original evidence is unreadable; inspect and confirm again.",
        );
    }
    let generation = generation.unwrap();
    if !crate::gse::reserve_plumbing_worker(&state, ticket, || {
        state
            .plumbing_drive
            .motion_journal
            .reserve_repair(body.fault_revision, &body.fault_fingerprint)
    }) {
        return error(
            StatusCode::CONFLICT,
            "Original admission changed or retraction history has an owner. No reset was admitted.",
        );
    }
    let worker = state.clone();
    let reservation = MotionWorkerReservation(worker.clone());
    match tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _reservation = reservation;
        let _claim = crate::gse::claim_operator_dispatch(&worker, generation).ok_or((
            StatusCode::CONFLICT,
            "Recovery closed admission before history reset".into(),
        ))?;
        crate::gse::with_plumbing_admission(&worker, ticket, || ())
            .map_err(|e| (StatusCode::CONFLICT, e.into()))?;
        worker
            .plumbing_drive
            .motion_journal
            .repair_closed(body.fault_revision, &body.fault_fingerprint)
            .map_err(|e| (StatusCode::INSUFFICIENT_STORAGE, e))?;
        crate::gse::with_plumbing_admission(&worker, ticket, || {
            worker.plumbing_drive.motion_journal.publish_closed()
        })
        .map_err(|e| {
            (
                StatusCode::CONFLICT,
                format!("{e}; durable history remains CLOSED, no motion was sent"),
            )
        })?;
        Ok(())
    })
    .await
    {
        Ok(Ok(())) => (StatusCode::OK, Json(view(&state, true))).into_response(),
        Ok(Err((status, message))) => error(status, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Retraction history reset worker failed; Launch remains inhibited.",
        ),
    }
}
