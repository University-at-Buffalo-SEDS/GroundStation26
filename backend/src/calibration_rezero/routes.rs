//! `POST /api/calibration/rezero` (load-cell store) and
//! `POST /api/calibration/htfp/rezero` (HTFP store): `{store endpoint}/rezero`
//! of every sensor the calibration config marks `rezero`.
use super::guards::owner_refusal;
use super::*;
use crate::auth::Permission;
use crate::htfp_live::calibration as htfp;
use crate::state::AppState;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use std::sync::Arc;

pub const LOADCELL_ROUTE: &str = "/api/calibration/rezero";
pub const HTFP_ROUTE: &str = "/api/calibration/htfp/rezero";

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Request {
    /// Measure the new zero; nothing is saved.
    Preview { sensor_id: String },
    /// Save the previewed zero.
    Apply {
        sensor_id: String,
        preview_id: String,
    },
    /// Put back the zero a re-zero replaced: `from_zero_raw` is the zero now
    /// (the re-zero's `zero_raw`), `to_zero_raw` the one to restore (its
    /// `previous_zero_raw`, null for none), `revision` the store's revision
    /// now (the re-zero's `revision`).
    Undo {
        sensor_id: String,
        #[serde(default)]
        revision: Option<u64>,
        #[serde(default)]
        from_zero_raw: Option<f32>,
        #[serde(default)]
        to_zero_raw: Option<f32>,
    },
}

impl Request {
    fn sensor_id(&self) -> &str {
        match self {
            Self::Preview { sensor_id }
            | Self::Apply { sensor_id, .. }
            | Self::Undo { sensor_id, .. } => sensor_id,
        }
    }
}

/// What a save writes besides the zero.
pub struct Save<'a> {
    pub spec: &'a CalibrationSensorSpec,
    pub action: &'static str,
    pub expect_revision: u64,
    pub expect_zero: Option<f32>,
    pub zero: Option<f32>,
    pub by: Option<String>,
    pub samples: Option<usize>,
}

/// The served sensor `sensor_id` of `store`: refused when this station does
/// not list it now (not configured, or its hardware is not paired), it is
/// not re-zeroable or it belongs to another store.
pub fn sensor(
    layout: &loadcell::CalibrationTabLayout,
    sensor_id: &str,
    store: StoreKind,
) -> Result<CalibrationSensorSpec, Refusal> {
    let Some(spec) = layout.sensors.iter().find(|s| s.id == sensor_id) else {
        return refuse(
            StatusCode::NOT_FOUND,
            format!(
                "{sensor_id} is not present on this station (not configured, or its hardware is not paired). Nothing was changed."
            ),
        );
    };
    if !spec.rezero || StoreKind::of(spec) != Some(store) {
        return refuse(
            StatusCode::CONFLICT,
            format!("{} cannot be re-zeroed here.", spec.label),
        );
    }
    Ok(spec.clone())
}

fn no_fit(spec: &CalibrationSensorSpec) -> Refusal {
    (
        StatusCode::CONFLICT,
        format!(
            "{} has no calibration to re-zero; calibrate it first. Nothing was changed.",
            spec.label
        ),
    )
}

fn stale(spec: &CalibrationSensorSpec, expected: u64, now: u64) -> Refusal {
    (
        StatusCode::CONFLICT,
        format!(
            "{} calibration changed since (revision {expected}, now {now}). Nothing was changed: reload and try again.",
            spec.label
        ),
    )
}

/// Measures `spec`'s new zero from the live stream (every guard first).
pub fn preview(
    state: &AppState,
    spec: &CalibrationSensorSpec,
    now_ms: i64,
) -> Result<Preview, Refusal> {
    if let Some(refusal) = owner_refusal(state, &spec.id, &spec.label) {
        return Err(refusal);
    }
    let store = StoreKind::of(spec).ok_or_else(|| no_fit(spec))?;
    // Lock order: the calibration is cloned before the telemetry cache is
    // taken (capture routes hold the calibration while reading the cache).
    let (channel, revision, zero, window, vref) = match store {
        StoreKind::Loadcell => {
            let cfg = state.loadcell_calibration.lock().unwrap().clone();
            let rows = state.recent_telemetry_cache.lock().unwrap();
            if spec.channel == loadcell::CHAMBER_CHANNEL && !cfg.chamber_pt_installed {
                return refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "{} is set as not installed. Nothing was changed.",
                        spec.label
                    ),
                );
            }
            let channel = cfg
                .extra_channels
                .get(&spec.channel)
                .filter(|c| has_fit(c))
                .cloned()
                .ok_or_else(|| no_fit(spec))?;
            let window = average(spec, cfg.kg50_input, rows.iter(), now_ms)?;
            if loadcell::daq_rails_apply()
                && loadcell::loadcell_volts_at_rail_for(&cfg, &spec.id, window.mean)
            {
                return refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "{} reads {} V, at the ADC/amplifier rail: the channel is faulted. Nothing was changed.",
                        spec.label, window.mean
                    ),
                );
            }
            let mcp = loadcell::uses_mcp_reference(&spec.channel);
            if mcp {
                // The live volts are in the station's current reference; so
                // must the calibration be (normalize stamps it), and no
                // sample may predate a reference change.
                if channel
                    .fitted_mcp_vref_v
                    .is_some_and(|fitted| fitted != cfg.mcp_vref_v)
                    || i64::try_from(cfg.mcp_vref_changed_ms).unwrap_or(i64::MAX) > window.first_ms
                {
                    return refuse(
                        StatusCode::CONFLICT,
                        format!(
                            "The DAQ MCP3564R reference changed to {} V during or after this calibration's samples. Nothing was changed: reload and re-zero again.",
                            cfg.mcp_vref_v
                        ),
                    );
                }
            }
            let temperature = loadcell::recent_adc_temperature(rows.iter(), "DAQ", now_ms);
            let Some(zero) =
                loadcell::temperature_corrected_raw(&cfg, &spec.id, window.mean, temperature)
            else {
                return refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "{} has a thermal correction and no fresh DAQ ADC temperature. Nothing was changed.",
                        spec.label
                    ),
                );
            };
            (
                channel,
                cfg.revision,
                zero,
                window,
                mcp.then_some(cfg.mcp_vref_v),
            )
        }
        StoreKind::Htfp => {
            let current = htfp::current();
            let rows = state.recent_telemetry_cache.lock().unwrap();
            let channel = current
                .channels
                .get(&spec.channel)
                .filter(|c| has_fit(c))
                .cloned()
                .ok_or_else(|| no_fit(spec))?;
            let window = average(spec, loadcell::Kg50Input::default(), rows.iter(), now_ms)?;
            (channel, current.revision, window.mean, window, None)
        }
    };
    let (reading_before, previous_zero_reading_after) = readings(&channel, zero);
    Ok(remember(
        Preview {
            preview_id: String::new(),
            sensor_id: spec.id.clone(),
            channel: spec.channel.clone(),
            store,
            revision,
            previous_zero_raw: channel.zero_raw,
            zero_raw: zero,
            reading_before,
            previous_zero_reading_after,
            raw_unit: spec.raw_label.clone(),
            unit: spec.expected_label.clone(),
            samples: window.samples,
            window_ms: WINDOW_MS,
            first_sample_ms: window.first_ms,
            last_sample_ms: window.last_ms,
            expires_ms: 0,
            mcp_vref_v: vref,
        },
        now_ms,
    ))
}

fn change(
    save: &Save<'_>,
    store: StoreKind,
    previous: u64,
    revision: u64,
    channel: GenericCalibrationChannel,
) -> Change {
    Change {
        kind: "zero",
        action: save.action,
        sensor_id: save.spec.id.clone(),
        channel: save.spec.channel.clone(),
        store,
        previous_zero_raw: save.expect_zero,
        zero_raw: save.zero,
        previous_revision: previous,
        revision,
        at_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        by: save.by.clone(),
        samples: save.samples,
        window_ms: save.samples.map(|_| WINDOW_MS),
        calibration: channel,
        warning: None,
    }
}

fn check_channel(
    save: &Save<'_>,
    channel: Option<&GenericCalibrationChannel>,
) -> Result<GenericCalibrationChannel, Refusal> {
    let channel = channel
        .filter(|c| has_fit(c))
        .ok_or_else(|| no_fit(save.spec))?;
    if !same_zero(channel.zero_raw, save.expect_zero) {
        return refuse(
            StatusCode::CONFLICT,
            format!(
                "{} zero is no longer the one this change was made from. Nothing was changed: reload.",
                save.spec.label
            ),
        );
    }
    if save.zero.is_some_and(|z| !z.is_finite()) {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The zero must be a finite number.",
        );
    }
    let mut changed = with_zero(channel, save.zero);
    changed.zero_changed_ms = Some(crate::telemetry_task::get_current_timestamp_ms() as i64);
    Ok(changed)
}

/// Saves the zero in the load-cell store as one new revision, then publishes
/// the calibration to the DAQ once (`publish`) and tells clients once.
pub fn commit_loadcell(
    state: &AppState,
    save: &Save<'_>,
    effects: &Effects<'_>,
) -> Result<Change, Refusal> {
    let (saved, mut change) = {
        let mut current = state.loadcell_calibration.lock().unwrap();
        if current.revision != save.expect_revision {
            return Err(stale(save.spec, save.expect_revision, current.revision));
        }
        let channel = check_channel(save, current.extra_channels.get(&save.spec.channel))?;
        let mut cfg = current.clone();
        let changed_ms = channel.zero_changed_ms.unwrap_or_default();
        loadcell::set_zero(&mut cfg, &save.spec.channel, save.zero, changed_ms);
        (effects.persist)(&mut cfg).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        *current = cfg.clone();
        let change = change(
            save,
            StoreKind::Loadcell,
            save.expect_revision,
            cfg.revision,
            channel,
        );
        (cfg, change)
    };
    if let Err(error) = (effects.publish)(&saved) {
        change.warning = Some(format!(
            "Saved, but not sent to the DAQ yet ({error}); board config sync sends it when the DAQ is reachable."
        ));
    }
    state.broadcast_fill_targets_snapshot();
    Ok(change)
}

/// Saves the zero in the HTFP store as its next revision (the HTFP sees the
/// new `htfp_calibration_revision` and refetches).
pub fn commit_htfp(save: &Save<'_>) -> Result<Change, Refusal> {
    let mut channel_out = None;
    let mut previous = 0;
    let store = htfp::commit(|current| {
        previous = current.revision;
        if current.revision != save.expect_revision {
            return Err(stale(save.spec, save.expect_revision, current.revision));
        }
        let channel = check_channel(save, current.channels.get(&save.spec.channel))?;
        let mut next = current.clone();
        next.channels
            .insert(save.spec.channel.clone(), channel.clone());
        channel_out = Some(channel);
        Ok(next)
    })?;
    Ok(change(
        save,
        StoreKind::Htfp,
        previous,
        store.revision,
        channel_out.unwrap_or_default(),
    ))
}

/// How the load-cell store is written and published: the station's file and
/// the DAQ (`Effects::station`); tests use a file and publish of their own so
/// they never touch the shared calibration file.
pub struct Effects<'a> {
    /// Saves `cfg` as its next revision (`loadcell::save`).
    pub persist: &'a dyn Fn(&mut loadcell::LoadcellCalibrationFile) -> Result<(), String>,
    pub publish: &'a dyn Fn(&loadcell::LoadcellCalibrationFile) -> Result<(), String>,
}

fn commit(
    state: &AppState,
    store: StoreKind,
    save: &Save<'_>,
    effects: &Effects<'_>,
) -> Result<Change, Refusal> {
    let change = match store {
        StoreKind::Loadcell => commit_loadcell(state, save, effects)?,
        StoreKind::Htfp => commit_htfp(save)?,
    };
    log::info!(
        "{} {} zero {:?} -> {:?} (revision {})",
        change.sensor_id,
        change.action,
        change.previous_zero_raw,
        change.zero_raw,
        change.revision
    );
    record(state, &change);
    Ok(change)
}

/// Runs one request against `spec` (authorization done).
pub fn run(
    state: &AppState,
    spec: &CalibrationSensorSpec,
    request: Request,
    by: Option<String>,
    now_ms: i64,
    effects: &Effects<'_>,
) -> Result<serde_json::Value, Refusal> {
    let store = StoreKind::of(spec).ok_or_else(|| no_fit(spec))?;
    match request {
        Request::Preview { .. } => Ok(json(&preview(state, spec, now_ms)?)),
        Request::Apply { preview_id, .. } => {
            let p = take(&preview_id, &spec.id, now_ms)?;
            if let Some(refusal) = owner_refusal(state, &spec.id, &spec.label) {
                return Err(refusal);
            }
            let save = Save {
                spec,
                action: "rezero",
                expect_revision: p.revision,
                expect_zero: p.previous_zero_raw,
                zero: Some(p.zero_raw),
                by,
                samples: Some(p.samples),
            };
            Ok(json(&commit(state, store, &save, effects)?))
        }
        Request::Undo {
            revision,
            from_zero_raw,
            to_zero_raw,
            ..
        } => {
            let Some(revision) = revision else {
                return refuse(
                    StatusCode::PRECONDITION_REQUIRED,
                    "An undo must say which calibration revision it undoes.",
                );
            };
            if let Some(refusal) = owner_refusal(state, &spec.id, &spec.label) {
                return Err(refusal);
            }
            let save = Save {
                spec,
                action: "undo",
                expect_revision: revision,
                expect_zero: from_zero_raw,
                zero: to_zero_raw,
                by,
                samples: None,
            };
            Ok(json(&commit(state, store, &save, effects)?))
        }
    }
}

fn json<T: Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or_default()
}

async fn handle(
    state: Arc<AppState>,
    headers: HeaderMap,
    store: StoreKind,
    request: Request,
) -> Response {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if !crate::web::principal_can_edit_calibration(&principal) {
        return crate::web::calibration_edit_forbidden_response();
    }
    let paired = crate::device_pairing::paired_kinds(&state).await;
    let layout = loadcell::calibration_tab_layout_for(
        loadcell::calibration_tab_layout(),
        &paired,
        crate::htfp_live::pressure_role().as_str(),
    );
    let spec = match sensor(&layout, request.sensor_id(), store) {
        Ok(spec) => spec,
        Err((status, message)) => return (status, message).into_response(),
    };
    // Load-cell store writes take the operator admission like its saves.
    let _claim = if store == StoreKind::Loadcell && !matches!(request, Request::Preview { .. }) {
        match crate::gse::claim_operator_dispatch(&state, admission_generation) {
            Some(claim) => Some(claim),
            None => return crate::web::admission_refused(&state, "Re-zeroing the calibration"),
        }
    } else {
        None
    };
    let now_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let publish =
        |cfg: &loadcell::LoadcellCalibrationFile| crate::web::publish_daq_calibration(&state, cfg);
    let effects = Effects {
        persist: &loadcell::save,
        publish: &publish,
    };
    match run(
        &state,
        &spec,
        request,
        principal.username.clone(),
        now_ms,
        &effects,
    ) {
        Ok(body) => Json(body).into_response(),
        Err((status, message)) => (status, message).into_response(),
    }
}

async fn post_loadcell(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Response {
    handle(state, headers, StoreKind::Loadcell, request).await
}

async fn post_htfp(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Response {
    handle(state, headers, StoreKind::Htfp, request).await
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(LOADCELL_ROUTE, routing::post(post_loadcell))
        .route(HTFP_ROUTE, routing::post(post_htfp))
}
