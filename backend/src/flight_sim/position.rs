//! Where the simulated rocket is over the ground: the origin plus its wind
//! drift, plus the receiver's slow wander on the RF fix.
//!
//! Without the FC's attitude (crate::vehicle_attitude, which the maps and
//! watches use whenever there is one) the maps point the rocket glyph along
//! its last movement of a few metres (3 m in 3D, 5 m in 2D). The fix used to carry fresh ±0.00002° (±2.2 m)
//! noise on every report while the flight moved only ~2 m sideways in total,
//! so the glyph followed the noise and spun on the pad and in flight. Now:
//!
//! - the wander is smooth and small (`WANDER_M` per axis, periods of tens of
//!   seconds), as a real receiver's error is, so a resting rocket's fixes stay
//!   well inside a metre or two of each other;
//! - from Launch until Landed the rocket drifts downwind at `DRIFT_MPS` along
//!   `DRIFT_BEARING_DEG`, so its course is that bearing.

use super::*;

/// Horizontal drift speed while airborne (m/s).
pub(super) const DRIFT_MPS: f32 = 4.0;
/// Drift direction, degrees clockwise from north.
pub(super) const DRIFT_BEARING_DEG: f32 = 40.0;
/// Peak receiver wander per axis (m).
pub(super) const WANDER_M: f64 = 0.25;
const M_PER_DEG_LAT: f64 = 111_320.0;

impl FlightSimState {
    /// Whether the rocket is in the air (drifting): launched and not yet down.
    pub(super) fn drifting(&self) -> bool {
        self.launch_time_ms.is_some()
            && !matches!(
                self.flight_state,
                FlightState::Landed | FlightState::Recovery
            )
    }

    /// Advance the drift by `dt_s` while airborne.
    pub(super) fn advance_drift(&mut self, dt_s: f32) {
        if self.drifting() {
            self.drift_m += DRIFT_MPS * dt_s.max(0.0);
        }
    }

    /// The drift's (north, east) velocity (m/s).
    pub(super) fn drift_velocity_ne(&self) -> [f32; 2] {
        if !self.drifting() {
            return [0.0, 0.0];
        }
        let bearing = DRIFT_BEARING_DEG.to_radians();
        [DRIFT_MPS * bearing.cos(), DRIFT_MPS * bearing.sin()]
    }

    /// The true position (lat, lon degrees): the origin plus the drift.
    pub(super) fn ground_position_deg(&self) -> (f64, f64) {
        let bearing = f64::from(DRIFT_BEARING_DEG).to_radians();
        let d = f64::from(self.drift_m);
        offset_deg(
            self.origin.lat_deg,
            self.origin.lon_deg,
            d * bearing.cos(),
            d * bearing.sin(),
        )
    }

    /// The RF receiver's fix (lat, lon degrees): the true position plus a
    /// smooth, bounded wander that depends only on the time.
    pub(super) fn gps_fix_deg(&self, now_ms: u64) -> (f64, f64) {
        let (lat, lon) = self.ground_position_deg();
        let [north, east] = wander_m(now_ms);
        offset_deg(lat, lon, north, east)
    }
}

/// The receiver's wander (north, east metres) at `now_ms`: two slow sines,
/// each within ±`WANDER_M`.
pub(super) fn wander_m(now_ms: u64) -> [f64; 2] {
    let t = (now_ms % 3_600_000) as f64 / 1000.0;
    let tau = std::f64::consts::TAU;
    [
        WANDER_M * (tau * t / 47.0 + 0.7).sin(),
        WANDER_M * (tau * t / 61.0 + 2.1).sin(),
    ]
}

fn offset_deg(lat: f64, lon: f64, north_m: f64, east_m: f64) -> (f64, f64) {
    let m_per_deg_lon = (M_PER_DEG_LAT * lat.to_radians().cos()).max(1.0);
    (lat + north_m / M_PER_DEG_LAT, lon + east_m / m_per_deg_lon)
}
