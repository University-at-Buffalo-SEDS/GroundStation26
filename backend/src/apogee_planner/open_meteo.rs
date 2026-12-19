//! The Open-Meteo forecast fetch and parse (opt-in; docs/apogee-planner.md
//! section 3). The snapshot types are the flight predictor's.
use flight_predictor::weather::{Level, Site, Snapshot, rounded};

pub(crate) const OPEN_METEO_URL: &str = "https://api.open-meteo.com/v1/forecast";
/// 1000..500 hPa: from below any launch site to well above 10k ft AGL.
pub(crate) const PRESSURE_LEVELS: [u32; 10] = [1000, 975, 950, 925, 900, 850, 800, 700, 600, 500];
/// Generic client name: no station, user or project in requests.
pub(crate) const USER_AGENT: &str = "groundstation-weather/1";

/// The exact request the station sends (shown to the operator before opt-in).
pub(crate) fn open_meteo_url(site: Site) -> String {
    let mut vars = vec![
        "temperature_2m".to_string(),
        "relative_humidity_2m".into(),
        "surface_pressure".into(),
        "wind_speed_10m".into(),
        "wind_direction_10m".into(),
        "wind_gusts_10m".into(),
    ];
    for l in PRESSURE_LEVELS {
        for v in [
            "temperature",
            "wind_speed",
            "wind_direction",
            "geopotential_height",
        ] {
            vars.push(format!("{v}_{l}hPa"));
        }
    }
    // The altitude is sent as FlightForge does (launch_weather/open_meteo.rs):
    // it decides the surface pressure.
    format!(
        "{OPEN_METEO_URL}?latitude={:.2}&longitude={:.2}&elevation={:.0}&hourly={}&wind_speed_unit=ms&timezone=GMT&forecast_days=3",
        rounded(site.lat_deg),
        rounded(site.lon_deg),
        site.alt_msl_m,
        vars.join(",")
    )
}

fn parse_time_ms(text: &str) -> Option<i64> {
    // "2026-11-22T13:00" (GMT)
    let fmt = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]");
    let dt = time::PrimitiveDateTime::parse(text, &fmt).ok()?;
    Some((dt.assume_utc().unix_timestamp_nanos() / 1_000_000) as i64)
}

/// The Open-Meteo hour nearest `valid_ms`, as a snapshot for `site`.
pub(crate) fn parse_open_meteo(
    body: &str,
    site: Site,
    valid_ms: i64,
    fetched_ms: i64,
    url: &str,
) -> Result<Snapshot, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Forecast is not JSON: {e}"))?;
    if v.get("error").and_then(|e| e.as_bool()) == Some(true) {
        return Err(format!(
            "Forecast service error: {}",
            v.get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("unknown")
        ));
    }
    let hourly = v.get("hourly").ok_or("Forecast has no hourly data.")?;
    let times: Vec<i64> = hourly
        .get("time")
        .and_then(|t| t.as_array())
        .ok_or("Forecast has no times.")?
        .iter()
        .filter_map(|t| t.as_str().and_then(parse_time_ms))
        .collect();
    if times.is_empty() {
        return Err("Forecast has no usable times.".into());
    }
    let idx = times
        .iter()
        .enumerate()
        .min_by_key(|(_, t)| (**t - valid_ms).abs())
        .map(|(i, _)| i)
        .unwrap_or(0);
    let series = |name: &str| -> Option<f64> { hourly.get(name)?.as_array()?.get(idx)?.as_f64() };
    let temp = series("temperature_2m").ok_or("Forecast has no surface temperature.")?;
    let wind = series("wind_speed_10m").ok_or("Forecast has no surface wind.")?;
    let dir = series("wind_direction_10m").unwrap_or(0.0);
    let gust = series("wind_gusts_10m").unwrap_or(wind);
    // With the site's altitude sent as `elevation`, this is the pressure at the site.
    let pressure = series("surface_pressure").map(|hpa| hpa * 100.0);
    let mut levels = Vec::new();
    for l in PRESSURE_LEVELS {
        let (Some(z), Some(s), Some(d)) = (
            series(&format!("geopotential_height_{l}hPa")),
            series(&format!("wind_speed_{l}hPa")),
            series(&format!("wind_direction_{l}hPa")),
        ) else {
            continue;
        };
        let h = z - site.alt_msl_m;
        // Levels below (or within 50 m of) the ground are extrapolated: skip them.
        if h < 50.0 {
            continue;
        }
        levels.push(Level {
            h_agl_m: h,
            speed_mps: s,
            from_deg: d,
            temp_c: series(&format!("temperature_{l}hPa")),
        });
    }
    levels.sort_by(|a, b| a.h_agl_m.total_cmp(&b.h_agl_m));
    Ok(Snapshot {
        provider: "open_meteo".into(),
        fetched_ms,
        valid_time_ms: times[idx],
        request_url: Some(url.to_string()),
        surface_temp_c: temp,
        surface_pressure_pa: pressure,
        wind_mps: wind,
        wind_from_deg: dir,
        gust_mps: (gust - wind).max(0.0),
        levels,
        site,
        relative_humidity_pct: series("relative_humidity_2m"),
        pressure_source: None,
    })
}

/// Tests point the fetch at a local server instead of the forecast service.
#[cfg(test)]
pub(crate) static TEST_BASE_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Fetches the forecast (only called when the administrator has enabled it).
pub(crate) async fn fetch_open_meteo(
    site: Site,
    valid_ms: i64,
    now_ms: i64,
) -> Result<Snapshot, String> {
    #[allow(unused_mut)]
    let mut url = open_meteo_url(site);
    #[cfg(test)]
    match TEST_BASE_URL.lock().unwrap().clone() {
        Some(base) => url = url.replacen(OPEN_METEO_URL, &base, 1),
        None => return Err("No network in tests".into()),
    }
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Forecast request failed: {e}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Forecast read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("Forecast service returned {status}"));
    }
    parse_open_meteo(&body, site, valid_ms, now_ms, &url)
}

/// The provider's update metadata for the model whose runs pace the
/// winds-aloft refresh (GFS: a new run every 6 h; Open-Meteo's "model updates").
pub(crate) const MODEL_META_URL: &str =
    "https://api.open-meteo.com/data/ncep_gfs013/static/meta.json";

/// The provider's current surface conditions for `site` (rounded to 0.01°).
pub(crate) fn open_meteo_current_url(site: Site) -> String {
    format!(
        "{OPEN_METEO_URL}?latitude={:.2}&longitude={:.2}&elevation={:.0}&current=temperature_2m,relative_humidity_2m,surface_pressure,wind_speed_10m,wind_direction_10m,wind_gusts_10m&wind_speed_unit=ms&timezone=GMT",
        rounded(site.lat_deg),
        rounded(site.lon_deg),
        site.alt_msl_m
    )
}

/// The current conditions as the predictor's surface observation.
pub(crate) fn parse_current(
    body: &str,
    fetched_ms: i64,
) -> Result<flight_predictor::sources::SurfaceObs, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Observation is not JSON: {e}"))?;
    if v.get("error").and_then(|e| e.as_bool()) == Some(true) {
        return Err(format!(
            "Weather service error: {}",
            v.get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("unknown")
        ));
    }
    let c = v.get("current").ok_or("Observation has no current data.")?;
    let num = |k: &str| c.get(k).and_then(|x| x.as_f64()).filter(|x| x.is_finite());
    let wind = num("wind_speed_10m").ok_or("Observation has no surface wind.")?;
    Ok(flight_predictor::sources::SurfaceObs {
        fetched_ms,
        valid_ms: c
            .get("time")
            .and_then(|t| t.as_str())
            .and_then(parse_time_ms)
            .unwrap_or(fetched_ms),
        temp_c: num("temperature_2m").ok_or("Observation has no temperature.")?,
        pressure_pa: num("surface_pressure").map(|h| h * 100.0),
        wind_mps: wind,
        wind_from_deg: num("wind_direction_10m").unwrap_or(0.0),
        gust_mps: (num("wind_gusts_10m").unwrap_or(wind) - wind).max(0.0),
        relative_humidity_pct: num("relative_humidity_2m"),
    })
}

/// A model's newest run: (initialisation ms, available since ms, update interval s).
pub(crate) fn parse_meta(body: &str) -> Result<(i64, i64, Option<i64>), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("Model metadata is not JSON: {e}"))?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_i64());
    match (
        s("last_run_initialisation_time"),
        s("last_run_availability_time"),
    ) {
        (Some(init), Some(avail)) => Ok((init * 1000, avail * 1000, s("update_interval_seconds"))),
        _ => Err("Model metadata has no run times.".into()),
    }
}

/// Tests point these fetches at a local server (`<base>/current`, `<base>/meta`).
#[cfg(test)]
pub(crate) static TEST_ROOT_URL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// One GET with the generic client name and a short timeout (the current
/// conditions or the model metadata; `what` names it in errors and tests).
pub(crate) async fn fetch_text(url: &str, what: &str) -> Result<String, String> {
    #[cfg(test)]
    let url = {
        let _ = url;
        match TEST_ROOT_URL.lock().unwrap().clone() {
            Some(base) => format!("{base}/{what}"),
            None => return Err("No network in tests".into()),
        }
    };
    #[cfg(not(test))]
    let (url, _) = (url.to_string(), what);
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Weather request failed: {e}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("Weather read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("Weather service returned {status}"));
    }
    Ok(body)
}
