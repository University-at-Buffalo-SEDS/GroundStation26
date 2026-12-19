//! Launch weather: the weather for a launch DATE, TIME and PLACE
//! (docs/launch-weather.md).
//!
//! A launch plan names the time (RFC 3339 with its offset) and the place (a
//! saved site or typed coordinates with an altitude), plus typed values that
//! win field by field. The station asks Open-Meteo for that hour: the
//! forecast endpoint up to 16 days ahead and back to 90 days ago, the archive
//! for older days (FlightForge's rule, `open_meteo::endpoint_for`). The
//! request holds only the position rounded to 0.01°, the altitude and the
//! hour. Answers are cached by their request (rounded position, altitude,
//! hour or day, endpoint): forecasts for [`FORECAST_CACHE_MS`], archive
//! answers for good. Every result records the source of each value, the
//! service, the model hour and when it was fetched. Offline, refused or out
//! of range, it says so in plain words and flies the typed values over the
//! standard atmosphere, labelled.
//!
//! Who reads it: the apogee planner and the Simulator's runs (the planner's
//! weather while a plan is set; a run asking for the manual weather keeps it),
//! the live predictor's weather sources on launch day (pre-fill targets, the
//! post-fill estimate, the advisory in-flight prediction: [`current`] and
//! [`prediction_snapshot`]).
//!
//! Advisory only: no Launch, ABORT, deployment, valve, sequence or command
//! path reads it, it sends nothing to a board and changes no station state
//! other than its own plan and cache.
use crate::auth::AuthPrincipal;
use crate::state::AppState;
use flight_predictor::weather::{Level as PredictorLevel, Site, Snapshot};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) mod open_meteo;
mod routes;
#[cfg(test)]
mod tests;
pub(crate) use routes::routes;

use open_meteo::{Conditions, Endpoint, Level, Place, Source, Value};

pub const PATH: &str = "/api/launch_weather";
pub const PLACES_PATH: &str = "/api/launch_weather/places";
const DIR: &str = "launch_weather";
const PLAN_FILE: &str = "plan.json";
const CACHE_FILE: &str = "cache.json";
/// A forecast answer is used again for this long.
pub const FORECAST_CACHE_MS: i64 = 30 * 60_000;
/// Offline, the service is asked again after this long.
pub const RETRY_MS: i64 = 5 * 60_000;
/// At most this many answers are kept (the oldest forecasts go first).
const CACHE_MAX: usize = 200;
/// The live predictor uses the plan while its hour is this close to now.
pub const LAUNCH_DAY_MS: i64 = 24 * 3_600_000;
/// ... and its place this close to the FC launch site (degrees).
pub const SAME_SITE_DEG: f64 = 0.02;
pub const ADVISORY: &str =
    "Advisory: predictions only. It never feeds Launch, ABORT, deployment, valves or any command.";

/// The place of a plan: a saved one, or typed coordinates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SiteChoice {
    /// `launch_site` (the FC launch site), `pad`, `ground_station` or
    /// `rocket` (its latest GPS fix).
    Saved { saved: String },
    Typed {
        latitude: f64,
        longitude: f64,
        altitude_m: f64,
    },
}

pub const SAVED_SITES: [&str; 4] = ["launch_site", "pad", "ground_station", "rocket"];

/// Typed values; each one set wins over the fetched value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    pub temperature_c: Option<f64>,
    pub pressure_psia: Option<f64>,
    pub wind_m_s: Option<f64>,
    pub wind_from_deg: Option<f64>,
    pub relative_humidity_pct: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// RFC 3339 with the offset: `2027-01-16T09:30:00-06:00`.
    pub time: String,
    /// The time zone's name, for display only (never sent anywhere).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    pub site: SiteChoice,
    #[serde(default)]
    pub overrides: Overrides,
}

impl Plan {
    pub fn validate(&self) -> Result<i64, String> {
        let ms = parse_time(&self.time)?;
        if let Some(z) = &self.time_zone
            && (z.len() > 64 || z.chars().any(char::is_control))
        {
            return Err("The time zone name is too long.".into());
        }
        match &self.site {
            SiteChoice::Saved { saved } => {
                if !SAVED_SITES.contains(&saved.as_str()) {
                    return Err(format!(
                        "Unknown saved place {saved:?}: use one of {}.",
                        SAVED_SITES.join(", ")
                    ));
                }
            }
            SiteChoice::Typed {
                latitude,
                longitude,
                altitude_m,
            } => check_coordinates(*latitude, *longitude, *altitude_m)?,
        }
        let o = &self.overrides;
        for (name, v, lo, hi) in [
            ("Temperature", o.temperature_c, -60.0, 60.0),
            ("Site pressure", o.pressure_psia, 5.0, 16.0),
            ("Wind speed", o.wind_m_s, 0.0, 60.0),
            ("Wind direction", o.wind_from_deg, 0.0, 360.0),
            ("Relative humidity", o.relative_humidity_pct, 0.0, 100.0),
        ] {
            if let Some(v) = v
                && (!v.is_finite() || v < lo || v > hi)
            {
                return Err(format!("{name} must be within {lo}..{hi}."));
            }
        }
        Ok(ms)
    }
}

fn check_coordinates(lat: f64, lon: f64, alt: f64) -> Result<(), String> {
    if !(lat.is_finite() && lon.is_finite() && alt.is_finite()) {
        return Err("Coordinates must be numbers.".into());
    }
    if lat.abs() > 90.0 || lon.abs() > 180.0 {
        return Err("Latitude must be within ±90° and longitude within ±180°.".into());
    }
    if !crate::geo_valid::valid_lat_lon(lat, lon) {
        return Err("0, 0 is no position: enter the launch site's coordinates.".into());
    }
    if !(-500.0..=9000.0).contains(&alt) {
        return Err("Altitude must be within -500..9000 m MSL.".into());
    }
    Ok(())
}

/// Network time (ms) of an RFC 3339 time with its offset.
pub fn parse_time(text: &str) -> Result<i64, String> {
    let t = time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .map_err(|_| {
            "The launch time must be a date and time with its offset, like 2027-01-16T09:30:00-06:00."
                .to_string()
        })?;
    Ok((t.unix_timestamp_nanos() / 1_000_000) as i64)
}

/// The UTC hour nearest `ms`: (`2026-12-10T07:00`, its ms).
pub fn nearest_hour(ms: i64) -> (String, i64) {
    let hour_ms = (ms + 1_800_000).div_euclid(3_600_000) * 3_600_000;
    let t = time::OffsetDateTime::from_unix_timestamp(hour_ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let fmt = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]");
    (t.format(&fmt).unwrap_or_default(), hour_ms)
}

/// `2026-12-10T07:04:00Z`.
pub fn iso_z(ms: i64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let fmt = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    t.format(&fmt).unwrap_or_default()
}

/// What a result is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Fetched now.
    Fetched,
    /// A cached answer still fresh (forecast) or archived.
    Cached,
    /// The fetch failed; an older cached answer is flown.
    StaleCache,
    /// No network or the service did not answer; standard atmosphere.
    Offline,
    /// The service answered with something unusable or refused; standard atmosphere.
    Failed,
    /// The weather provider source is off (Settings › Ground Station › Weather).
    Disabled,
    /// No forecast exists that far ahead yet; standard atmosphere.
    OutOfRange,
    /// Not fetched yet (startup, before the first refresh).
    Pending,
}

impl Status {
    /// The service's values are in the result.
    pub fn has_service_data(self) -> bool {
        matches!(self, Self::Fetched | Self::Cached | Self::StaleCache)
    }
}

/// The weather for one launch plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaunchWeather {
    pub plan: Plan,
    /// The plan's time (network ms) and the UTC hour asked for.
    pub launch_time_ms: i64,
    pub hour_utc: String,
    pub place: Place,
    pub altitude_m: Value,
    pub endpoint: Option<Endpoint>,
    pub service: String,
    /// What the service's values are (the model family).
    pub model: Option<String>,
    /// The hour the values are for (`2026-12-10T07:00:00Z`).
    pub valid_time: Option<String>,
    /// The newest model run the provider had announced when fetched (ms),
    /// forecast only, when known.
    pub model_run_ms: Option<i64>,
    pub fetched_ms: Option<i64>,
    /// When this result was made (network ms).
    pub checked_ms: i64,
    pub status: Status,
    /// Plain words for anything not fetched cleanly; None when it was.
    pub note: Option<String>,
    /// The exact request (coordinates and time only); None when none is made.
    pub request: Option<String>,
    pub conditions: Conditions,
    pub wind_profile: Vec<Level>,
    pub wind_profile_note: String,
    pub advisory: String,
}

impl LaunchWeather {
    /// The values the predictor flies.
    pub fn snapshot(&self) -> Snapshot {
        let c = &self.conditions;
        let v = |x: &Option<Value>| x.as_ref().map(|v| v.value);
        let site = Site {
            lat_deg: self.place.latitude,
            lon_deg: self.place.longitude,
            alt_msl_m: self.altitude_m.value,
        };
        let wind = v(&c.wind_m_s).unwrap_or(0.0);
        let typed_pressure = c
            .pressure_psia
            .as_ref()
            .is_some_and(|p| p.source == Source::Typed);
        Snapshot {
            provider: if self.status.has_service_data() {
                "open_meteo".into()
            } else {
                "assumed".into()
            },
            fetched_ms: self.fetched_ms.unwrap_or(self.launch_time_ms),
            valid_time_ms: nearest_hour(self.launch_time_ms).1,
            request_url: self.request.clone(),
            surface_temp_c: v(&c.temperature_c).unwrap_or(15.0),
            surface_pressure_pa: v(&c.pressure_psia).map(|p| p * open_meteo::HPA_PER_PSI * 100.0),
            wind_mps: wind,
            wind_from_deg: v(&c.wind_from_deg).unwrap_or(0.0),
            gust_mps: (v(&c.wind_gust_m_s).unwrap_or(wind) - wind).max(0.0),
            levels: self
                .wind_profile
                .iter()
                .map(|l| PredictorLevel {
                    h_agl_m: l.height_agl_m,
                    speed_mps: l.speed_m_s,
                    from_deg: l.from_deg,
                    temp_c: l.temperature_c,
                })
                .collect(),
            site,
            relative_humidity_pct: v(&c.relative_humidity_pct),
            pressure_source: typed_pressure.then(|| "typed (launch weather)".into()),
        }
    }

    /// One line naming the source and its time, for labels.
    pub fn label(&self, now_ms: i64) -> String {
        let what = match (self.status.has_service_data(), self.endpoint) {
            (true, Some(Endpoint::Archive)) => "launch weather: Open-Meteo archive",
            (true, _) => "launch weather: Open-Meteo forecast",
            (false, _) => "launch weather: standard atmosphere and typed values",
        };
        match self.fetched_ms {
            Some(t) if self.status.has_service_data() => format!(
                "{what} for {} UTC, fetched {} min ago",
                self.hour_utc,
                ((now_ms - t).max(0) / 60_000)
            ),
            _ => format!("{what} for {} UTC", self.hour_utc),
        }
    }
}

/// One cached answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub endpoint: Endpoint,
    pub body: String,
    pub fetched_ms: i64,
    pub model_run_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PlanFile {
    pub plan: Option<Plan>,
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<String>,
    pub revision: u64,
}

#[derive(Default)]
pub(crate) struct Inner {
    pub plan: PlanFile,
    pub result: Option<LaunchWeather>,
    /// Keyed by the request URL (rounded position, altitude, hour or day, endpoint).
    pub cache: BTreeMap<String, Entry>,
    pub dir: Option<PathBuf>,
}

/// Per station (crate::igt::Tracker).
#[derive(Default)]
pub struct Runtime {
    pub(crate) inner: Mutex<Inner>,
    /// One fetch at a time.
    pub(crate) fetching: tokio::sync::Mutex<()>,
}

fn rt(state: &AppState) -> &Runtime {
    &state.igt.launch_weather
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn write_json<T: Serialize>(dir: &Path, name: &str, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    let folder = dir.join(DIR);
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(name);
    let tmp = path.with_extension("pending");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(value).unwrap_or_default())?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// Reads the saved plan and cache (startup) and resolves the plan from the
/// cache without asking the service.
pub(crate) fn load(state: &AppState, dir: PathBuf) {
    let folder = dir.join(DIR);
    let read = |name: &str| std::fs::read(folder.join(name)).ok();
    let mut plan: PlanFile = read(PLAN_FILE)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if let Some(p) = &plan.plan
        && let Err(e) = p.validate()
    {
        log::warn!("Ignoring the saved launch weather plan: {e}");
        plan.plan = None;
    }
    let cache: BTreeMap<String, Entry> = read(CACHE_FILE)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    {
        let mut inner = rt(state).inner.lock().unwrap();
        inner.plan = plan;
        inner.cache = cache;
        inner.dir = Some(dir);
        inner.result = None;
    }
    if let Some(p) = current_plan(state) {
        let result = resolve_cached(state, &p, now_ms());
        rt(state).inner.lock().unwrap().result = Some(result);
    }
}

fn save_cache(state: &AppState) {
    let (dir, cache) = {
        let inner = rt(state).inner.lock().unwrap();
        (inner.dir.clone(), inner.cache.clone())
    };
    if let Some(dir) = dir
        && let Err(e) = write_json(&dir, CACHE_FILE, &cache)
    {
        log::warn!("Launch weather cache not saved: {e}");
    }
}

pub(crate) fn current_plan(state: &AppState) -> Option<Plan> {
    rt(state).inner.lock().unwrap().plan.plan.clone()
}

/// The current launch weather (the plan's), or None without a plan. For the
/// planner, the Simulator and the live predictor (gs-live-apogee reads this
/// for the advisory in-flight prediction): the surface in `conditions`, the
/// profile aloft in `wind_profile`, the source and age in `status`,
/// `fetched_ms` and [`LaunchWeather::label`]. Advisory only.
pub(crate) fn current(state: &AppState) -> Option<LaunchWeather> {
    let inner = rt(state).inner.lock().unwrap();
    inner.plan.plan.as_ref()?;
    inner.result.clone()
}

/// The launch weather for the live predictor's weather sources, with its
/// label: only on launch day (the plan's hour within [`LAUNCH_DAY_MS`] of
/// now), only at the FC launch site (within [`SAME_SITE_DEG`]) and only with
/// the service's values (otherwise the sources' own precedence applies).
pub(crate) fn prediction_snapshot(state: &AppState, site: Site) -> Option<(Snapshot, String)> {
    let w = current(state)?;
    let now = now_ms();
    let near = (w.place.latitude - site.lat_deg).abs() <= SAME_SITE_DEG
        && (w.place.longitude - site.lon_deg).abs() <= SAME_SITE_DEG;
    if !w.status.has_service_data() || (w.launch_time_ms - now).abs() > LAUNCH_DAY_MS || !near {
        return None;
    }
    let mut snap = w.snapshot();
    snap.site = site;
    Some((snap, w.label(now)))
}

/// The plan's place: (place, altitude), or why it has none. `stamp` is the
/// hour the values are for (a fix keeps its own time).
fn place_of(
    state: &AppState,
    choice: &SiteChoice,
    now: i64,
    stamp: &str,
) -> Result<(Place, Value), String> {
    let stamp = stamp.to_string();
    let place = |lat, lon, source, name: Option<&str>, accuracy| Place {
        latitude: lat,
        longitude: lon,
        name: name.map(str::to_owned),
        source,
        from: None,
        accuracy_m: accuracy,
        time: stamp.clone(),
        fetched: None,
    };
    let altitude = |value, source| Value {
        value,
        source,
        from: None,
        time: stamp.clone(),
        fetched: None,
    };
    match choice {
        SiteChoice::Typed {
            latitude,
            longitude,
            altitude_m,
        } => Ok((
            place(*latitude, *longitude, Source::Typed, None, None),
            altitude(*altitude_m, Source::Typed),
        )),
        SiteChoice::Saved { saved } => {
            let places = places(state, now);
            let p = &places[saved.as_str()];
            if p.is_null() {
                return Err(match saved.as_str() {
                    "pad" => "No pad position is saved (Settings › Positions).".into(),
                    "ground_station" => {
                        "The station has no position (no GPS fix and none saved).".into()
                    }
                    "rocket" => "The rocket has sent no GPS fix.".into(),
                    _ => format!("No {saved} is known."),
                });
            }
            let alt = p["altitude_m"].as_f64().ok_or_else(|| {
                format!(
                    "The {} has no altitude: type the coordinates with an altitude.",
                    p["label"].as_str().unwrap_or(saved)
                )
            })?;
            let source = match saved.as_str() {
                "launch_site" => Source::LaunchSite,
                "pad" => Source::SavedSite,
                "ground_station" => Source::GroundStation,
                _ => Source::Rocket,
            };
            let lat = p["latitude"].as_f64().unwrap_or_default();
            let lon = p["longitude"].as_f64().unwrap_or_default();
            check_coordinates(lat, lon, alt)?;
            let mut pl = place(
                lat,
                lon,
                source,
                p["label"].as_str(),
                p["accuracy_m"].as_f64(),
            );
            if let Some(t) = p["time_ms"].as_i64() {
                pl.time = iso_z(t);
            }
            Ok((pl, altitude(alt, source)))
        }
    }
}

/// The places a plan (and FlightForge's GS client) can take: the FC launch
/// site, the saved pad, the station's position and the rocket's latest GPS
/// fix, each `{label, latitude, longitude, altitude_m, ...}` or null.
pub(crate) fn places(state: &AppState, now: i64) -> Json {
    let site = crate::launch_site::configured(state);
    let launch = site.unwrap_or(crate::launch_site::COMPILED_DEFAULT);
    let snap = crate::antenna::snapshot();
    let pad = crate::antenna::positions::saved_pad();
    places_from(
        launch,
        site.is_some(),
        pad.as_ref(),
        snap.ground_station.as_ref(),
        snap.rocket.as_ref().filter(|f| !f.manual),
        now,
    )
}

/// [`places`] from its inputs (the contract fixtures give synthetic ones).
pub(crate) fn places_from(
    launch: crate::launch_site::Site,
    configured: bool,
    pad: Option<&crate::antenna::positions::Coordinate>,
    ground_station: Option<&crate::antenna::Fix>,
    rocket: Option<&crate::antenna::Fix>,
    now: i64,
) -> Json {
    let msl = |f: &crate::antenna::Fix| {
        matches!(
            f.altitude_reference,
            crate::antenna::AltitudeReference::MeanSeaLevel
        )
        .then_some(f.altitude_m)
        .flatten()
    };
    let fix = |f: &crate::antenna::Fix, label: &str| {
        json!({
            "label": label,
            "latitude": f.latitude,
            "longitude": f.longitude,
            "altitude_m": msl(f),
            "altitude_reference": f.altitude_reference,
            "reported_altitude_m": f.altitude_m,
            "accuracy_m": f.accuracy_m,
            "age_ms": f.age_ms,
            "time_ms": now - f.age_ms.min(i64::MAX as u64) as i64,
            "stale": f.stale,
            "manual": f.manual,
            "source": f.source,
        })
    };
    let pad = pad.map(|p| {
        json!({"label": "Pad", "latitude": p.latitude, "longitude": p.longitude, "altitude_m": p.altitude_m, "accuracy_m": p.accuracy_m})
    });
    json!({
        "now_ms": now,
        "launch_site": {
            "label": "FC launch site",
            "latitude": launch.lat_deg, "longitude": launch.lon_deg, "altitude_m": launch.alt_msl_m,
            "configured": configured,
        },
        "pad": pad,
        "ground_station": ground_station.map(|f| fix(f, "Ground station")),
        // The live GPS fix only: never the administrator's manual rocket position.
        "rocket": rocket.map(|f| fix(f, "Rocket (latest GPS fix)")),
    })
}

/// How a fetch went.
enum Fetch {
    Ok(Entry),
    Offline(String),
    Failed(String),
}

/// Puts an answer into the cache (the contract fixtures: no network).
#[cfg(test)]
pub(crate) fn seed_cache_for_test(
    state: &AppState,
    url: &str,
    endpoint: Endpoint,
    body: &str,
    fetched_ms: i64,
) {
    rt(state).inner.lock().unwrap().cache.insert(
        url.to_string(),
        Entry {
            endpoint,
            body: body.to_string(),
            fetched_ms,
            model_run_ms: None,
        },
    );
}

/// Tests point the fetch at a local server: `{base}/forecast?...`, `{base}/archive?...`.
#[cfg(test)]
pub(crate) static TEST_BASE_URL: Mutex<Option<String>> = Mutex::new(None);

async fn fetch(url: &str, endpoint: Endpoint, now: i64, model_run_ms: Option<i64>) -> Fetch {
    #[allow(unused_mut)]
    let mut url = url.to_string();
    #[cfg(test)]
    {
        let base = TEST_BASE_URL.lock().unwrap().clone();
        match base {
            Some(base) => {
                url = url
                    .replacen(open_meteo::FORECAST_URL, &format!("{base}/forecast"), 1)
                    .replacen(open_meteo::ARCHIVE_URL, &format!("{base}/archive"), 1)
            }
            None => return Fetch::Offline("No network in tests.".into()),
        }
    }
    let client = match reqwest::Client::builder()
        .user_agent(crate::apogee_planner::weather::USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(e) => return Fetch::Offline(e.to_string()),
    };
    let response = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            return Fetch::Offline({
                log::info!("Launch weather: no answer from the weather service ({e})");
                "Weather service not reachable.".to_string()
            });
        }
    };
    let status = response.status();
    let body = match response.text().await {
        Ok(b) => b,
        Err(e) => {
            return Fetch::Offline({
                log::info!("Launch weather: the answer broke off ({e})");
                "Weather service answer broke off.".to_string()
            });
        }
    };
    if !status.is_success() {
        // Open-Meteo explains a refusal in `reason`.
        let reason = serde_json::from_str::<Json>(&body)
            .ok()
            .and_then(|v| v["reason"].as_str().map(str::to_owned))
            .unwrap_or_else(|| status.to_string());
        return Fetch::Failed(format!("Weather service refused: {reason}"));
    }
    Fetch::Ok(Entry {
        endpoint,
        body,
        fetched_ms: now,
        model_run_ms,
    })
}

/// Whether a cached answer is still used without asking again.
fn fresh(e: &Entry, now: i64) -> bool {
    e.endpoint == Endpoint::Archive || now - e.fetched_ms < FORECAST_CACHE_MS
}

fn wind_profile_note(endpoint: Option<Endpoint>, profile: &[Level], data: bool) -> String {
    match (data, endpoint, profile.len()) {
        (false, ..) => "No winds aloft: the surface wind (typed, else calm) is extrapolated with height.".into(),
        (true, Some(Endpoint::Archive), _) => "The archive has winds at 10 m and 100 m only: above 100 m the wind is extrapolated with height.".into(),
        (true, _, 0) => "The forecast gave no levels above the site: the surface wind is extrapolated with height.".into(),
        (true, _, n) => format!("{n} forecast pressure levels above the site (up to {:.0} m AGL); between them the wind is interpolated.", profile.last().map(|l| l.height_agl_m).unwrap_or(0.0)),
    }
}

/// The typed values as conditions.
fn typed(o: &Overrides, stamp: &str) -> Conditions {
    let value = |v: Option<f64>| {
        v.map(|value| Value {
            value,
            source: Source::Typed,
            from: None,
            time: stamp.into(),
            fetched: None,
        })
    };
    Conditions {
        pressure_psia: value(o.pressure_psia),
        temperature_c: value(o.temperature_c),
        wind_m_s: value(o.wind_m_s),
        wind_from_deg: value(o.wind_from_deg),
        relative_humidity_pct: value(o.relative_humidity_pct),
        ..Conditions::default()
    }
}

/// What the station needs to ask for a plan: (place, altitude, hour, hour
/// ms, endpoint, request url).
struct Ask {
    place: Place,
    altitude: Value,
    hour: String,
    launch_ms: i64,
    endpoint: Option<Endpoint>,
    url: Option<String>,
}

fn ask(state: &AppState, plan: &Plan, now: i64) -> Result<Ask, String> {
    let launch_ms = plan.validate()?;
    let (hour, hour_ms) = nearest_hour(launch_ms);
    let (place, altitude) = place_of(state, &plan.site, now, &format!("{hour}:00Z"))?;
    let endpoint = open_meteo::endpoint_for(hour_ms, now);
    let url = endpoint.map(|e| {
        open_meteo::weather_url(place.latitude, place.longitude, altitude.value, &hour, e)
    });
    Ok(Ask {
        place,
        altitude,
        hour,
        launch_ms,
        endpoint,
        url,
    })
}

/// Builds the result from an answer (or none) and the plan's typed values.
fn build(
    plan: &Plan,
    a: &Ask,
    entry: Option<&Entry>,
    mut status: Status,
    mut note: Option<String>,
    now: i64,
) -> LaunchWeather {
    let stamp = format!("{}:00Z", a.hour);
    let mut conditions = typed(&plan.overrides, &stamp);
    let mut profile = Vec::new();
    let mut fetched = None;
    let mut model_run = None;
    if let Some(e) = entry {
        match open_meteo::read_weather(&e.body, a.altitude.value, &a.hour, &iso_z(e.fetched_ms)) {
            Ok(r) => {
                conditions.update(r.conditions);
                profile = r.wind_profile;
                fetched = Some(e.fetched_ms);
                model_run = e.model_run_ms;
            }
            Err(why) => {
                status = Status::Failed;
                note = Some(why);
            }
        }
    }
    let data = status.has_service_data();
    if !data {
        // Typed values stay over the standard atmosphere too.
        conditions.update(open_meteo::standard(
            a.altitude.value,
            &format!("{}:00Z", a.hour),
        ));
    }
    conditions.place = Some(a.place.clone());
    conditions.altitude_m = Some(a.altitude.clone());
    let model = data.then(|| {
        match a.endpoint {
            Some(Endpoint::Archive) => "Open-Meteo historical weather (reanalysis)",
            _ => "Open-Meteo forecast (best-match models)",
        }
        .to_string()
    });
    LaunchWeather {
        plan: plan.clone(),
        launch_time_ms: a.launch_ms,
        hour_utc: a.hour.clone(),
        place: a.place.clone(),
        altitude_m: a.altitude.clone(),
        endpoint: a.endpoint,
        service: open_meteo::SERVICE.into(),
        model,
        valid_time: data.then(|| format!("{}:00Z", a.hour)),
        model_run_ms: model_run.filter(|_| data && a.endpoint == Some(Endpoint::Forecast)),
        fetched_ms: fetched.filter(|_| data),
        checked_ms: now,
        status,
        note,
        request: a.url.clone(),
        wind_profile_note: wind_profile_note(a.endpoint, &profile, data),
        conditions,
        wind_profile: if data { profile } else { Vec::new() },
        advisory: ADVISORY.into(),
    }
}

fn out_of_range_note() -> String {
    format!(
        "No forecast this far ahead yet ({} days at most): standard atmosphere and typed values.",
        open_meteo::FORECAST_DAYS_AHEAD
    )
}

/// The plan's weather from the cache only (startup; no plan place change).
fn resolve_cached(state: &AppState, plan: &Plan, now: i64) -> LaunchWeather {
    match ask(state, plan, now) {
        Err(why) => fallback_without_place(plan, why, now),
        Ok(a) => {
            let entry = a
                .url
                .as_ref()
                .and_then(|u| rt(state).inner.lock().unwrap().cache.get(u).cloned());
            match (a.endpoint, entry) {
                (None, _) => build(
                    plan,
                    &a,
                    None,
                    Status::OutOfRange,
                    Some(out_of_range_note()),
                    now,
                ),
                (_, Some(e)) => {
                    let st = if fresh(&e, now) {
                        Status::Cached
                    } else {
                        Status::StaleCache
                    };
                    let note = (st == Status::StaleCache).then(|| {
                        "Not refreshed since the station started: flying the last copy.".to_string()
                    });
                    build(plan, &a, Some(&e), st, note, now)
                }
                (_, None) => build(
                    plan,
                    &a,
                    None,
                    Status::Pending,
                    Some("Not fetched yet: standard atmosphere and typed values.".into()),
                    now,
                ),
            }
        }
    }
}

/// A plan whose place is unknown: the standard atmosphere at sea level is no
/// answer, so the result says why and holds only the typed values.
fn fallback_without_place(plan: &Plan, why: String, now: i64) -> LaunchWeather {
    let (hour, _) = nearest_hour(parse_time(&plan.time).unwrap_or(now));
    let site = crate::launch_site::COMPILED_DEFAULT;
    let stamp = format!("{hour}:00Z");
    let a = Ask {
        place: Place {
            latitude: site.lat_deg,
            longitude: site.lon_deg,
            name: Some("FC compiled launch site".into()),
            source: Source::LaunchSite,
            from: None,
            accuracy_m: None,
            time: stamp.clone(),
            fetched: None,
        },
        altitude: Value {
            value: site.alt_msl_m,
            source: Source::LaunchSite,
            from: None,
            time: stamp,
            fetched: None,
        },
        hour,
        launch_ms: parse_time(&plan.time).unwrap_or(now),
        endpoint: None,
        url: None,
    };
    build(
        plan,
        &a,
        None,
        Status::Failed,
        Some(format!("{why} Flying the FC's compiled launch site.")),
        now,
    )
}

/// Resolves the plan: the cache, else the service (when the provider source
/// is on), else the fallback. Stores the result.
pub(crate) async fn resolve(state: &AppState, plan: &Plan) -> LaunchWeather {
    let _one = rt(state).fetching.lock().await;
    let now = now_ms();
    let result = match ask(state, plan, now) {
        Err(why) => fallback_without_place(plan, why, now),
        Ok(a) => resolve_ask(state, plan, &a, now).await,
    };
    let mut inner = rt(state).inner.lock().unwrap();
    if inner.plan.plan.as_ref() == Some(plan) {
        inner.result = Some(result.clone());
    }
    result
}

async fn resolve_ask(state: &AppState, plan: &Plan, a: &Ask, now: i64) -> LaunchWeather {
    let (Some(endpoint), Some(url)) = (a.endpoint, a.url.as_ref()) else {
        return build(
            plan,
            a,
            None,
            Status::OutOfRange,
            Some(out_of_range_note()),
            now,
        );
    };
    let cached = rt(state).inner.lock().unwrap().cache.get(url).cloned();
    if let Some(e) = cached.as_ref().filter(|e| fresh(e, now)) {
        return build(plan, a, Some(e), Status::Cached, None, now);
    }
    let stale = |status_if_none: Status, why: String| match &cached {
        Some(e) => build(
            plan,
            a,
            Some(e),
            Status::StaleCache,
            Some(format!(
                "{why} Flying the copy from {} min ago.",
                (now - e.fetched_ms).max(0) / 60_000
            )),
            now,
        ),
        None => build(
            plan,
            a,
            None,
            status_if_none,
            Some(format!("{why} Standard atmosphere and typed values.")),
            now,
        ),
    };
    if !crate::sim_weather::provider_enabled(state) {
        return stale(
            Status::Disabled,
            "Weather provider off (Settings › Ground Station › Weather).".into(),
        );
    }
    let model_run = (endpoint == Endpoint::Forecast)
        .then(|| crate::sim_weather::model_run_init_ms(state))
        .flatten();
    match fetch(url, endpoint, now, model_run).await {
        Fetch::Ok(entry) => {
            // An unusable answer is not cached.
            if let Err(why) =
                open_meteo::read_weather(&entry.body, a.altitude.value, &a.hour, &iso_z(now))
            {
                return stale(Status::Failed, why);
            }
            store(state, url, entry.clone());
            build(plan, a, Some(&entry), Status::Fetched, None, now)
        }
        Fetch::Offline(why) => stale(Status::Offline, why),
        Fetch::Failed(why) => stale(Status::Failed, why),
    }
}

fn store(state: &AppState, url: &str, entry: Entry) {
    {
        let mut inner = rt(state).inner.lock().unwrap();
        inner.cache.insert(url.to_string(), entry);
        while inner.cache.len() > CACHE_MAX {
            // The oldest forecast first, else the oldest archive answer.
            let oldest = inner
                .cache
                .iter()
                .min_by_key(|(_, e)| (e.endpoint == Endpoint::Archive, e.fetched_ms))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => inner.cache.remove(&k),
                None => break,
            };
        }
    }
    save_cache(state);
}

/// Sets (or clears, with None) the plan and resolves it.
pub(crate) async fn set_plan(
    state: &AppState,
    principal: &AuthPrincipal,
    plan: Option<Plan>,
) -> Result<Option<LaunchWeather>, String> {
    if let Some(p) = &plan {
        p.validate()?;
    }
    let file = {
        let mut inner = rt(state).inner.lock().unwrap();
        inner.plan.plan = plan.clone();
        inner.plan.updated_at_ms = Some(now_ms());
        inner.plan.updated_by = principal.username.clone();
        inner.plan.revision += 1;
        inner.result = None;
        (inner.dir.clone(), inner.plan.clone())
    };
    if let (Some(dir), file) = &file
        && let Err(e) = write_json(dir, PLAN_FILE, file)
    {
        log::warn!("Launch weather plan not saved: {e}");
    }
    match plan {
        Some(p) => Ok(Some(resolve(state, &p).await)),
        None => Ok(None),
    }
}

/// The background refresh (from the weather provider's task): the plan's
/// forecast again once its cached copy has expired, and a plan whose result
/// is pending or failed for want of the service.
pub(crate) async fn refresh_due(state: &AppState) -> bool {
    let Some(plan) = current_plan(state) else {
        return false;
    };
    let now = now_ms();
    let due = match current(state) {
        None => true,
        Some(w) => {
            let since = now - w.checked_ms;
            match w.status {
                Status::Pending => true,
                Status::Disabled => since >= 60_000,
                Status::Offline | Status::StaleCache => since >= RETRY_MS,
                Status::Fetched | Status::Cached => {
                    w.endpoint == Some(Endpoint::Forecast)
                        && w.fetched_ms.is_none_or(|t| now - t >= FORECAST_CACHE_MS)
                }
                // A refusal or the reach ahead changes only with the date: once an hour.
                Status::Failed | Status::OutOfRange => since >= 3_600_000,
            }
        }
    };
    if due {
        resolve(state, &plan).await;
    }
    due
}

fn may_edit(p: &AuthPrincipal) -> bool {
    crate::settings_access::Need::SimulatorSettings.holds(p)
}

/// `GET /api/launch_weather`.
pub(crate) fn view(state: &AppState, principal: Option<&AuthPrincipal>) -> Json {
    let now = now_ms();
    let (plan, result) = {
        let inner = rt(state).inner.lock().unwrap();
        (inner.plan.clone(), inner.result.clone())
    };
    let editable = principal.is_some_and(may_edit);
    json!({
        "plan": plan.plan,
        "revision": plan.revision,
        "updated_at_ms": plan.updated_at_ms,
        "updated_by": plan.updated_by,
        "weather": result,
        "label": result.as_ref().map(|w| w.label(now)),
        "age_s": result.as_ref().and_then(|w| w.fetched_ms).map(|t| (now - t).max(0) / 1000),
        "places": places(state, now),
        "saved_sites": SAVED_SITES,
        "provider_enabled": crate::sim_weather::provider_enabled(state),
        "rules": {
            "service": open_meteo::SERVICE,
            "forecast_url": open_meteo::FORECAST_URL,
            "archive_url": open_meteo::ARCHIVE_URL,
            "archive_after_days": open_meteo::ARCHIVE_AFTER_DAYS,
            "forecast_days_ahead": open_meteo::FORECAST_DAYS_AHEAD,
            "forecast_cache_s": FORECAST_CACHE_MS / 1000,
            "position_rounding_deg": 0.01,
            "pressure_levels_hpa": open_meteo::PRESSURE_LEVELS,
            "sent": "Only the position rounded to 0.01°, the altitude and the hour (or day) are sent.",
        },
        "limits": {
            "temperature_c": [-60.0, 60.0], "pressure_psia": [5.0, 16.0], "wind_m_s": [0.0, 60.0],
            "wind_from_deg": [0.0, 360.0], "relative_humidity_pct": [0.0, 100.0],
            "altitude_m": [-500.0, 9000.0],
        },
        "advisory": ADVISORY,
        "can_edit": editable,
        "edit_permission": "simulator_settings",
        "now_ms": now,
    })
}
