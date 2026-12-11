//! Where the simulated rocket sits: the station's configured site.
//!
//! The origin is, in order: the configured FC launch site
//! (`crate::launch_site::configured`, `data/fc_launch_site.json`), the saved
//! pad position (`crate::antenna::positions`), else the built-in default. It is
//! read at start, at Reset Sim and when a simulated Launch is dispatched (not
//! during a flight), so a changed site takes effect on the next run without a
//! restart.

use super::*;

/// The simulated rocket's pad position. f64 so the configured site keeps its
/// precision until the f32 wire values are formed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SimOrigin {
    pub(crate) lat_deg: f64,
    pub(crate) lon_deg: f64,
    /// Pad height above mean sea level when the configuration gives one.
    /// `GPS_NAV` reports MSL, so the simulated fix adds the flight's height
    /// above the pad to it; without one the fix keeps reporting the height
    /// above the pad (the previous behaviour).
    pub(crate) alt_msl_m: Option<f64>,
}

/// The origin used when no launch site or pad is configured.
pub(crate) const DEFAULT_ORIGIN: SimOrigin = SimOrigin {
    lat_deg: 31.7619,
    lon_deg: -106.485,
    alt_msl_m: None,
};

/// The configured launch site, else the saved pad, else the default.
pub(crate) fn resolve(
    site: Option<crate::launch_site::Site>,
    pad: Option<&crate::antenna::positions::Coordinate>,
) -> SimOrigin {
    if let Some(site) = site {
        return SimOrigin {
            lat_deg: site.lat_deg,
            lon_deg: site.lon_deg,
            alt_msl_m: Some(site.alt_msl_m),
        };
    }
    if let Some(pad) = pad {
        return SimOrigin {
            lat_deg: pad.latitude,
            lon_deg: pad.longitude,
            alt_msl_m: pad.altitude_m,
        };
    }
    DEFAULT_ORIGIN
}

/// The origin the station's configuration gives now.
pub(crate) fn configured_origin(state: &crate::state::AppState) -> SimOrigin {
    resolve(
        crate::launch_site::configured(state),
        crate::antenna::positions::saved_pad().as_ref(),
    )
}

impl FlightSimState {
    /// Takes `origin` unless a simulated flight is under way (its track
    /// stays where it started).
    pub(super) fn move_origin(&mut self, origin: SimOrigin) {
        if self.launch_sequence_started_ms.is_none() && self.launch_time_ms.is_none() {
            self.origin = origin;
        }
    }
}

/// Re-reads the configured origin into the testing-mode model (no-op outside
/// testing).
pub(crate) fn refresh_origin(state: &crate::state::AppState) {
    if !crate::runtime_mode::is_testing() {
        return;
    }
    let origin = configured_origin(state);
    sim()
        .lock()
        .expect("flight sim mutex poisoned")
        .move_origin(origin);
}

/// The model's current origin (also used by the random dummy packets).
pub(crate) fn current_origin() -> SimOrigin {
    sim().lock().map(|s| s.origin).unwrap_or(DEFAULT_ORIGIN)
}
