//! Retract progress publication, motion status and the retraction gate.

use super::*;

/// The QD control's progress: starting (being sent), running (confirmed by
/// the actuator's motion status, or estimated from the station's own send
/// when the actuator has not reported it), completed, failed, or
/// unconfirmed once the estimated move is over without a report. This is
/// presentation only: it never confirms the retraction or admits Launch,
/// which stays with `retraction_gate`.
pub(crate) fn retract_progress(state: &AppState) -> Option<crate::sequences::ControlProgress> {
    use crate::sequences::{ControlProgress, ControlProgressState as S};
    let key = crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8;
    let retracted = state.get_umbilical_valve_state(key) == Some(true);
    let pending = state.get_pending_umbilical_valve_state(key) == Some(true);
    let worker_pending = state.plumbing_drive.motion_journal.pending();
    let generation = crate::gse::automatic_generation(state);
    let inner = state.plumbing_drive.inner.lock().unwrap();
    let revision = inner.desired.revision;
    let make = |state, confirmed, remaining_ms, message: Option<&str>| {
        Some(ControlProgress {
            state,
            confirmed,
            remaining_ms,
            message: message.map(str::to_owned),
        })
    };
    let row = inner
        .motion_observed
        .as_ref()
        .filter(|row| row.generation == generation && row.mode_revision == revision);
    let sent = inner
        .retract_sent
        .filter(|sent| sent.generation == generation && sent.mode_revision == revision);
    if let Some(row) = row {
        let since = row.received.elapsed();
        if retract_row_active(row, generation, revision, since) {
            let reported = row.value.setting.remaining_ms;
            let remaining = (reported != 0).then(|| {
                reported.saturating_sub(since.as_millis().min(u128::from(u32::MAX)) as u32)
            });
            return make(S::Running, true, remaining, None);
        }
    }
    // Cleared when a new retraction is scheduled, so it is the latest one.
    if let Some(failure) = inner.retract_failure.as_ref()
        && failure.at.elapsed().as_millis() <= RETRACT_FAILURE_SHOWN_MS
    {
        return make(S::Failed, false, None, Some(&failure.message));
    }
    if worker_pending {
        return make(S::Starting, false, None, None);
    }
    // A terminal motion report counts only when it was asked for after the
    // station's latest send, so an earlier operation's result is not shown
    // as this one's.
    let terminal = row.filter(|row| {
        row.received.elapsed().as_millis() <= u128::from(gse_sequence::VALVE_REPORT_FRESH_MS)
            && row.value.accepted_action == 1
            && sent.is_none_or(|sent| row.after.wall > sent.at)
    });
    if let Some(row) = terminal {
        if row.value.completed_retract() {
            return make(S::Completed, true, Some(0), None);
        }
        match row.value.lifecycle {
            3 => {
                return make(
                    S::Failed,
                    true,
                    None,
                    Some("The actuator stopped the retraction before it completed."),
                );
            }
            4 => {
                return make(
                    S::Failed,
                    true,
                    None,
                    Some("The actuator reported a fill-drive fault during the retraction."),
                );
            }
            _ => {}
        }
    }
    let estimate = sent.map(|sent| {
        let elapsed = sent.at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        let stepper = sent.mode == Mode::Stepper as u8;
        (
            sent,
            elapsed,
            if stepper {
                STEPPER_RETRACT_MOVE_MS
            } else {
                RETRACT_MOVE_MS
            },
        )
    });
    // The stepper drive's retracted report comes when its move starts, so it
    // ends only a stepper retraction whose move time has passed.
    let early_report = estimate.is_some_and(|(sent, elapsed, _)| {
        sent.mode == Mode::Stepper as u8 && elapsed < STEPPER_RETRACT_MOVE_MS
    });
    if retracted && !early_report {
        return make(S::Completed, true, Some(0), None);
    }
    if let Some((sent, elapsed, move_ms)) = estimate {
        if elapsed < move_ms {
            let remaining = (sent.mode == Mode::Auxiliary as u8).then(|| RETRACT_MOVE_MS - elapsed);
            return make(
                S::Running,
                false,
                remaining,
                Some("Retraction command sent; running, not confirmed by the actuator."),
            );
        }
        return make(
            S::Unconfirmed,
            false,
            None,
            Some(
                "The retraction move time has passed but the actuator has not confirmed it retracted.",
            ),
        );
    }
    if pending {
        return make(S::Starting, false, None, None);
    }
    None
}
/// Republishes the action policy every second while a QD retraction is
/// starting or running, and once when it leaves that state, so its
/// countdown and end show without waiting for an unrelated policy change.
#[derive(Default)]
pub(crate) struct ProgressPublisher {
    pub(super) last: Option<Instant>,
    pub(super) active: bool,
}
impl ProgressPublisher {
    pub(crate) fn poll(&mut self, state: &AppState) -> bool {
        if crate::rrls::is_rrls() {
            return false;
        }
        let active = retract_progress(state).is_some_and(|p| {
            matches!(
                p.state,
                crate::sequences::ControlProgressState::Starting
                    | crate::sequences::ControlProgressState::Running
            )
        });
        let due = self
            .last
            .is_none_or(|last| last.elapsed() >= std::time::Duration::from_secs(1));
        let publish = (active && due) || (self.active && !active);
        self.active = active;
        if publish {
            self.last = Some(Instant::now());
            state.broadcast_action_policy_snapshot();
        }
        publish
    }
}
pub(super) fn retract_row_active(
    row: &MotionObservation,
    generation: u64,
    revision: u64,
    since_received: std::time::Duration,
) -> bool {
    let v = row.value;
    row.generation == generation
        && row.mode_revision == revision
        && v.lifecycle == 1
        && v.accepted_action == 1
        && v.setting.busy
        && v.setting.active_action == 1
        && since_received.as_millis()
            <= u128::from(
                u64::from(v.setting.remaining_ms).saturating_add(RETRACT_ACTIVE_MARGIN_MS),
            )
}
pub(crate) fn receive_motion_status(state: &AppState, packet: &Packet) {
    if packet.data_type() != crate::telemetry_schema::data_type(motion_wire::TYPE)
        || state.board_from_network_sender(packet.sender()) != Some(Board::ActuatorBoard)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return;
    }
    let Some(value) = motion_wire::MotionStatus::decode(packet.payload()) else {
        return;
    };
    if value.setting.issuer != state.plumbing_drive.issuer {
        return;
    }
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    let Some(query) = inner
        .motion_queries
        .iter_mut()
        .find(|q| q.nonce == value.setting.nonce)
    else {
        return;
    };
    if query.complete
        || query.generation != crate::gse::automatic_generation(state)
        || query.sent.age().is_none_or(|age| age > REQUEST_TTL)
    {
        return;
    }
    query.complete = true;
    let after = query.sent;
    let generation = query.generation;
    let mode_revision = query.mode_revision;
    if mode_revision != inner.desired.revision
        || inner
            .motion_observed
            .as_ref()
            .is_some_and(|old| old.after.wall >= after.wall)
    {
        return;
    }
    let mut value = value;
    if let Some(old) = inner.motion_observed.as_ref()
        && old.value.original_utc_ms == value.original_utc_ms
        && old.value.origin_epoch == value.origin_epoch
        && old.value.setting.generation == value.setting.generation
        && old.value.accepted_action == value.accepted_action
        && (value.minimum_delay_remaining_ms > old.value.minimum_delay_remaining_ms
            || old.value.lifecycle == 2 && value.lifecycle == 1)
    {
        // A known operation cannot restart its accepted monotonic interval.
        // An inconsistent new proof closes readiness rather than extending a
        // countdown or borrowing the previous successful proof.
        value.lifecycle = 4;
    }
    inner.motion_observed = Some(MotionObservation {
        value,
        after,
        received: Instant::now(),
        generation,
        mode_revision,
    });
    drop(inner);
    state.board_abort.changed.notify_one();
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RetractionGate {
    pub(crate) configured: bool,
    pub(crate) enforced: bool,
    pub(crate) allowed: bool,
    pub(crate) phase: String,
    pub(crate) remaining_ms: Option<u32>,
    pub(crate) message: String,
}
/// RAM-only final admission check. Fresh query ages use local monotonic time;
/// network UTC remains identity only, and disk/SDK work never enters this gate.
pub(crate) fn record_modeled_retraction(
    state: &AppState,
    source: u64,
    ticket: crate::gse::LaunchAdmission,
) -> bool {
    let (generation, manual_epoch, observed_manual_epoch) = ticket.original_ownership();
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    if inner.modeled_retraction.is_some_and(|old| {
        old.source == source
            && old.generation == generation
            && old.manual_epoch == manual_epoch
            && old.observed_manual_epoch == observed_manual_epoch
            && old.mode_revision == inner.desired.revision
    }) {
        return false;
    }
    inner.modeled_retraction = Some(ModeledRetraction {
        source,
        started: Instant::now(),
        generation,
        manual_epoch,
        observed_manual_epoch,
        mode_revision: inner.desired.revision,
    });
    true
}
/// Drops a Testing-mode modeled retraction without touching the launch
/// context; a station mode switch calls this so a new Testing session starts
/// without one, as a fresh process did.
pub(crate) fn clear_modeled_retraction_for_mode_switch(state: &AppState) {
    state
        .plumbing_drive
        .inner
        .lock()
        .unwrap()
        .modeled_retraction = None;
}
pub(crate) fn invalidate_modeled_retraction(state: &AppState) {
    state.board_abort.change_launch_context_if(|| {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
            .take()
            .is_some()
    });
}
pub(super) fn modeled_remaining(started: Instant, now: Instant) -> u32 {
    RETRACT_MOVE_MS.saturating_sub(
        now.saturating_duration_since(started)
            .as_millis()
            .min(u32::MAX as u128) as u32,
    )
}
/// The retraction was requested after the drive selection, ordered as
/// network stamps (epoch, timestamp): one requested after a network clock
/// step back is newer even though its timestamp is lower.
pub(super) fn retraction_follows_selection(
    record: &motion_journal::Record,
    desired: &Desired,
) -> bool {
    record.original() > desired.source()
}
pub(crate) fn retraction_gate(state: &AppState) -> RetractionGate {
    let (record, error) = state.plumbing_drive.motion_journal.snapshot();
    let pending = state.plumbing_drive.motion_journal.pending();
    let sealed = state.plumbing_drive.motion_journal.sealed();
    let (desired, durable, config_error, settings_busy, pending_setting, motion) = {
        let inner = state.plumbing_drive.inner.lock().unwrap();
        (
            inner.desired,
            inner.durable,
            inner.storage_error.clone(),
            inner.settings_busy,
            inner.pending_setting.is_some(),
            inner.motion_observed.as_ref().map(|row| {
                (
                    row.value,
                    row.after.wall,
                    row.received,
                    row.generation,
                    row.mode_revision,
                )
            }),
        )
    };
    let testing = crate::runtime_mode::is_testing();
    let modeled = if testing {
        state
            .plumbing_drive
            .inner
            .lock()
            .unwrap()
            .modeled_retraction
    } else {
        None
    };
    let modeled_configured = testing && crate::flight_sim::sim_mode_enabled() && modeled.is_some();
    let configured = modeled_configured
        || durable
        || config_error.is_some()
        || record.is_some()
        || error.is_some()
        || state.plumbing_drive.motion_journal.sealed()
        || pending
        || settings_busy
        || pending_setting;
    let hitl = crate::runtime_mode::is_hitl();
    let enforced = if hitl {
        configured && state.hitl_safety_interlock_enabled(0)
    } else {
        configured
    };
    let make = |allowed, phase: &str, remaining_ms, message: &str| RetractionGate {
        configured,
        enforced,
        allowed,
        phase: phase.into(),
        remaining_ms,
        message: message.into(),
    };
    if !configured {
        return make(
            true,
            "not_configured",
            None,
            "Fill plumbing is not configured; its retraction delay is inactive.",
        );
    }
    if config_error.is_some() || error.is_some() {
        return make(
            false,
            "fault",
            None,
            "Plumbing configuration or retraction history needs explicit authorized attention. Launch remains inhibited.",
        );
    }
    if pending || settings_busy || pending_setting {
        return make(
            false,
            "pending",
            None,
            "A plumbing owner or setting is pending. Wait for its actual terminal outcome before Launch.",
        );
    }
    // A busy SDK owner is not a newly observed Stop. Final packet admission
    // still uses the atomic pending-ABORT fence; policy reads must not wait on
    // the SDK or flicker solely because its core is temporarily busy.
    if crate::gse::manual_stop_state(state) == crate::gse::CurrentState::Invalid {
        return make(
            false,
            "needs_check",
            None,
            "A manual Stop is pending. Resolve it before making a new Launch request.",
        );
    }
    if hitl && !enforced {
        // This is the effective server policy, not a claim that old intent or
        // another boot proves retraction. The explicit HITL override removes
        // the retraction requirement; other Launch admission gates still apply.
        return make(
            true,
            "hitl_bypassed",
            None,
            "HITL retraction enforcement is disabled. Retraction completion is not asserted; other Launch interlocks still apply.",
        );
    }
    if sealed && record.is_none() {
        return make(
            false,
            "needs_check",
            None,
            "Retraction history is CLOSED. A fresh durable retraction intent and actual checks are required; optional delay settings do not bypass uncertainty.",
        );
    }
    if testing && crate::flight_sim::sim_mode_enabled() {
        let Some(model) = modeled else {
            return make(
                false,
                "needs_check",
                None,
                "Explicitly trigger modeled retraction before the Testing minimum-delay check.",
            );
        };
        if model.mode_revision != desired.revision
            || model.generation != crate::gse::automatic_generation(state)
            || model.manual_epoch != state.manual_abort_intent.epoch()
            || model.observed_manual_epoch != state.deferred_abort.manual_epoch()
        {
            return make(
                false,
                "needs_check",
                None,
                "The modeled retraction belongs to an older Stop/reset or drive context. An explicit new model intent is required.",
            );
        }
        let remaining = modeled_remaining(model.started, Instant::now());
        return if remaining == 0 {
            make(
                true,
                "ready",
                Some(0),
                "Testing model: 25 monotonic seconds elapsed after accepted modeled retraction; no hardware or physical-disconnection proof is claimed.",
            )
        } else {
            make(
                false,
                "countdown",
                Some(remaining),
                "Testing model: Launch waits 25 monotonic seconds from the explicitly accepted modeled retraction.",
            )
        };
    }
    let Some(record) = record else {
        return make(
            false,
            "needs_check",
            None,
            "Retract the configured fill plumbing, then check actual completion before Launch.",
        );
    };
    if !record.valid()
        || record.mode != desired.mode
        || record.mode_revision != desired.revision
        || !retraction_follows_selection(&record, &desired)
        || record.generation != crate::gse::automatic_generation(state)
        || record.manual_epoch != state.manual_abort_intent.epoch()
        || record.observed_manual_epoch != state.deferred_abort.manual_epoch()
        || crate::gse::manual_stop_pending(state)
    {
        return make(
            false,
            "needs_check",
            None,
            "The retained retraction belongs to an older drive or Stop/reset context. Make a fresh explicit retraction after resolving interlocks.",
        );
    }
    let Some((proof, after, received, generation, revision)) = motion else {
        return make(
            false,
            "needs_check",
            None,
            "Check actual retraction status; retained intent alone does not prove motion or elapsed time.",
        );
    };
    if generation != record.generation
        || revision != record.mode_revision
        || !proof.setting.ready()
        || proof.setting.mode.map(|mode| mode as u8) != Some(record.mode)
        || proof.setting.generation != record.boot
        || proof.setting.epoch != record.epoch
        || proof.origin_epoch != record.epoch
        || proof.original_utc_ms != record.original_utc_ms
        || proof.accepted_action != 1
        || !matches!(proof.lifecycle, 1 | 2)
    {
        return make(
            false,
            "needs_check",
            None,
            "Fresh same-operation retraction proof is required. Check readiness, then make a separate Launch request.",
        );
    }
    if after.elapsed().as_millis() > crate::sim_freshness::wall_ms(FRESH_MS) as u128 {
        let remaining = (proof.minimum_delay_remaining_ms != 0).then(|| {
            proof
                .minimum_delay_remaining_ms
                .saturating_sub(received.elapsed().as_millis().min(u32::MAX as u128) as u32)
        });
        return make(
            false,
            if remaining.is_some() {
                "countdown"
            } else {
                "needs_check"
            },
            remaining,
            "Retraction timing is an estimate until fresh same-operation completion is checked. Launch remains locked.",
        );
    }
    if proof.minimum_delay_remaining_ms != 0 {
        let remaining = proof
            .minimum_delay_remaining_ms
            .saturating_sub(received.elapsed().as_millis().min(u32::MAX as u128) as u32);
        return make(
            false,
            "countdown",
            Some(remaining),
            "Launch is locked until at least 25 seconds after the actuator actually accepted retraction. Check fresh completion when the countdown ends.",
        );
    }
    if !record.matches_motion(proof) {
        return make(
            false,
            "needs_check",
            Some(0),
            "The minimum interval alone is insufficient: actual retraction must complete without busy, Stop or fault.",
        );
    }
    let Some(safe) = crate::board_recovery::actuator_cached_motion_safe_proof(state) else {
        return make(
            false,
            "needs_check",
            Some(0),
            "Fresh actual actuator safe-state readback is required before Launch.",
        );
    };
    if safe.boot != record.boot
        || safe.epoch != record.epoch
        || match record.mode {
            0 => safe.outputs & !16 != 0,
            2 => safe.outputs != 0,
            _ => true,
        }
    {
        return make(
            false,
            "needs_check",
            Some(0),
            "Actuator identity or commanded outputs do not match completed retraction readiness.",
        );
    }
    make(
        true,
        "ready",
        Some(0),
        "The actual retraction minimum interval and completion checks passed; other Launch interlocks still apply. This is not physical-disconnection proof: check by eye that the QD has disconnected.",
    )
}
pub(super) fn motion_view(state: &AppState, inner: &Inner) -> Value {
    let Some(row) = inner.motion_observed.as_ref() else {
        return json!({"known":false,"ready":false,"message":"Check actual accepted retraction provenance; legacy status is insufficient."});
    };
    let current = row.generation == crate::gse::automatic_generation(state)
        && row.mode_revision == inner.desired.revision
        && row.after.age().is_some_and(|age| age <= FRESH_MS);
    let (intent, journal_error) = state.plumbing_drive.motion_journal.snapshot();
    let identity_matches = intent
        .as_ref()
        .is_some_and(|intent| intent.matches_motion(row.value));
    json!({"known":true,"fresh":current,"ready":false,
        "durable_identity_matches":identity_matches,"journal_error":journal_error,
        "worker_pending":state.plumbing_drive.motion_journal.pending(),
        "completed_minimum_delay_proof":current&&row.value.completed_retract(),
        "boot":format!("{:016x}",row.value.setting.generation),"epoch":row.value.setting.epoch,
        "origin_epoch":row.value.origin_epoch,"source_utc_ms":row.value.original_utc_ms,
        "accepted_action":row.value.accepted_action,"lifecycle":row.value.lifecycle,
        "busy":row.value.setting.busy,"minimum_delay_remaining_ms":row.value.minimum_delay_remaining_ms,
        "message":"Actuator proof is not durable host intent or mechanical position proof."})
}
