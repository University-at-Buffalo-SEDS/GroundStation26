use crate::rocket_commands::{ActuatorBoardCommands, ValveBoardCommands};
pub(crate) mod auto_vent;
pub(crate) mod cold_flow;
pub(crate) mod mode_switch;
pub(crate) mod overpressure;
#[cfg(test)]
mod overpressure_tests;
pub(crate) mod progress;
mod turbocharge;
use crate::network_stamp::Stamp;
#[cfg(all(test, feature = "firmware_sim"))]
pub(crate) use turbocharge::mass_ingress_snapshot;
pub(crate) use turbocharge::{mass_calibration_signature, observe_valve_pressure_ingress};
mod automatic_abort;
mod owner;
pub use owner::Owner;
#[cfg(test)]
mod rrls_http_tests;
// Verified recovery coordinator uses the same bounded owner primitives.
pub(crate) mod reset_generation;
pub(crate) use automatic_abort::{
    AutomaticAbortClaim, Decision as AbortDecision, ModeSwitchHold, decide_automatic_abort,
    decide_liveness_abort, hold_for_mode_switch, send_claimed as send_automatic_abort,
};
#[cfg(test)]
pub(crate) use automatic_abort::{
    claim_automatic_abort, claim_automatic_abort_for_generation, tests::lock_free_for_callback,
};
mod operational_policy;
use operational_policy::*;
mod launch_undo;
mod operational;
use crate::{
    auth::Permission,
    sequences::{ActionControl, ActionPolicyMsg, BlinkMode},
    state::AppState,
    types::{FlightState, TelemetryCommand},
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use gse_sequence::{Action, Config, Effects, Engine, Inputs, Phase, Sample, ValveState};
use gse_sequence::{
    qd_wait::{QdStatus, QdWait},
    qualification::{Fault, Milestone},
};
pub(crate) use launch_undo::{
    LaunchAttempt, UNDONE_MESSAGE as LAUNCH_UNDONE_MESSAGE, undo_unsent_launch,
};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

mod abort_clear;
mod automatic_commit;
mod commands;
mod dispatch_claims;
mod fire_intent;
mod gates;
mod launch_queue;
mod operator_record;
mod operator_reset;
mod overrides;
mod policy;
mod routes;
mod runtime;
mod stop_admission;
mod tick;
pub use abort_clear::*;
pub(crate) use automatic_commit::*;
pub use commands::*;
pub(crate) use dispatch_claims::*;
pub(crate) use fire_intent::*;
pub(crate) use gates::*;
pub(crate) use launch_queue::*;
pub(crate) use operator_record::*;
pub use operator_reset::*;
use overrides::*;
pub use policy::*;
pub use routes::*;
pub use runtime::*;
pub(crate) use stop_admission::*;
pub use tick::*;

// Serialize effect preparation/admission with manual handoff. Transport
// processing happens after this gate is released (callbacks may reenter GSE).
static DISPATCH_GATE: crate::unpin::Mutex<()> = crate::unpin::Mutex::new(());
/// Take the dispatch gate. It guards no data, so a panic while another path
/// held it leaves nothing inconsistent; poisoning must never stop a later
/// Stop, Abort or ordinary dispatch.
fn dispatch_gate() -> std::sync::MutexGuard<'static, ()> {
    DISPATCH_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// Nonwaiting form: None only while another owner holds the gate. A poisoned
/// gate counts as acquired, never as Busy.
fn try_dispatch_gate() -> Option<std::sync::MutexGuard<'static, ()>> {
    match DISPATCH_GATE.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

const KEYS: [u8; 5] = [0, 1, 2, 9, 10];
const OPEN: [u8; 5] = [0, 1, 2, 9, 10];
const CLOSE: [u8; 5] = [3, 4, 5, 12, 13];
const ACTIONS: [(&str, Action); 5] = [
    ("StartFill", Action::StartFill),
    ("PauseFill", Action::PauseFill),
    ("CancelFill", Action::CancelFill),
    ("ValveSelfTest", Action::SelfTest),
    ("NitrogenTest", Action::NitrogenTest),
];

/// Presentation only: retain current observed open/closed values without
/// inventing confirmation from commanded targets or expired observations.
fn completion_valve_snapshot(input: Inputs) -> [Option<bool>; 5] {
    input.valves.map(|value| {
        value
            .filter(|value| {
                value.at_ms <= input.now_ms
                    && input.now_ms - value.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS
            })
            .map(|value| value.open)
    })
}

#[cfg(test)]
#[path = "gse/status_envelope_tests.rs"]
mod status_envelope_tests;

#[cfg(test)]
#[path = "gse/status_presentation_tests.rs"]
mod status_presentation_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mission_calibration_guard_tests {
    use super::*;
    #[test]
    fn imported_calibration_waits_for_idle_and_explicit_qualification_reset() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let mut runtime = Runtime::default();
        assert!(runtime.calibration_import_allowed());
        runtime.engine.status.phase = Phase::BaselineSetup;
        assert!(!runtime.calibration_import_allowed());
        runtime.engine.status.phase = Phase::Idle;
        let generation = runtime.operational.saved.qualification.generation();
        runtime
            .operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, generation)
            .unwrap();
        assert!(!runtime.calibration_import_allowed());
        runtime.operational.saved.qualification.reset().unwrap();
        assert!(runtime.calibration_import_allowed());
    }
    #[test]
    fn hitl_does_not_import_paired_calibration() {
        crate::mode_suite!(Hitl);
        assert!(!Runtime::default().calibration_import_allowed());
    }
}

#[cfg(test)]
mod valve_capture_tests;

#[cfg(test)]
mod operator_admission_tests;

#[cfg(test)]
mod recovery_generation_tests;

#[cfg(test)]
mod final_launch_admission_tests;

#[cfg(test)]
mod retained_stop_fence_tests;

#[cfg(test)]
mod explicit_fc_stop_tests;

#[cfg(test)]
mod pre_target_tests;

#[cfg(test)]
#[path = "gse/packed_owner_diagnostic.rs"]
mod packed_owner_diagnostic;

#[cfg(test)]
mod recovery_quiescence_tests;

#[cfg(test)]
mod recovery_http_quiescence_tests;

#[cfg(test)]
pub(crate) mod nonwaiting_admission_tests;

#[cfg(test)]
#[path = "gse/fill_resume_tests.rs"]
mod fill_resume_tests;
#[cfg(test)]
#[path = "gse/launch_mass_window_tests.rs"]
mod launch_mass_window_tests;

#[cfg(test)]
#[path = "gse/pause_resume_tests.rs"]
mod pause_resume_tests;

#[cfg(test)]
mod local_stop_priority_tests {
    include!("gse/local_stop_priority_tests.rs");
}
#[cfg(test)]
#[path = "gse/manual_stop_safing_tests.rs"]
mod manual_stop_safing_tests;

#[cfg(test)]
mod sequence_access_tests {
    include!("gse/sequence_access_tests.rs");
}

#[cfg(test)]
mod launch_preparation_contention_tests;

#[cfg(test)]
mod undeliverable_command_tests;
