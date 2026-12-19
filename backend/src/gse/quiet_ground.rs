//! The quiet-ground gate for settings saves (fill targets, GSE configuration).
//!
//! With no sequence running, an account with the command permission may save
//! these settings without the Actions unlock. Otherwise the request must say
//! `actions_unlocked: true`, which the app sends only while its Actions
//! toggle is unlocked. The station decides from its own state: the local
//! flight state and the real GSE work, never the published mission phase
//! (HITL publishes no fill activity, but a HITL fill still counts here).

use super::*;

/// Refusal text while the vehicle is aborted.
pub const ABORTED_REFUSAL: &str =
    "The vehicle is aborted: unlock Actions (header toggle) to change this setting.";
/// Refusal text while fill, test or other GSE work runs or propellant is loaded.
pub const SEQUENCE_RUNNING_REFUSAL: &str =
    "A sequence is running: unlock Actions (header toggle) to change this setting.";
/// Refusal text during Launch or flight.
pub const FLIGHT_REFUSAL: &str =
    "Launch or flight is under way: unlock Actions (header toggle) to change this setting.";

/// Refusal text when the request claims the Actions unlock but the layout
/// asks for the station's software buttons and they are off.
pub const SOFTWARE_BUTTONS_REFUSAL: &str = "The station's software buttons are off: enable them to change the fill targets while a sequence runs.";

/// GSE work for this gate: any sequence phase, a running engine, turbocharge,
/// cold flow, a running fill and dump test (its closing, dump and recording
/// phases leave the engine idle), or loaded propellant (qualification Fill,
/// Armed or Fire, so a misfire with the tank still loaded stays closed).
/// Unlike the mission-phase probe this ignores HITL, so a HITL fill counts.
pub(crate) fn settings_gate_activity(rt: &Runtime) -> bool {
    let loaded = matches!(
        rt.operational.saved.qualification.stage(),
        gse_sequence::qualification::MissionStage::Fill
            | gse_sequence::qualification::MissionStage::Armed
            | gse_sequence::qualification::MissionStage::Fire
    );
    rt.engine.active() || runtime_fill_activity(rt) || rt.fill_dump.active() || loaded
}

/// Why a settings save without the Actions unlock is refused now, or None in
/// a quiet ground phase (Startup, Idle or Landed, not aborted, no GSE work).
/// `flight` is read before the GSE lock (the lock order every caller uses).
pub(crate) fn quiet_ground_refusal(flight: FlightState, rt: &Runtime) -> Option<&'static str> {
    use crate::mission_phase::{MissionPhase, PhaseInputs, PhaseMode};
    if flight == FlightState::Aborted {
        return Some(ABORTED_REFUSAL);
    }
    let activity = settings_gate_activity(rt);
    let phase = crate::mission_phase::mission_phase(&PhaseInputs {
        mode: PhaseMode::current(),
        detailed: flight,
        required_boards_seen: true,
        fill_activity: activity,
        previous: None,
        fc_contact_lost: false,
    });
    match phase {
        MissionPhase::Launch | MissionPhase::InFlight => Some(FLIGHT_REFUSAL),
        _ if activity => Some(SEQUENCE_RUNNING_REFUSAL),
        MissionPhase::Startup | MissionPhase::Idle | MissionPhase::Landed => None,
        _ => Some(SEQUENCE_RUNNING_REFUSAL),
    }
}

/// Removes the request's `actions_unlocked` flag from a settings body and
/// returns it (false when missing or not `true`).
pub(crate) fn take_actions_unlocked(body: &mut serde_json::Value) -> bool {
    body.as_object_mut()
        .and_then(|object| object.remove("actions_unlocked"))
        .is_some_and(|flag| flag == serde_json::Value::Bool(true))
}

/// The saved qualification, for tests outside the GSE module.
#[cfg(test)]
pub(crate) fn qualification_for_test(
    rt: &mut Runtime,
) -> &mut gse_sequence::qualification::Qualification {
    &mut rt.operational.saved.qualification
}
