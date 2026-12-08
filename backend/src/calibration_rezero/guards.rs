//! Who owns a sensor while it may not be re-zeroed: the launch countdown and
//! fire window, a fill or GSE sequence (or loaded propellant), and an
//! automatic zero (tare) capture of the same load cell.
use super::Refusal;
use crate::state::AppState;
use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
use axum::http::StatusCode;

/// The fire window after T0 in which no channel is re-zeroed (the countdown,
/// which ends at T0, is the part before it, so T0 - 3 s is inside).
pub const FIRE_WINDOW_AFTER_T0_MS: i64 = 20_000;
pub const FIRE_WINDOW_BEFORE_T0_MS: i64 = 3_000;

/// Why a sensor matters from the countdown through the burn.
fn burn_use(sensor_id: &str, htfp_chamber: bool) -> &'static str {
    match sensor_id {
        "KG50" | "htfp_kg50" => "the 50 kg cell is the KG50 reference for load_kg during the burn",
        "KG1000" | "htfp_kg1000" => "the 1000 kg cell measures the thrust during the burn",
        crate::loadcell::CHAMBER_SENSOR => "the chamber PT measures the burn",
        "htfp_pt" if htfp_chamber => "the HTFP PT is the chamber PT and measures the burn",
        _ => "the tank pressure is live launch data",
    }
}

/// Refused during the countdown and inside the fire window
/// (T0 - 3 s .. T0 + 20 s), on the launch clock's own time base.
pub fn launch_refusal(
    clock: &LaunchClockMsg,
    now_ms: i64,
    sensor_id: &str,
    htfp_chamber: bool,
) -> Option<Refusal> {
    let why = burn_use(sensor_id, htfp_chamber);
    let t0 = crate::telemetry_task::launch_clock_t0_ms(clock);
    let in_window =
        |t0: i64| now_ms >= t0 - FIRE_WINDOW_BEFORE_T0_MS && now_ms <= t0 + FIRE_WINDOW_AFTER_T0_MS;
    match clock.kind {
        LaunchClockKind::TMinus => Some((
            StatusCode::CONFLICT,
            format!("Re-zero before the countdown: {why}. Nothing was changed."),
        )),
        LaunchClockKind::TPlus if t0.is_none_or(in_window) => Some((
            StatusCode::CONFLICT,
            format!(
                "Re-zero after the fire window (T+{} s): {why}. Nothing was changed.",
                FIRE_WINDOW_AFTER_T0_MS / 1000
            ),
        )),
        _ => None,
    }
}

/// Every owner check for `sensor_id` (`label` for messages).
pub fn owner_refusal(state: &AppState, sensor_id: &str, label: &str) -> Option<Refusal> {
    let htfp_chamber =
        crate::htfp_live::pressure_role() == crate::chamber_source::PressureRole::Chamber;
    if let Some(refusal) = launch_refusal(
        &state.launch_clock_snapshot(),
        crate::telemetry_task::procedure_clock::timestamp_ms(),
        sensor_id,
        htfp_chamber,
    ) {
        return Some(refusal);
    }
    match crate::gse::mission_fill_activity(state) {
        None => {
            return Some((
                StatusCode::CONFLICT,
                "The GSE is busy; try the re-zero again in a moment. Nothing was changed.".into(),
            ));
        }
        Some(true) => {
            return Some((
                StatusCode::CONFLICT,
                format!(
                    "A fill or GSE sequence is running or propellant is loaded: it owns {label}. Re-zero once it has finished and the tank is safe. Nothing was changed."
                ),
            ));
        }
        Some(false) => {}
    }
    if matches!(sensor_id, "KG1000" | "KG50") && state.auto_zero.lock().unwrap().pending() {
        return Some((
            StatusCode::CONFLICT,
            format!(
                "An automatic zero (tare) of {label} is running; wait for it to finish. Nothing was changed."
            ),
        ));
    }
    None
}
