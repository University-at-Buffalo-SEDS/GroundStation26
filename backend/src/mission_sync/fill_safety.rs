//! Fill safety checks on imported mission settings. A refused change is not
//! an error: it waits quietly, like the other safe-state checks of `step`, so
//! the settings queued behind it are not blocked by a failure (to-do 761).
use super::*;

/// Whether an imported fill-targets change must wait: it would make the
/// 1000 kg cell the fill source while the tank may hold nitrous
/// (`gse::fill_source::switch_refusal`).
pub(super) fn fill_change_waits(
    state: &AppState,
    gse: &crate::gse::Runtime,
    current: &settings::Settings,
    pending: &paired_settings::coordinator::Pending,
) -> anyhow::Result<bool> {
    if pending.key != settings::FILL {
        return Ok(false);
    }
    let next = current.replace(pending)?;
    Ok(crate::gse::fill_source::switch_refusal(
        state,
        gse,
        current.fill.fill_source,
        next.fill.fill_source,
    )
    .is_some())
}

/// Whether an imported calibration must wait: it changes the 50 kg cell
/// (zero, span, fit or input) while the tank may hold nitrous
/// (`gse::kg50_guard`).
pub(super) fn calibration_change_waits(
    tank_may_hold: bool,
    calibration: &loadcell::LoadcellCalibrationFile,
    preview: &loadcell::LoadcellCalibrationFile,
) -> bool {
    crate::gse::kg50_guard::refusal(tank_may_hold, calibration, preview).is_some()
}

#[cfg(test)]
#[path = "fill_safety_tests.rs"]
mod tests;
