//! Open-Meteo for one launch hour: which endpoint, the request, and reading
//! the answer (docs/launch-weather.md).
//!
//! Ported from FlightForge's `crates/gs-sim-core/src/site.rs` (Rylan Meilutis,
//! GPL-2.0-or-later) so the station and FlightForge agree: the same
//! endpoints and base parameters (position rounded to 0.01°, the altitude as
//! `elevation`, `wind_speed_unit=ms`, `timezone=GMT`, one hour or one day),
//! the same surface fields, the same pressure handling (the pressure AT the
//! site: `surface_pressure` for the sent elevation, else `pressure_msl`
//! converted with the site's air temperature, never sea-level pressure as the
//! site pressure), the same unit and altitude checks, the same standard
//! atmosphere and the same rule that typed values stay
//! ([`Conditions::update`]). The station adds the wind profile aloft
//! (pressure levels from the forecast endpoint; 100 m wind from the archive,
//! which has no pressure levels), surface humidity and gusts.
use serde::{Deserialize, Serialize};

pub const HPA_PER_PSI: f64 = 68.947_57;
const SEA_LEVEL_HPA: f64 = 1013.25;
/// Cooling with height in K/m, and the exponent that belongs to it.
const LAPSE: f64 = 0.0065;
const EXPONENT: f64 = 5.255_88;
pub const SERVICE: &str = "Open-Meteo.com";

pub const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
pub const ARCHIVE_URL: &str = "https://archive-api.open-meteo.com/v1/archive";
/// Days before today (UTC) still asked of the forecast endpoint; older days
/// go to the archive (FlightForge: "for days more than about 90 days ago").
pub const ARCHIVE_AFTER_DAYS: i64 = 90;
/// The forecast endpoint's reach ahead.
pub const FORECAST_DAYS_AHEAD: i64 = 16;
/// FlightForge's surface fields, in its order.
const FIELDS: &str =
    "temperature_2m,surface_pressure,pressure_msl,wind_speed_10m,wind_direction_10m";
/// The station's additions on both endpoints.
const EXTRA_FIELDS: &str = "relative_humidity_2m,wind_gusts_10m";
/// The archive's only wind above 10 m.
const ARCHIVE_ALOFT: &str = "wind_speed_100m,wind_direction_100m";
/// The wind profile's pressure levels (the apogee planner's: 1000..500 hPa,
/// from below any launch site to well above 10k ft AGL).
pub const PRESSURE_LEVELS: [u32; 10] = crate::apogee_planner::weather::PRESSURE_LEVELS;

/// Where a value comes from (FlightForge's `Source`, same names on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Typed,
    Map,
    Device,
    SavedSite,
    GroundStation,
    Rocket,
    LaunchSite,
    OtherStation,
    /// Measured by the station, for values other than the place.
    Station,
    ElevationService,
    WeatherService,
    StandardAtmosphere,
}

/// A value with where it comes from. `time` is what it is for, `fetched` when
/// it was fetched (UTC, 2026-12-10T07:00:00Z).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Value {
    pub value: f64,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_m: Option<f64>,
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched: Option<String>,
}

/// FlightForge's `conditions` block, plus the station's humidity and gusts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Conditions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<Place>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub altitude_m: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressure_psia: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_m_s: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_from_deg: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_humidity_pct: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wind_gust_m_s: Option<Value>,
}

impl Conditions {
    /// Takes over new weather. What a person typed stays.
    pub fn update(&mut self, new: Conditions) {
        for (old, new) in [
            (&mut self.pressure_psia, new.pressure_psia),
            (&mut self.temperature_c, new.temperature_c),
            (&mut self.wind_m_s, new.wind_m_s),
            (&mut self.wind_from_deg, new.wind_from_deg),
            (&mut self.relative_humidity_pct, new.relative_humidity_pct),
            (&mut self.wind_gust_m_s, new.wind_gust_m_s),
        ] {
            if old.as_ref().is_none_or(|v| v.source != Source::Typed) {
                // Also when there is no new value: the old one was for another place or hour.
                *old = new;
            }
        }
    }
}

/// One level of the wind profile, above the site.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Level {
    pub height_agl_m: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure_hpa: Option<f64>,
    pub speed_m_s: f64,
    pub from_deg: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature_c: Option<f64>,
}

/// Pressure at the site from pressure reduced to sea level, with the air temperature at the site.
pub fn from_sea_level_hpa(sea_level_hpa: f64, altitude_m: f64, air_c: f64) -> f64 {
    let drop = LAPSE * altitude_m;
    sea_level_hpa * (1.0 - drop / (air_c + 273.15 + drop)).powf(EXPONENT)
}

/// Without weather: standard atmosphere, an estimate. It has no wind.
pub fn standard(altitude_m: f64, hour: &str) -> Conditions {
    let value = |value| {
        Some(Value {
            value,
            source: Source::StandardAtmosphere,
            from: None,
            time: hour.into(),
            fetched: None,
        })
    };
    Conditions {
        pressure_psia: value(
            from_sea_level_hpa(SEA_LEVEL_HPA, altitude_m, 15.0 - LAPSE * altitude_m) / HPA_PER_PSI,
        ),
        temperature_c: value(15.0 - LAPSE * altitude_m),
        ..Conditions::default()
    }
}

/// Which endpoint serves an hour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Endpoint {
    Forecast,
    Archive,
}

/// The endpoint for `hour_ms` seen from `now_ms`: the archive for days more
/// than [`ARCHIVE_AFTER_DAYS`] before today (UTC), the forecast endpoint for
/// the rest up to [`FORECAST_DAYS_AHEAD`] ahead; None beyond that (no
/// forecast exists yet).
pub fn endpoint_for(hour_ms: i64, now_ms: i64) -> Option<Endpoint> {
    const DAY: i64 = 86_400_000;
    let (day, today) = (hour_ms.div_euclid(DAY), now_ms.div_euclid(DAY));
    if day < today - ARCHIVE_AFTER_DAYS {
        Some(Endpoint::Archive)
    } else if day <= today + FORECAST_DAYS_AHEAD {
        Some(Endpoint::Forecast)
    } else {
        None
    }
}

/// The weather request for one hour (UTC, 2026-12-10T07:00). It holds the
/// position rounded to about 1 km, the altitude and the hour, nothing else.
/// The altitude is always sent: it decides the pressure.
pub fn weather_url(
    latitude: f64,
    longitude: f64,
    altitude_m: f64,
    hour: &str,
    endpoint: Endpoint,
) -> String {
    let archive = endpoint == Endpoint::Archive;
    let base = if archive { ARCHIVE_URL } else { FORECAST_URL };
    let when = if archive {
        let day = hour.split('T').next().unwrap_or(hour);
        format!("start_date={day}&end_date={day}")
    } else {
        format!("start_hour={hour}&end_hour={hour}")
    };
    let mut fields = format!("{FIELDS},{EXTRA_FIELDS}");
    if archive {
        fields.push(',');
        fields.push_str(ARCHIVE_ALOFT);
    } else {
        for l in PRESSURE_LEVELS {
            for v in [
                "temperature",
                "wind_speed",
                "wind_direction",
                "geopotential_height",
            ] {
                fields.push_str(&format!(",{v}_{l}hPa"));
            }
        }
    }
    format!(
        "{base}?latitude={latitude:.2}&longitude={longitude:.2}&elevation={altitude_m:.0}&hourly={fields}&wind_speed_unit=ms&timezone=GMT&{when}"
    )
}

/// What one answer gave: the surface and the profile aloft.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub conditions: Conditions,
    pub wind_profile: Vec<Level>,
}

/// Reads the answer to [`weather_url`]. The error is a text for the user.
pub fn read_weather(
    body: &str,
    altitude_m: f64,
    hour: &str,
    fetched: &str,
) -> Result<Reading, String> {
    let answer: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| "The weather service sent an unreadable answer.".to_string())?;
    if let Some(reason) = answer["reason"].as_str() {
        return Err(format!("The weather service refused the request: {reason}"));
    }
    let same_altitude = answer["elevation"]
        .as_f64()
        .is_some_and(|m| (m - altitude_m).abs() <= 1.0);
    if !same_altitude {
        return Err("The weather service answered for another altitude.".into());
    }
    let hourly = &answer["hourly"];
    let at = hourly["time"]
        .as_array()
        .and_then(|times| times.iter().position(|t| t.as_str() == Some(hour)))
        .ok_or("The weather service has no values for this hour.")?;
    let get = |name: &str, unit: &str| {
        (answer["hourly_units"][name].as_str() == Some(unit))
            .then(|| hourly[name][at].as_f64())
            .flatten()
            .filter(|x| x.is_finite())
    };
    let air = get("temperature_2m", "°C");
    let pressure = get("surface_pressure", "hPa")
        .or_else(|| {
            Some(from_sea_level_hpa(
                get("pressure_msl", "hPa")?,
                altitude_m,
                air?,
            ))
        })
        .ok_or("The weather service has no pressure for this hour.")?;
    let value = |value: Option<f64>| {
        value.map(|value| Value {
            value,
            source: Source::WeatherService,
            from: Some(SERVICE.into()),
            time: format!("{hour}:00Z"),
            fetched: Some(fetched.into()),
        })
    };
    let wind = get("wind_speed_10m", "m/s");
    let conditions = Conditions {
        pressure_psia: value(Some(pressure / HPA_PER_PSI)),
        temperature_c: value(air),
        wind_m_s: value(wind),
        wind_from_deg: value(get("wind_direction_10m", "°")),
        relative_humidity_pct: value(get("relative_humidity_2m", "%")),
        wind_gust_m_s: value(get("wind_gusts_10m", "m/s")),
        ..Conditions::default()
    };
    // Aloft: the pressure levels above the ground (levels within 50 m of or
    // below the site are the model's extrapolation: skipped), else the
    // archive's 100 m wind.
    let mut wind_profile = Vec::new();
    for l in PRESSURE_LEVELS {
        let (Some(z), Some(speed), Some(from)) = (
            get(&format!("geopotential_height_{l}hPa"), "m"),
            get(&format!("wind_speed_{l}hPa"), "m/s"),
            get(&format!("wind_direction_{l}hPa"), "°"),
        ) else {
            continue;
        };
        let h = z - altitude_m;
        if h < 50.0 {
            continue;
        }
        wind_profile.push(Level {
            height_agl_m: h,
            pressure_hpa: Some(f64::from(l)),
            speed_m_s: speed,
            from_deg: from,
            temperature_c: get(&format!("temperature_{l}hPa"), "°C"),
        });
    }
    if wind_profile.is_empty()
        && let (Some(speed), Some(from)) = (
            get("wind_speed_100m", "m/s"),
            get("wind_direction_100m", "°"),
        )
    {
        wind_profile.push(Level {
            height_agl_m: 100.0,
            pressure_hpa: None,
            speed_m_s: speed,
            from_deg: from,
            temperature_c: None,
        });
    }
    wind_profile.sort_by(|a, b| a.height_agl_m.total_cmp(&b.height_agl_m));
    Ok(Reading {
        conditions,
        wind_profile,
    })
}
