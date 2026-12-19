//! The SEDS flight predictor (docs/flight-predictor.md).
//!
//! The prediction math with no station runtime: the flight model ported from
//! tools/flight_profile (`flight`), the motor models (`hybrid`, `hybrid_fit`,
//! `motor`, `n2o`), the weather snapshot (`weather`), the post-landing drift
//! (`drift`) and one prediction run with plain serde inputs, a versioned model
//! and plain serde outputs (`predict`). The ground station's apogee planner,
//! flight plans and live predictor use it; the `flight-predict` CLI runs the
//! same model outside the station.
pub mod band;
pub mod boost;
pub mod drift;
pub mod flight;
pub mod fusion;
pub mod geo;
pub mod hybrid;
pub mod hybrid_fit;
pub mod inflight;
pub mod motor;
pub mod n2o;
pub mod predict;
pub mod sources;
pub mod weather;
pub mod winds;

/// The run tank's measured volume: 967.45 in³ (Rylan, 2026-11-23), as
/// `run_tank_volume_l` in tools/flight_profile/vehicle.json (a test checks they agree).
pub const DEFAULT_TANK_VOLUME_L: f64 = 15.8537;

#[cfg(test)]
mod boost_tests;
#[cfg(test)]
mod fusion_tests;
#[cfg(test)]
mod sources_tests;
#[cfg(test)]
mod tests;
