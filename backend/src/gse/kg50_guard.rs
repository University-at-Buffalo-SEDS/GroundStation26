//! The 50 kg cell's calibration (zero, span, fit, input, DAQ reference) does
//! not change while the tank may hold nitrous. The fill mass limit
//! (`mass_lock`) reads this cell: a new zero taken on a loaded tank would read
//! the nitrous as nothing and release the lock (review M1, to-do 761).
use super::*;
use crate::loadcell::LoadcellCalibrationFile;

pub(crate) const REFUSAL: &str = "The 50 kg cell's calibration cannot change while the tank may hold nitrous (Nitrous open, a fill kept, the fill mass limit locked, or tank pressure above 30 psi or unknown): the 8.9 kg fill mass limit reads this cell, and a new zero on a loaded tank would hide the nitrous. Zero and calibrate the 50 kg cell with the tank empty and vented.";

/// Raw inputs at which the 50 kg cell's reading is compared before and after
/// a change (volts at the DAQ input, as the calibration maps them).
const PROBES: [f32; 9] = [-0.05, -0.01, 0.0, 0.002, 0.01, 0.02, 0.05, 0.1, 1.0];

/// Whether `after` reads the 50 kg cell differently from `before`, or
/// changes its calibration record (channel, thermal entry, input, DAQ
/// reference) at all.
pub(crate) fn kg50_changes(
    before: &LoadcellCalibrationFile,
    after: &LoadcellCalibrationFile,
) -> bool {
    let record = |cfg: &LoadcellCalibrationFile| {
        let thermal: Vec<_> = cfg
            .thermal
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("kg50"))
            .collect();
        serde_json::to_value((cfg.extra_channels.get("kg50"), thermal)).ok()
    };
    before.kg50_input != after.kg50_input
        || before.mcp_vref_v != after.mcp_vref_v
        || record(before) != record(after)
        || PROBES.iter().any(|raw| {
            let a = crate::loadcell::calibrated_weight_kg(before, "KG50", *raw);
            let b = crate::loadcell::calibrated_weight_kg(after, "KG50", *raw);
            match (a, b) {
                (Some(a), Some(b)) => (a - b).abs() > 1e-4 || a.is_nan() != b.is_nan(),
                (None, None) => false,
                _ => true,
            }
        })
}

/// Whether the tank may hold nitrous now (takes the GSE lock; call it before
/// the calibration lock, never inside it).
pub(crate) fn tank_may_hold_now(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    fill_zero::tank_may_hold_nitrous(state, &rt)
}

/// The refusal for a calibration change from `before` to `after` when
/// `tank_may_hold` (from [`tank_may_hold_now`]).
pub(crate) fn refusal(
    tank_may_hold: bool,
    before: &LoadcellCalibrationFile,
    after: &LoadcellCalibrationFile,
) -> Option<&'static str> {
    (tank_may_hold && kg50_changes(before, after)).then_some(REFUSAL)
}

#[cfg(test)]
#[path = "kg50_guard/tests.rs"]
mod tests;
