//! The weather provider's automatic refresh (docs/live-prediction.md,
//! "Weather sources"): while the provider source is on, the current surface
//! conditions every few minutes and the winds aloft once per new model run
//! (the provider's update metadata; at the latest once the cached forecast is
//! as old as the setting), backing off after a failure. The last good copy
//! is kept on disk for offline use; its age is shown. Its own task: a slow or
//! failed fetch never waits on or delays telemetry, a command or a prediction.
use super::*;
use crate::apogee_planner::weather;

const CACHE_FILE: &str = "provider_cache.json";
/// The model metadata is asked at most this often (ms).
const META_EVERY_MS: i64 = 10 * 60_000;
/// No back-off is longer than this (ms).
const MAX_BACKOFF_MS: i64 = 30 * 60_000;
/// The refresh task looks this often.
const TICK: std::time::Duration = std::time::Duration::from_secs(15);

/// The provider's last good copy and its schedule (persisted).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Cache {
    pub observation: Option<SurfaceObs>,
    /// The model run the cached winds aloft came from (ms), when known.
    pub aloft_model_run_ms: Option<i64>,
    /// The newest run the provider announced and when it became available (ms).
    pub model_run_init_ms: Option<i64>,
    pub model_run_available_ms: Option<i64>,
    pub model_update_interval_s: Option<i64>,
    pub meta_checked_ms: Option<i64>,
    pub next_surface_ms: i64,
    pub next_aloft_ms: i64,
    pub surface_failures: u32,
    pub aloft_failures: u32,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
}

impl Cache {
    pub(crate) fn load(folder: &Path) -> Self {
        std::fs::read(folder.join(CACHE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
}

/// The back-off after `failures` failures of a fetch normally made every `every_ms`.
pub(crate) fn backoff_ms(every_ms: i64, failures: u32) -> i64 {
    let k = 1i64 << failures.min(10);
    (every_ms.max(60_000) * k).min(MAX_BACKOFF_MS)
}

/// The provider's state for the settings view.
pub(crate) fn status_view(
    c: &Cache,
    eff: &Effective,
    now: i64,
    site: flight_predictor::weather::Site,
) -> Value {
    let age = |t: Option<i64>| t.map(|t| ((now - t).max(0) as f64 / 1000.0).round());
    json!({
        "enabled": eff.enabled.weather_provider,
        "name": "Open-Meteo",
        "observation": c.observation,
        "observation_age_s": age(c.observation.as_ref().map(|o| o.fetched_ms)),
        "aloft_model_run_ms": c.aloft_model_run_ms,
        "model_run_init_ms": c.model_run_init_ms,
        "model_run_available_ms": c.model_run_available_ms,
        "next_surface_ms": eff.enabled.weather_provider.then_some(c.next_surface_ms),
        "next_aloft_ms": eff.enabled.weather_provider.then_some(c.next_aloft_ms),
        "last_error": c.last_error,
        "last_error_ms": c.last_error_ms,
        "requests": {
            "surface": weather::open_meteo_current_url(site),
            "model_metadata": weather::MODEL_META_URL,
        },
    })
}

fn save(state: &AppState) {
    let (dir, cache) = {
        let inner = rt(state).inner.lock().unwrap();
        (inner.dir.clone(), inner.provider.clone())
    };
    if let Some(dir) = dir
        && let Err(e) = write_json(&dir, CACHE_FILE, &cache)
    {
        log::warn!("Weather provider cache not saved: {e}");
    }
}

fn record_error(state: &AppState, e: &str) {
    let mut inner = rt(state).inner.lock().unwrap();
    inner.provider.last_error = Some(e.to_string());
    inner.provider.last_error_ms = Some(now_ms());
}

/// One refresh step: whatever is due. Returns what it fetched (tests).
pub(crate) async fn refresh(state: &AppState) -> Vec<&'static str> {
    let eff = effective(state);
    let mut fetched = Vec::new();
    if !eff.enabled.weather_provider {
        return fetched;
    }
    let now = now_ms();
    let site = planner::launch_site(state);
    let cache = rt(state).inner.lock().unwrap().provider.clone();

    // The surface: every few minutes.
    if now >= cache.next_surface_ms {
        let url = weather::open_meteo_current_url(site);
        let result = match weather::fetch_text(&url, "current").await {
            Ok(body) => weather::parse_current(&body, now),
            Err(e) => Err(e),
        };
        let mut inner = rt(state).inner.lock().unwrap();
        match result {
            Ok(obs) => {
                inner.provider.observation = Some(obs);
                inner.provider.surface_failures = 0;
                inner.provider.next_surface_ms = now + eff.surface_refresh_ms;
                inner.provider.last_error = None;
                fetched.push("surface");
            }
            Err(e) => {
                inner.provider.surface_failures += 1;
                inner.provider.next_surface_ms =
                    now + backoff_ms(eff.surface_refresh_ms, inner.provider.surface_failures);
                drop(inner);
                log::info!(
                    "Weather provider: surface refresh failed ({e}); the last good copy stays."
                );
                record_error(state, &e);
            }
        }
    }

    // The model's update metadata (at most every 10 min).
    if cache
        .meta_checked_ms
        .is_none_or(|t| now - t >= META_EVERY_MS)
    {
        let meta = match weather::fetch_text(weather::MODEL_META_URL, "meta").await {
            Ok(body) => weather::parse_meta(&body),
            Err(e) => Err(e),
        };
        let mut inner = rt(state).inner.lock().unwrap();
        inner.provider.meta_checked_ms = Some(now);
        if let Ok((init, avail, every)) = meta {
            inner.provider.model_run_init_ms = Some(init);
            inner.provider.model_run_available_ms = Some(avail);
            inner.provider.model_update_interval_s = every;
            fetched.push("meta");
        }
    }

    // The winds aloft: a new model run, else the age schedule.
    let cache = rt(state).inner.lock().unwrap().provider.clone();
    let cached_ms = planner::cached_forecast(state).map(|f| f.fetched_ms);
    let new_run = match (cache.model_run_init_ms, cache.aloft_model_run_ms) {
        (Some(announced), Some(have)) => announced > have,
        (Some(_), None) => cached_ms.is_none(),
        _ => false,
    };
    let old = cached_ms.is_none_or(|t| now - t >= eff.aloft_max_age_ms);
    if (new_run || old) && now >= cache.next_aloft_ms {
        match planner::fetch_weather_gap(state, None, false, 60_000).await {
            Ok(_) => {
                let mut inner = rt(state).inner.lock().unwrap();
                inner.provider.aloft_failures = 0;
                inner.provider.aloft_model_run_ms = inner.provider.model_run_init_ms;
                inner.provider.next_aloft_ms = now + 60_000;
                fetched.push("aloft");
            }
            Err((status, e)) => {
                // Another request running is not a failure.
                if status != axum::http::StatusCode::TOO_MANY_REQUESTS {
                    let mut inner = rt(state).inner.lock().unwrap();
                    inner.provider.aloft_failures += 1;
                    inner.provider.next_aloft_ms =
                        now + backoff_ms(eff.surface_refresh_ms, inner.provider.aloft_failures);
                    drop(inner);
                    log::info!(
                        "Weather provider: winds-aloft refresh failed ({e}); the cached forecast stays."
                    );
                    record_error(state, &e);
                }
            }
        }
    }
    if !fetched.is_empty() || cache.last_error.is_some() {
        save(state);
    }
    // The launch plan's forecast, when its cached copy has expired.
    if crate::launch_weather::refresh_due(state).await {
        fetched.push("launch");
    }
    fetched
}

/// The refresh task (started with the live predictor).
pub(crate) fn spawn(state: std::sync::Arc<AppState>) {
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        let mut interval = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                _ = interval.tick() => { refresh(&state).await; }
                _ = shutdown.recv() => break,
            }
        }
    });
}
