//! Automatic phase/policy commits and their test support.

use super::*;

/// Receiver-owned administrative drain only: no SDK, IO, await or callback
/// outside this bounded queue operation. This does not reopen admission.
pub(crate) fn with_closed_operator_queue<T>(
    state: &AppState,
    token: crate::operator_queue::Token,
    drain: impl FnOnce() -> T,
) -> Option<T> {
    let _dispatch = dispatch_gate();
    if token.owner == 0
        || state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::Acquire)
            != token.owner
        || automatic_generation(state) != token.generation
        || state.operator_queue.relief_epoch() != token.relief_epoch
        || state
            .operator_dispatch_inflight
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
    {
        return None;
    }
    state
        .manual_abort_intent
        .admit_if_unchanged(token.manual_epoch, || {
            state
                .deferred_abort
                .admit_if_no_manual_since(token.observed_manual_epoch, drain)
        })
        .flatten()
}
#[cfg(test)]
pub(crate) fn apply_model_effects_for_test(state: &Arc<AppState>, valves: Vec<(usize, bool)>) {
    apply(
        state,
        Effects {
            valves,
            notification: None,
        },
    );
}
#[cfg(test)]
pub(crate) async fn fill_recording_test_state(
    mass: f32,
    phase: Phase,
    observer: Option<FillRecordingTestObserver>,
) -> (
    Arc<AppState>,
    Arc<Mutex<Vec<(String, Vec<u8>)>>>,
    Arc<sedsnet::router::Router>,
) {
    let (state, sent, peer) = tests::button_test_state_observed(observer).await;
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    let target = state.fill_targets_snapshot().nitrous;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.nitrous_target_psi = target.target_pressure_psi;
        rt.engine.status.phase = phase;
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
        rt.observe_pressure(Some(0.));
        rt.observe_mass(Some(mass));
        // These fill fixtures are not about the fill mass limit: its 50 kg
        // cell counts as watched (a fill may start; review H1).
        rt.mass_lock.assume_watched_for_test();
        if !crate::runtime_mode::is_hitl() {
            rt.operational.startup_configured = true;
            rt.operational.topology_stable = true;
            let generation = rt.operational.saved.qualification.generation();
            for milestone in [Milestone::SelfTest, Milestone::NitrogenTest] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, generation)
                    .unwrap();
            }
            if phase == Phase::Paused {
                rt.operational
                    .saved
                    .qualification
                    .complete(Milestone::FillTarget, generation)
                    .unwrap();
            }
        }
    }
    (state, sent, peer)
}
#[cfg(test)]
pub(crate) fn pump_fill_recording_test_link(state: &AppState, peer: &sedsnet::router::Router) {
    tests::pump_test_link(state, peer);
}
#[cfg(test)]
pub(crate) fn fill_recording_progress_snapshot(state: &AppState) -> serde_json::Value {
    let rt = state.gse.lock().unwrap();
    let summary = rt
        .progress
        .current()
        .map(|s| (&s.key, s.kind, s.outcome, s.cancel_allowed));
    serde_json::json!({"phase":rt.engine.status.phase,"summary":summary,"marker":format!("{:?}",rt.progress.marker()),"generation":automatic_generation(state)})
}
#[cfg(test)]
pub(super) type FillRecordingTestObserver = Arc<dyn Fn(&sedsnet::packet::Packet) + Send + Sync>;
/// One live automatic readiness publication, never durable seed mutation.
/// Lock order is DISPATCH.try -> Store.try -> state.try -> policy.try -> model.try -> finite
/// original manual/deferred owners -> board-Abort.try -> SDK Core.try/Schema.try. No provider,
/// filesystem, allocation, callback or packet retirement occurs here.
pub(crate) fn try_commit_automatic_idle(
    state: &AppState,
    original: crate::automatic_startup_idle::Captured,
    identity: crate::network_variables::AutomaticIdleIdentity,
    model: &crate::flight_sim::PreparedAutomaticReadiness,
    prepared: &mut sedsnet::router::PreparedManagedBatch<'_>,
) -> Result<(), crate::automatic_startup_idle::Error> {
    use crate::automatic_startup_idle::Error;
    use std::sync::atomic::Ordering;
    let _dispatch = try_dispatch_gate().ok_or(Error::Busy)?;
    if original.generation != automatic_generation(state)
        || state.operator_admission_barrier.load(Ordering::Acquire) != 0
        || state.shutdown_requested.load(Ordering::Acquire)
        || manual_stop_ram_pending(state)
    {
        return Err(Error::Retired);
    }
    // A retained/admitted Launch intent can precede the visible phase update.
    // Ordinary lamp/Tclock resets cannot re-enable automatic readiness.
    let history = state.launch_history.try_lock().map_err(|_| Error::Busy)?;
    if history.automatic_actions_inhibited()
        || state.launch_indicator_latched()
        || state
            .launch_sequence_command_pending
            .load(Ordering::Acquire)
    {
        return Err(Error::Retired);
    }
    let mut variables = crate::network_variables::try_automatic_idle_store().ok_or(Error::Busy)?;
    if !variables.matches(original.store) {
        return Err(Error::StoreChanged);
    }
    let mut current = state.state.try_lock().map_err(|_| Error::Busy)?;
    if *current != FlightState::Startup {
        return Err(Error::StateChanged);
    }
    let mut policy = state
        .sequence_policy_state
        .try_lock()
        .map_err(|_| Error::Busy)?;
    let mut model = model.try_guard().ok_or(Error::Busy)?;
    let router = state.topology_router.get().ok_or(Error::Retired)?;
    with_stop_admission(state, original.ticket, || {
        state
            .board_abort
            .try_admit_automatic_prelaunch(original.ticket.board_abort_revision, || {
                router
                    .try_commit_network_variable_batch_unless_pending_type(
                        prepared,
                        crate::telemetry_schema::types::ABORT,
                    )
                    .map_err(Error::Sdk)?;
                *current = FlightState::Idle;
                *policy = crate::sequences::SequencePolicyState::default();
                variables.admitted(identity);
                model.admitted();
                Ok(())
            })
            .map_err(|error| match error {
                crate::board_abort::AutomaticAdmissionError::Busy => Error::Busy,
                _ => Error::Retired,
            })?
    })
    .map_err(|_| Error::Retired)?
}
/// One original automatic scalar publication. Provider/codec/file work and all
/// prepared-object retirement occur in the caller, outside these try guards.
pub(crate) fn try_commit_automatic_phase(
    state: &AppState,
    proposal: crate::automatic_flight_state::Proposal,
    identity: crate::network_variables::AutomaticPhaseIdentity,
    model: &crate::flight_sim::PreparedAutomaticPhase,
    prepared: &mut sedsnet::router::PreparedManagedBatch<'_>,
) -> Result<(), crate::automatic_flight_state::Error> {
    use crate::automatic_flight_state::{Cause, Error};
    use std::sync::atomic::Ordering;
    let original = proposal.original;
    if !(1..=6).contains(&(proposal.target as u8))
        || identity.phase != proposal.target as u8
        || identity.original.generation != original.generation
    {
        return Err(Error::Ineligible);
    }
    let _dispatch = try_dispatch_gate().ok_or(Error::Busy)?;
    if original.generation != automatic_generation(state)
        || state.operator_admission_barrier.load(Ordering::Acquire) != 0
        || state.shutdown_requested.load(Ordering::Acquire)
        || manual_stop_ram_pending(state)
        || crate::rrls::is_rrls()
        || crate::runtime_mode::is_hitl()
    {
        return Err(Error::Retired);
    }
    let runtime = state.gse.try_lock().map_err(|_| Error::Busy)?;
    // HITL returned above.
    let eligible = match proposal.cause {
        Cause::Readiness => {
            !crate::runtime_mode::is_test_fire()
                && original.expected == FlightState::Startup
                && proposal.target == FlightState::Idle
        }
        Cause::LegacySequence { .. } => !runtime.engine.claimed && !runtime.manual_control,
        Cause::QualifiedArmed {
            qualification_generation,
        } => {
            !crate::runtime_mode::is_test_fire()
                && proposal.target == FlightState::Armed
                && runtime.operational.saved.qualification.generation() == qualification_generation
                && runtime.operational.saved.qualification.stage()
                    == gse_sequence::qualification::MissionStage::Armed
                && runtime.operational.persist_error.is_none()
                && runtime.operational.saved.pending_checklists.is_empty()
                && matches!(
                    runtime.engine.status.phase,
                    Phase::Paused | Phase::Passed | Phase::Idle
                )
        }
    };
    if !eligible {
        return Err(Error::Ineligible);
    }
    let history = state.launch_history.try_lock().map_err(|_| Error::Busy)?;
    if history.automatic_actions_inhibited()
        || state.launch_indicator_latched()
        || state
            .launch_sequence_command_pending
            .load(Ordering::Acquire)
    {
        return Err(Error::Retired);
    }
    let mut variables = crate::network_variables::try_automatic_idle_store().ok_or(Error::Busy)?;
    if !variables.matches_phase(original.store) {
        return Err(Error::StoreChanged);
    }
    let mut current = state.state.try_lock().map_err(|_| Error::Busy)?;
    if *current != original.expected || (*current as u8) > FlightState::Armed as u8 {
        return Err(Error::StateChanged);
    }
    let mut policy = state
        .sequence_policy_state
        .try_lock()
        .map_err(|_| Error::Busy)?;
    if *policy != original.policy {
        return Err(Error::PolicyChanged);
    }
    let mut model = model.try_guard().ok_or(Error::Busy)?;
    let router = state.topology_router.get().ok_or(Error::Retired)?;
    with_stop_admission(state, original.ticket, || {
        state
            .board_abort
            .try_admit_automatic_prelaunch(original.ticket.board_abort_revision, || {
                router
                    .try_commit_network_variable_batch_unless_pending_type(
                        prepared,
                        crate::telemetry_schema::types::ABORT,
                    )
                    .map_err(Error::Sdk)?;
                // All remaining operations are infallible scalar assignments. The
                // physical desired JSON and every clock/session remain untouched.
                *current = proposal.target;
                match proposal.cause {
                    Cause::LegacySequence { next_policy } => *policy = next_policy,
                    Cause::Readiness => (),
                    Cause::QualifiedArmed { .. } => (),
                }
                variables.admitted_phase(identity);
                model.admitted();
                Ok(())
            })
            .map_err(|error| match error {
                crate::board_abort::AutomaticAdmissionError::Busy => Error::Busy,
                _ => Error::Retired,
            })?
    })
    .map_err(|_| Error::Retired)?
}
/// Sequence metadata is not a new phase/command. Preserve its original finite
/// Stop/epoch and expected-policy identity as well; never resurrect old policy.
pub(crate) fn try_commit_automatic_policy(
    state: &AppState,
    ticket: LaunchAdmission,
    expected_state: FlightState,
    expected: crate::sequences::SequencePolicyState,
    next: crate::sequences::SequencePolicyState,
) {
    let Some(_dispatch) = try_dispatch_gate() else {
        return;
    };
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
        || manual_stop_state(state) != CurrentState::Current
    {
        return;
    }
    let Ok(history) = state.launch_history.try_lock() else {
        return;
    };
    if history.automatic_actions_inhibited() {
        return;
    }
    let Ok(current) = state.state.try_lock() else {
        return;
    };
    if *current != expected_state {
        return;
    }
    let Ok(mut policy) = state.sequence_policy_state.try_lock() else {
        return;
    };
    if *policy != expected {
        return;
    }
    let _ = with_stop_admission(state, ticket, || {
        state
            .board_abort
            .try_admit_automatic_prelaunch(ticket.board_abort_revision, || {
                *policy = next;
            })
    });
}
#[cfg(test)]
pub(crate) fn native_owned_startup_prime(state: &Arc<AppState>) -> serde_json::Value {
    for now in [10000, 12000] {
        {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(now);
            rt.engine.config.maximum_zero_offset_psi = Some(5.0);
            rt.observe_pressure(Some(0.0));
        }
        tick(state, true);
    }
    native_owned_startup_snapshot(state)
}
#[cfg(test)]
pub(crate) fn native_owned_startup_snapshot(state: &AppState) -> serde_json::Value {
    let rt = state.gse.lock().unwrap();
    serde_json::json!({"phase":format!("{:?}",rt.engine.status.phase),
        "active":rt.engine.active(),"operational_running":rt.operational.running,
        "startup_configured":rt.operational.startup_configured,"topology_healthy":rt.operational.topology_healthy,
        "topology_stable":rt.operational.topology_stable,"fault":format!("{:?}",rt.operational.saved.qualification.fault())})
}
