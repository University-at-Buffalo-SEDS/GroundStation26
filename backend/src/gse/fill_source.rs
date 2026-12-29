//! The 1000 kg cell is never the fill source of a fill (Rylan, msg194 and
//! msg205 question 3, 2026-12-09/10). In a vertical stand it reads about zero
//! while the tank fills (the gap is open), so neither the target nor the
//! 8.9 kg stop would act on it:
//! - Start fill is refused while it is the selected fill source;
//! - the fill source cannot be switched TO it while the tank may hold nitrous
//!   (`fill_zero::tank_may_hold_nitrous`): Nitrous open, a fill session kept,
//!   the fill mass lock on, or tank pressure above the empty-tank limit or
//!   unknown. Back to the 50 kg cell is always allowed.
//!
//! The 8.9 kg limit always reads the 50 kg cell itself (`mass_lock`), whatever
//! the selection. Display and recording of the 1000 kg cell are unchanged.
use super::*;
use crate::fill_targets::FillSource;

pub(crate) const START_REFUSAL: &str = "Start fill is refused while the 1000 kg cell is the fill source: it does not weigh the tank during a fill. Choose the 50 kg cell as fill source.";
pub(crate) const SWITCH_REFUSAL: &str = "The fill source cannot change to the 1000 kg cell while the tank may hold nitrous (Nitrous open, a fill kept, the fill mass limit locked, or tank pressure above 30 psi or unknown). The 50 kg cell stays the fill source.";

/// Whether `cmd` starts a fill (every way it arrives).
fn starts_fill(cmd: &TelemetryCommand) -> bool {
    match cmd {
        TelemetryCommand::StartFill | TelemetryCommand::FillWithRecording { .. } => true,
        TelemetryCommand::QueuedOperator { command, .. } => starts_fill(command),
        _ => false,
    }
}

/// Start fill (and every way it arrives) with the 1000 kg cell selected.
pub(crate) fn start_refusal(source: FillSource, cmd: &TelemetryCommand) -> Option<&'static str> {
    (starts_fill(cmd) && source == FillSource::Kg1000Absolute).then_some(START_REFUSAL)
}

/// [`start_refusal`] with the station's fill source, read only for a command
/// that starts a fill: every other command (ABORT first of all) takes no lock
/// here.
pub(crate) fn start_refusal_now(state: &AppState, cmd: &TelemetryCommand) -> Option<&'static str> {
    if !starts_fill(cmd) {
        return None;
    }
    start_refusal(state.fill_targets_snapshot().fill_source, cmd)
}

/// The refusal for a change of the fill source from `current` to `next`.
/// `rt` is held by the caller.
pub(crate) fn switch_refusal(
    state: &AppState,
    rt: &Runtime,
    current: FillSource,
    next: FillSource,
) -> Option<&'static str> {
    (current != next
        && next == FillSource::Kg1000Absolute
        && fill_zero::tank_may_hold_nitrous(state, rt))
    .then_some(SWITCH_REFUSAL)
}

/// The fill source choices as `GET /api/fill_targets` serves them: each with
/// whether it can be chosen now and, if not, why.
pub(crate) fn choices(state: &AppState, current: FillSource) -> serde_json::Value {
    let rt = state.gse.lock().unwrap();
    let kg1000 = switch_refusal(state, &rt, current, FillSource::Kg1000Absolute);
    serde_json::json!([
        {"value": "kg50", "label": "50 kg loadcell (signed calibrated value)",
         "disabled": false, "reason": null},
        {"value": "kg1000_absolute", "label": "1000 kg loadcell (absolute calibrated value)",
         "disabled": kg1000.is_some(), "reason": kg1000,
         "note": "Start fill is refused with this source; the 8.9 kg limit always reads the 50 kg cell."},
    ])
}

#[cfg(test)]
#[path = "fill_source/tests.rs"]
mod tests;
