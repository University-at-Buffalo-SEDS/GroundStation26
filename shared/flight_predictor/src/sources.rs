//! Which weather a prediction flies: the station's sources and their
//! precedence, per layer (docs/flight-predictor.md, "Weather sources").
//!
//! Sources, each enabled or disabled by the station (a disabled one is
//! ignored and reported `disabled`):
//!
//! - `system` (collected by the station): the fill system's ground barometer
//!   (surface pressure and temperature, while fresh), the rocket barometer
//!   (gated: [`crate::fusion`]) and the winds estimated from the rocket's GPS
//!   track ([`crate::winds`]);
//! - `weather_provider`: the fetched forecast (winds aloft by pressure level)
//!   and the provider's current surface observation;
//! - `manual`: an operator's entry (surface values and a winds-aloft table),
//!   with its entry time and user.
//!
//! Precedence, per layer:
//!
//! 1. measured or estimated from the flight (`system`): the flight-track wind
//!    in its layers (blended by weight), the gated rocket barometer pressure
//!    (reduced to the surface);
//! 2. for the surface layer, the fill-system barometer while fresh
//!    (pressure, temperature), then the rocket barometer on the pad;
//! 3. the newer of the provider's data and the manual entry (the manual entry
//!    wins only when it was entered after the provider's newest fetch);
//! 4. the model's assumption, stated: calm, the standard atmosphere for the
//!    site, dry air, and the surface wind extrapolated aloft (power law).
use crate::flight::atmosphere;
use crate::fusion::PressureAt;
use crate::geo::round;
use crate::weather::{Level, Site, Snapshot};
use crate::winds::{self, ASSUMED, ESTIMATED, FORECAST, MANUAL, MEASURED, ProfileLevel, WindLayer};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SYSTEM: &str = "system";
pub const WEATHER_PROVIDER: &str = "weather_provider";
pub const MANUAL_SOURCE: &str = "manual";
/// The flight-track wind sets the surface wind from a layer centred this low (m AGL).
pub const SURFACE_LAYER_M: f64 = 100.0;
pub const ROCKET_BARO_LABEL: &str = "rocket barometer (gated)";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enabled {
    pub system: bool,
    pub weather_provider: bool,
    pub manual: bool,
}

impl Default for Enabled {
    fn default() -> Self {
        Self {
            system: true,
            weather_provider: false,
            manual: true,
        }
    }
}

/// The surface values of a manual entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManualSurface {
    pub wind_mps: f64,
    pub wind_from_deg: f64,
    pub gust_mps: f64,
    pub temp_c: f64,
    pub pressure_hpa: Option<f64>,
    pub relative_humidity_pct: Option<f64>,
}

impl Default for ManualSurface {
    fn default() -> Self {
        Self {
            wind_mps: 0.0,
            wind_from_deg: 0.0,
            gust_mps: 0.0,
            temp_c: 15.0,
            pressure_hpa: None,
            relative_humidity_pct: None,
        }
    }
}

/// An operator's weather entry (offline sites): surface values and a
/// winds-aloft table by height AGL, stamped with when and by whom.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManualEntry {
    pub entered_ms: i64,
    pub entered_by: String,
    pub surface: ManualSurface,
    pub levels: Vec<Level>,
}

/// The most rows a winds-aloft table may have.
pub const MAX_MANUAL_LEVELS: usize = 40;

impl ManualEntry {
    pub fn validate(&self) -> Result<(), String> {
        let s = &self.surface;
        let speed = |name: &str, v: f64| -> Result<(), String> {
            if v.is_finite() && (0.0..=60.0).contains(&v) {
                Ok(())
            } else {
                Err(format!("{name} must be within 0..60 m/s."))
            }
        };
        let dir = |v: f64| -> Result<(), String> {
            if v.is_finite() && (0.0..=360.0).contains(&v) {
                Ok(())
            } else {
                Err("Wind directions must be within 0..360°.".into())
            }
        };
        speed("Surface wind", s.wind_mps)?;
        speed("Gust", s.gust_mps)?;
        dir(s.wind_from_deg)?;
        if !(s.temp_c.is_finite() && (-40.0..=60.0).contains(&s.temp_c)) {
            return Err("Surface temperature must be within -40..60 °C.".into());
        }
        if let Some(p) = s.pressure_hpa
            && !(p.is_finite() && (500.0..=1100.0).contains(&p))
        {
            return Err("Surface pressure must be within 500..1100 hPa.".into());
        }
        if let Some(h) = s.relative_humidity_pct
            && !(h.is_finite() && (0.0..=100.0).contains(&h))
        {
            return Err("Relative humidity must be within 0..100 %.".into());
        }
        if self.levels.len() > MAX_MANUAL_LEVELS {
            return Err(format!("At most {MAX_MANUAL_LEVELS} winds-aloft rows."));
        }
        for l in &self.levels {
            if !(l.h_agl_m.is_finite() && (10.0..=30_000.0).contains(&l.h_agl_m)) {
                return Err("Winds-aloft heights must be within 10..30000 m AGL.".into());
            }
            speed("Winds-aloft speed", l.speed_mps)?;
            dir(l.from_deg)?;
            if let Some(t) = l.temp_c
                && !(t.is_finite() && (-90.0..=60.0).contains(&t))
            {
                return Err("Winds-aloft temperatures must be within -90..60 °C.".into());
            }
        }
        let mut hs: Vec<f64> = self.levels.iter().map(|l| l.h_agl_m).collect();
        hs.sort_by(f64::total_cmp);
        if hs.windows(2).any(|w| (w[1] - w[0]).abs() < 1.0) {
            return Err("Two winds-aloft rows have the same height.".into());
        }
        Ok(())
    }
}

/// The provider's current surface observation (its newest conditions).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceObs {
    pub fetched_ms: i64,
    pub valid_ms: i64,
    pub temp_c: f64,
    pub pressure_pa: Option<f64>,
    pub wind_mps: f64,
    pub wind_from_deg: f64,
    pub gust_mps: f64,
    pub relative_humidity_pct: Option<f64>,
}

/// The fill system's ground barometer: its newest values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroundBaro {
    pub t_ms: i64,
    pub pressure_pa: Option<f64>,
    pub temp_c: Option<f64>,
}

/// The rocket barometer's pressure that passed the gate.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RocketPressure {
    pub at: PressureAt,
    /// False: on the pad before launch.
    pub in_flight: bool,
}

/// Everything the station has; the enabled flags decide what is used.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceInputs {
    pub site: Site,
    pub now_ms: i64,
    pub enabled: Enabled,
    pub forecast: Option<Snapshot>,
    /// e.g. "forecast (Open-Meteo)".
    pub forecast_label: String,
    pub observation: Option<SurfaceObs>,
    pub observation_label: String,
    pub manual: Option<ManualEntry>,
    pub ground_baro: Option<GroundBaro>,
    /// The ground barometer counts while its newest values are this fresh (s).
    pub ground_baro_max_age_s: f64,
    pub rocket_pressure: Option<RocketPressure>,
    pub flight_winds: Vec<WindLayer>,
    /// Why part of `system` is unavailable (e.g. "no ground barometer channel configured").
    pub system_note: Option<String>,
    pub provider_note: Option<String>,
}

/// One surface value as used: the value, its source kind, label and age, and
/// the assumption when no source had it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SurfaceValue {
    pub value: Option<f64>,
    pub source: String,
    pub label: String,
    pub age_s: Option<f64>,
    pub note: Option<String>,
}

/// One source's state for the page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStatus {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub available: bool,
    /// The inputs it supplied to this run (`surface_wind`, `winds_aloft`, ...).
    pub used_for: Vec<String>,
    pub age_s: Option<f64>,
    pub note: Option<String>,
}

/// The weather a run flew, with every value's source.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WeatherDetail {
    /// `surface_wind` (value: speed; `from_deg` in the label's note), `wind_from_deg`,
    /// `gust`, `surface_temp_c`, `surface_pressure_pa`, `relative_humidity_pct`.
    pub surface: BTreeMap<String, SurfaceValue>,
    /// Winds aloft by height AGL, each with its source and age.
    pub layers: Vec<ProfileLevel>,
    /// Without any layer: the assumption aloft.
    pub layers_note: Option<String>,
    pub sources: Vec<SourceStatus>,
    pub pressure_altitude_m: Option<f64>,
    pub density_altitude_m: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub snapshot: Snapshot,
    pub detail: WeatherDetail,
}

fn age(now: i64, t: i64) -> Option<f64> {
    Some(round((now - t).max(0) as f64 / 1000.0, 1))
}

/// A candidate value: (value, kind, label, time).
type Cand = (f64, &'static str, String, i64);

/// The provider and manual candidates of one field, newest first: the manual
/// entry first only when it was entered after the provider's data.
fn newest(provider: Option<Cand>, manual: Option<Cand>) -> Vec<Cand> {
    match (provider, manual) {
        (Some(p), Some(m)) if m.3 > p.3 => vec![m, p],
        (Some(p), Some(m)) => vec![p, m],
        (p, m) => p.into_iter().chain(m).collect(),
    }
}

fn pick(now: i64, cands: Vec<Cand>, note: &str, fallback: Option<f64>) -> SurfaceValue {
    match cands.into_iter().next() {
        Some((v, kind, label, t)) => SurfaceValue {
            value: Some(v),
            source: kind.into(),
            label,
            age_s: age(now, t),
            note: None,
        },
        None => SurfaceValue {
            value: fallback,
            source: ASSUMED.into(),
            label: "model assumption".into(),
            age_s: None,
            note: Some(note.into()),
        },
    }
}

/// Pressure (Pa) at `h_agl` reduced to the site with the temperature offset `dt`.
fn reduce_to_surface(site_msl: f64, dt: f64, h_agl: f64, p: f64) -> f64 {
    let at_site = atmosphere(site_msl, dt, 101_325.0).1;
    let at_h = atmosphere(site_msl + h_agl.max(0.0), dt, 101_325.0).1;
    p * at_site / at_h
}

/// The weather to fly from the station's sources, by the precedence above.
pub fn resolve(i: &SourceInputs) -> Resolved {
    let now = i.now_ms;
    let en = i.enabled;
    let forecast = i.forecast.as_ref().filter(|_| en.weather_provider);
    let obs = i.observation.as_ref().filter(|_| en.weather_provider);
    let manual = i.manual.as_ref().filter(|_| en.manual);
    let ground = i
        .ground_baro
        .as_ref()
        .filter(|_| en.system)
        .filter(|g| (now - g.t_ms) as f64 / 1000.0 <= i.ground_baro_max_age_s);
    let rocket = i.rocket_pressure.filter(|_| en.system);
    let flight: &[WindLayer] = if en.system { &i.flight_winds } else { &[] };
    let manual_label = |m: &ManualEntry| {
        if m.entered_by.is_empty() {
            "manual entry".to_string()
        } else {
            format!("manual entry by {}", m.entered_by)
        }
    };
    // The provider's surface: its observation when newer than the forecast hour.
    let obs_newer = match (obs, forecast) {
        (Some(o), Some(f)) => o.fetched_ms >= f.fetched_ms,
        (Some(_), None) => true,
        _ => false,
    };
    let prov = |f: fn(&SurfaceObs) -> Option<f64>, g: fn(&Snapshot) -> Option<f64>| {
        if obs_newer {
            obs.and_then(|o| f(o).map(|v| (v, FORECAST, i.observation_label.clone(), o.fetched_ms)))
        } else {
            forecast
                .and_then(|s| g(s).map(|v| (v, FORECAST, i.forecast_label.clone(), s.fetched_ms)))
        }
    };
    let man = |f: fn(&ManualEntry) -> Option<f64>| {
        manual.and_then(|m| f(m).map(|v| (v, MANUAL, manual_label(m), m.entered_ms)))
    };
    let mut status_used: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    let mut used = |kind: &str, input: &str| {
        let id = match kind {
            MEASURED | ESTIMATED => SYSTEM,
            FORECAST => WEATHER_PROVIDER,
            MANUAL => MANUAL_SOURCE,
            _ => return,
        };
        let list = status_used.entry(id).or_default();
        if !list.iter().any(|x| x == input) {
            list.push(input.to_string());
        }
    };

    // Surface wind: the flight-track layer near the ground, else the newest.
    let low = flight
        .iter()
        .find(|l| l.h_agl_m <= SURFACE_LAYER_M && l.weight > 0.0);
    let (wind, dir) = if let Some(l) = low {
        let (s, d) = winds::speed_from(l.e_mps, l.n_mps);
        let label = winds::FLIGHT_TRACK_LABEL.to_string();
        let v = |x: f64| SurfaceValue {
            value: Some(round(x, 2)),
            source: ESTIMATED.into(),
            label: label.clone(),
            age_s: age(now, l.newest_ms),
            note: None,
        };
        (v(s), v(d))
    } else {
        let w = pick(
            now,
            newest(
                prov(|o| Some(o.wind_mps), |s| Some(s.wind_mps)),
                man(|m| Some(m.surface.wind_mps)),
            ),
            "calm (no wind source)",
            Some(0.0),
        );
        let d = pick(
            now,
            newest(
                prov(|o| Some(o.wind_from_deg), |s| Some(s.wind_from_deg)),
                man(|m| Some(m.surface.wind_from_deg)),
            ),
            "calm (no wind source)",
            Some(0.0),
        );
        (w, d)
    };
    let gust = pick(
        now,
        newest(
            prov(|o| Some(o.gust_mps), |s| Some(s.gust_mps)),
            man(|m| Some(m.surface.gust_mps)),
        ),
        "no gusts",
        Some(0.0),
    );
    let ground_label = "fill-system ground barometer".to_string();
    let mut temp_c = Vec::new();
    if let Some(g) = ground
        && let Some(t) = g.temp_c.filter(|t| t.is_finite())
    {
        temp_c.push((t, MEASURED, ground_label.clone(), g.t_ms));
    }
    temp_c.extend(newest(
        prov(|o| Some(o.temp_c), |s| Some(s.surface_temp_c)),
        man(|m| Some(m.surface.temp_c)),
    ));
    let std_temp = atmosphere(i.site.alt_msl_m, 0.0, 101_325.0).0 - 273.15;
    let temp = pick(
        now,
        temp_c,
        "standard atmosphere temperature for the site altitude",
        Some(round(std_temp, 1)),
    );
    let humidity = pick(
        now,
        newest(
            prov(|o| o.relative_humidity_pct, |s| s.relative_humidity_pct),
            man(|m| m.surface.relative_humidity_pct),
        ),
        "dry air",
        None,
    );

    // Winds aloft: the newer of the forecast's and the manual table, then the
    // flight estimates over it.
    let f_levels = forecast.filter(|f| !f.levels.is_empty()).map(|f| {
        let a = age(now, f.fetched_ms);
        (
            f.fetched_ms,
            f.levels
                .iter()
                .map(|l| ProfileLevel::from_level(l, FORECAST, &i.forecast_label, a))
                .collect::<Vec<_>>(),
        )
    });
    let m_levels = manual.filter(|m| !m.levels.is_empty()).map(|m| {
        let a = age(now, m.entered_ms);
        let mut ls: Vec<ProfileLevel> = m
            .levels
            .iter()
            .map(|l| ProfileLevel::from_level(l, MANUAL, &manual_label(m), a))
            .collect();
        ls.sort_by(|a, b| a.h_agl_m.total_cmp(&b.h_agl_m));
        (m.entered_ms, ls)
    });
    let base = match (f_levels, m_levels) {
        (Some(f), Some(m)) if m.0 > f.0 => m.1,
        (Some(f), _) => f.1,
        (None, Some(m)) => m.1,
        (None, None) => Vec::new(),
    };
    let layers = winds::blend(&base, flight, now);
    let layers_note = layers.is_empty().then(|| {
        "model assumption: the surface wind extrapolated aloft (power-law shear)".to_string()
    });

    // The snapshot (temperature first: the pressure reduction needs it).
    let wind_src = wind.source.clone();
    let wind_t = match wind_src.as_str() {
        ESTIMATED => now,
        _ => wind.age_s.map(|a| now - (a * 1000.0) as i64).unwrap_or(now),
    };
    let mut snap = Snapshot {
        provider: match wind_src.as_str() {
            FORECAST => "open_meteo".into(),
            MANUAL => "manual".into(),
            ESTIMATED => "flight".into(),
            _ => "assumed".into(),
        },
        fetched_ms: wind_t,
        valid_time_ms: now,
        request_url: forecast.and_then(|f| f.request_url.clone()),
        surface_temp_c: temp.value.unwrap_or(std_temp),
        surface_pressure_pa: None,
        wind_mps: wind.value.unwrap_or(0.0),
        wind_from_deg: dir.value.unwrap_or(0.0),
        gust_mps: gust.value.unwrap_or(0.0),
        levels: layers.iter().map(ProfileLevel::level).collect(),
        site: i.site,
        relative_humidity_pct: humidity.value,
        pressure_source: None,
    };
    let dt = snap.column_temp_offset_k();
    let mut p_cands: Vec<Cand> = Vec::new();
    if let Some(r) = rocket.filter(|r| r.in_flight) {
        p_cands.push((
            reduce_to_surface(i.site.alt_msl_m, dt, r.at.h_agl_m, r.at.pressure_pa),
            MEASURED,
            format!(
                "{ROCKET_BARO_LABEL}, {:.1} hPa at {:.0} m AGL, reduced to the surface",
                r.at.pressure_pa / 100.0,
                r.at.h_agl_m
            ),
            r.at.t_ms,
        ));
    }
    if let Some(g) = ground
        && let Some(p) = g.pressure_pa.filter(|p| p.is_finite())
    {
        p_cands.push((p, MEASURED, ground_label.clone(), g.t_ms));
    }
    if let Some(r) = rocket.filter(|r| !r.in_flight) {
        p_cands.push((
            reduce_to_surface(i.site.alt_msl_m, dt, r.at.h_agl_m, r.at.pressure_pa),
            MEASURED,
            format!("{ROCKET_BARO_LABEL} on the pad"),
            r.at.t_ms,
        ));
    }
    p_cands.extend(newest(
        prov(|o| o.pressure_pa, |s| s.surface_pressure_pa),
        man(|m| m.surface.pressure_hpa.map(|p| p * 100.0)),
    ));
    let pressure = pick(
        now,
        p_cands,
        "standard atmosphere for the site altitude",
        None,
    );
    snap.surface_pressure_pa = pressure.value.map(|p| round(p, 1));
    if pressure.source == MEASURED {
        snap.pressure_source = Some(pressure.label.clone());
    }

    for (key, v) in [
        ("surface_wind", &wind),
        ("wind_from_deg", &dir),
        ("gust", &gust),
        ("surface_temp_c", &temp),
        ("surface_pressure_pa", &pressure),
        ("relative_humidity_pct", &humidity),
    ] {
        used(&v.source, key);
    }
    for l in &layers {
        used(&l.source, "winds_aloft");
    }

    // Pressure and density altitude at the site.
    let p_site = snap
        .surface_pressure_pa
        .unwrap_or_else(|| atmosphere(i.site.alt_msl_m, 0.0, 101_325.0).1);
    let tv = snap.surface_temp_c + 273.15 + snap.humidity_offset_k();
    let rho = p_site / (287.053 * tv);
    let pressure_altitude = 44_330.77 * (1.0 - (p_site / 101_325.0).powf(0.190_263));
    let density_altitude = 44_330.77 * (1.0 - (rho / 1.225).powf(0.234_969));

    let mut surface = BTreeMap::new();
    for (k, v) in [
        ("surface_wind", wind),
        ("wind_from_deg", dir),
        ("gust", gust),
        ("surface_temp_c", temp),
        ("surface_pressure_pa", pressure),
        ("relative_humidity_pct", humidity),
    ] {
        surface.insert(k.to_string(), v);
    }

    let src_age = |t: Option<i64>| t.and_then(|t| age(now, t));
    let newest_fetch = [
        i.forecast.as_ref().map(|f| f.fetched_ms),
        i.observation.as_ref().map(|o| o.fetched_ms),
    ]
    .into_iter()
    .flatten()
    .max();
    let system_t = [
        i.ground_baro.as_ref().map(|g| g.t_ms),
        i.rocket_pressure.map(|r| r.at.t_ms),
        i.flight_winds.iter().map(|l| l.newest_ms).max(),
    ]
    .into_iter()
    .flatten()
    .max();
    let status = |id: &'static str,
                  label: &str,
                  enabled: bool,
                  available: bool,
                  t: Option<i64>,
                  note: Option<String>| SourceStatus {
        id: id.into(),
        label: label.into(),
        enabled,
        available,
        used_for: status_used.get(id).cloned().unwrap_or_default(),
        age_s: src_age(t),
        note: if enabled {
            note
        } else {
            Some("disabled".into())
        },
    };
    let sources = vec![
        status(
            SYSTEM,
            "Station-collected (ground barometer, rocket barometer, flight track)",
            en.system,
            ground.is_some() || rocket.is_some() || !flight.is_empty(),
            system_t,
            i.system_note.clone(),
        ),
        status(
            WEATHER_PROVIDER,
            "Weather provider (internet forecast and observation)",
            en.weather_provider,
            i.forecast.is_some() || i.observation.is_some(),
            newest_fetch,
            i.provider_note.clone(),
        ),
        status(
            MANUAL_SOURCE,
            "Manual entry",
            en.manual,
            i.manual.is_some(),
            i.manual.as_ref().map(|m| m.entered_ms),
            i.manual.as_ref().map(|m| {
                if m.entered_by.is_empty() {
                    "entered".to_string()
                } else {
                    format!("entered by {}", m.entered_by)
                }
            }),
        ),
    ];
    Resolved {
        snapshot: snap,
        detail: WeatherDetail {
            surface,
            layers,
            layers_note,
            sources,
            pressure_altitude_m: Some(round(pressure_altitude, 0)),
            density_altitude_m: Some(round(density_altitude, 0)),
        },
    }
}
