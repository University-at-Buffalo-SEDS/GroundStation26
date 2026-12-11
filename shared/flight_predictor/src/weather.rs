//! The weather a prediction flies: the snapshot, manual entry and the flight
//! environment it gives (the station fetches forecasts: backend
//! apogee_planner/open_meteo.rs; docs/apogee-planner.md section 3).
use crate::flight::{Environment, WindProfile, atmosphere, wind_vector};
use serde::{Deserialize, Serialize};

/// A manual Fetch closer than this to the previous request returns the cache.
pub const MIN_FETCH_INTERVAL_MS: i64 = 60_000;
/// The `auto` source refreshes a forecast older than this before a compute.
pub const AUTO_REFRESH_MS: i64 = 30 * 60_000;
/// The `auto` source flies a cached forecast up to this old; older, manual entry.
pub const AUTO_MAX_AGE_MS: i64 = 12 * 3_600_000;
/// Aloft temperatures up to this height AGL set the flight's temperature offset.
pub const COLUMN_TOP_M: f64 = 4_000.0;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Site {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Level {
    pub h_agl_m: f64,
    pub speed_mps: f64,
    pub from_deg: f64,
    #[serde(default)]
    pub temp_c: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    /// "manual" or "open_meteo".
    pub provider: String,
    pub fetched_ms: i64,
    pub valid_time_ms: i64,
    #[serde(default)]
    pub request_url: Option<String>,
    pub surface_temp_c: f64,
    /// None: standard pressure for the site.
    pub surface_pressure_pa: Option<f64>,
    pub wind_mps: f64,
    pub wind_from_deg: f64,
    pub gust_mps: f64,
    #[serde(default)]
    pub levels: Vec<Level>,
    pub site: Site,
    /// Surface relative humidity (%): moist air is lighter (virtual temperature).
    #[serde(default)]
    pub relative_humidity_pct: Option<f64>,
    /// Where the surface pressure came from when not the provider's own
    /// ("FC barometer on the pad").
    #[serde(default)]
    pub pressure_source: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ManualWeather {
    pub surface_temp_c: f64,
    pub surface_pressure_hpa: Option<f64>,
    pub wind_mps: f64,
    pub wind_from_deg: f64,
    pub gust_mps: f64,
    pub wind_1km_mps: Option<f64>,
    pub wind_1km_from_deg: Option<f64>,
    pub wind_3km_mps: Option<f64>,
    pub wind_3km_from_deg: Option<f64>,
    pub relative_humidity_pct: Option<f64>,
}

impl Default for ManualWeather {
    fn default() -> Self {
        Self {
            surface_temp_c: 20.0,
            surface_pressure_hpa: None,
            wind_mps: 4.0,
            wind_from_deg: 300.0,
            gust_mps: 1.0,
            wind_1km_mps: None,
            wind_1km_from_deg: None,
            wind_3km_mps: None,
            wind_3km_from_deg: None,
            relative_humidity_pct: None,
        }
    }
}

impl ManualWeather {
    pub fn validate(&self) -> Result<(), String> {
        let finite = |x: f64| x.is_finite();
        if !(-40.0..=60.0).contains(&self.surface_temp_c) {
            return Err("Surface temperature must be within -40..60 °C.".into());
        }
        if let Some(p) = self.surface_pressure_hpa {
            if !(500.0..=1100.0).contains(&p) {
                return Err("Surface pressure must be within 500..1100 hPa.".into());
            }
        }
        if let Some(h) = self.relative_humidity_pct {
            if !h.is_finite() || !(0.0..=100.0).contains(&h) {
                return Err("Relative humidity must be within 0..100 %.".into());
            }
        }
        for (name, v) in [
            ("Wind", Some(self.wind_mps)),
            ("Gust", Some(self.gust_mps)),
            ("1 km wind", self.wind_1km_mps),
            ("3 km wind", self.wind_3km_mps),
        ] {
            if let Some(v) = v {
                if !finite(v) || !(0.0..=60.0).contains(&v) {
                    return Err(format!("{name} must be within 0..60 m/s."));
                }
            }
        }
        for d in [
            Some(self.wind_from_deg),
            self.wind_1km_from_deg,
            self.wind_3km_from_deg,
        ]
        .into_iter()
        .flatten()
        {
            if !finite(d) || !(0.0..=360.0).contains(&d) {
                return Err("Wind directions must be within 0..360°.".into());
            }
        }
        Ok(())
    }

    pub fn snapshot(&self, site: Site, now_ms: i64, valid_ms: i64) -> Snapshot {
        let mut levels = Vec::new();
        for (h, s, d) in [
            (1000.0, self.wind_1km_mps, self.wind_1km_from_deg),
            (3000.0, self.wind_3km_mps, self.wind_3km_from_deg),
        ] {
            if let Some(s) = s {
                levels.push(Level {
                    h_agl_m: h,
                    speed_mps: s,
                    from_deg: d.unwrap_or(self.wind_from_deg),
                    temp_c: None,
                });
            }
        }
        Snapshot {
            provider: "manual".into(),
            fetched_ms: now_ms,
            valid_time_ms: valid_ms,
            request_url: None,
            surface_temp_c: self.surface_temp_c,
            surface_pressure_pa: Some(
                self.surface_pressure_hpa
                    .map(|p| p * 100.0)
                    .unwrap_or_else(|| crate::flight::atmosphere(site.alt_msl_m, 0.0, 101325.0).1),
            ),
            wind_mps: self.wind_mps,
            wind_from_deg: self.wind_from_deg,
            gust_mps: self.gust_mps,
            levels,
            site,
            relative_humidity_pct: self.relative_humidity_pct,
            pressure_source: None,
        }
    }
}

/// Coordinates rounded to 0.01° (~1 km): enough for a forecast grid cell.
pub fn rounded(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

impl Snapshot {
    /// Still air at 15 °C and standard pressure over `site`.
    pub fn calm(site: Site) -> Self {
        Self {
            provider: "manual".into(),
            fetched_ms: 0,
            valid_time_ms: 0,
            request_url: None,
            surface_temp_c: 15.0,
            surface_pressure_pa: None,
            wind_mps: 0.0,
            wind_from_deg: 0.0,
            gust_mps: 0.0,
            levels: Vec::new(),
            site,
            relative_humidity_pct: None,
            pressure_source: None,
        }
    }
    /// Flight-model environment: atmosphere shifted to the observed surface,
    /// wind profile through the levels.
    pub fn environment(&self, shear_exp: f64, cap: f64) -> Environment {
        let dt = self.column_temp_offset_k() + self.humidity_offset_k();
        let p_sl = sea_level_pressure(self.site.alt_msl_m, dt, self.surface_pressure_pa);
        let mut wind = WindProfile::power_law(self.wind_mps, self.wind_from_deg, shear_exp, cap);
        wind.levels = self
            .levels
            .iter()
            .map(|l| {
                let (e, n) = wind_vector(l.speed_mps, l.from_deg);
                (l.h_agl_m, e, n)
            })
            .collect();
        Environment {
            site_msl_m: self.site.alt_msl_m,
            site_lat_deg: self.site.lat_deg,
            temp_offset_k: dt,
            p_sl_pa: p_sl,
            wind,
            gusts: None,
        }
    }
    /// The USSA-76 temperature offset (K) at one height AGL from a measured temperature.
    fn offset_at(&self, h_agl: f64, temp_c: f64) -> f64 {
        let (t_std, ..) = atmosphere(self.site.alt_msl_m + h_agl, 0.0, 101_325.0);
        temp_c + 273.15 - t_std
    }
    /// The flight's temperature offset (K): the height-weighted mean of the
    /// observed offsets from the surface up to [`COLUMN_TOP_M`] (forecast
    /// levels with a temperature), else the surface offset. The rocket flies
    /// through the column, so an inversion or a warm layer aloft counts.
    pub fn column_temp_offset_k(&self) -> f64 {
        let mut pts = vec![(0.0, self.offset_at(0.0, self.surface_temp_c))];
        for l in &self.levels {
            if let Some(t) = l.temp_c.filter(|t| t.is_finite())
                && l.h_agl_m > 0.0
                && l.h_agl_m <= COLUMN_TOP_M
            {
                pts.push((l.h_agl_m, self.offset_at(l.h_agl_m, t)));
            }
        }
        if pts.len() < 2 {
            return pts[0].1;
        }
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let span = pts[pts.len() - 1].0 - pts[0].0;
        if span <= 0.0 {
            return pts[0].1;
        }
        pts.windows(2)
            .map(|w| 0.5 * (w[0].1 + w[1].1) * (w[1].0 - w[0].0))
            .sum::<f64>()
            / span
    }
    /// Water vapour lightens the air: the virtual temperature excess (K) at
    /// the surface humidity (Magnus vapour pressure), applied as an offset.
    pub fn humidity_offset_k(&self) -> f64 {
        let Some(rh) = self.relative_humidity_pct.filter(|h| h.is_finite()) else {
            return 0.0;
        };
        let t = self.surface_temp_c;
        let e_hpa = rh.clamp(0.0, 100.0) / 100.0 * 6.1094 * (17.625 * t / (t + 243.04)).exp();
        let p_hpa = self
            .surface_pressure_pa
            .unwrap_or_else(|| atmosphere(self.site.alt_msl_m, 0.0, 101_325.0).1)
            / 100.0;
        let tk = t + 273.15;
        tk * (1.0 / (1.0 - 0.378 * e_hpa / p_hpa) - 1.0)
    }
    /// 1σ temperature (°C) and wind (m/s) uncertainty: larger for manual
    /// entry, growing with forecast lead time.
    pub fn sigmas(&self, launch_ms: i64) -> (f64, f64) {
        let lead_h = ((launch_ms - self.fetched_ms).max(0) as f64) / 3.6e6;
        // A manual entry or the model's assumption is less certain than a forecast.
        let (t, w) = if matches!(self.provider.as_str(), "manual" | "assumed") {
            (3.0, 2.0)
        } else {
            (1.5 + 0.2 * lead_h, 1.5 + 0.25 * lead_h)
        };
        (t.min(8.0), (w + self.gust_mps).min(10.0))
    }
}

/// The sea-level pressure (Pa) that gives `pressure_pa` at the site with the
/// temperature offset `dt` (standard 101 325 Pa when no pressure is known).
pub fn sea_level_pressure(site_msl: f64, dt: f64, pressure_pa: Option<f64>) -> f64 {
    match pressure_pa {
        Some(p) if p.is_finite() && p > 10_000.0 => {
            let model = atmosphere(site_msl, dt, 101_325.0).1;
            101_325.0 * p / model
        }
        _ => 101_325.0,
    }
}
