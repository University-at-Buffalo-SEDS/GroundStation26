use crate::auth::{AuthFailure, LoginChallengeRequest, LoginRequest, Permission};
use crate::fill_targets::{self, FillTargetsConfig};
use crate::firmware_update::{self, FirmwareUpdateStatus};
use crate::i18n::{self, TranslateRequest, TranslateResponse, TranslationCatalogResponse};
use crate::layout;
use crate::loadcell;
use crate::map::{detect_max_native_zoom, selected_map_region, tile_bundle_path};
use crate::sequences::{ActionPolicyMsg, PersistentNotification, command_name};
use crate::state::AppState;
use crate::telemetry_db::{DbQueueItem, DbWrite, LaunchClockMsg, RecordingStatusMsg};
use crate::types::{
    Board, BoardStatusMsg, FlightState, NetworkTopologyMsg, TelemetryCommand, TelemetryRow,
};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, StatusCode, header};
use axum::{
    Json, Router,
    extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, get_service, post},
};
use futures::{SinkExt, StreamExt, stream};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::sqlite::SqlitePoolOptions;
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::{OnceCell, mpsc};
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};

pub(crate) mod alert_reviews;
mod alerts;
mod auth_routes;
mod calibration_routes;
mod commands;
mod config_routes;
pub(crate) mod disconnections;
mod firmware_routes;
mod messages;
mod recent;
mod status_routes;
mod tiles;
mod ws;
mod ws_control;
mod ws_session;
pub use alerts::*;
pub(crate) use auth_routes::*;
pub(crate) use calibration_routes::*;
pub(crate) use commands::*;
use config_routes::*;
use firmware_routes::*;
pub use messages::*;
use recent::*;
use status_routes::*;
use tiles::*;
use ws::*;
pub(crate) use ws_control::*;
use ws_session::*;

// NEW

static FAVICON_DATA: OnceCell<Option<Vec<u8>>> = OnceCell::const_new();
static TILE_DB_POOL: OnceCell<sqlx::SqlitePool> = OnceCell::const_new();
static TILE_DB_MODE: OnceCell<TileDbMode> = OnceCell::const_new();
const RECENT_HISTORY_MS: i64 = 20 * 60 * 1000;
const RECENT_BUCKET_MS: i64 = 20;
const SOFTWARE_COMMAND_DEDUP_MS_DEFAULT: u64 = 500;

#[derive(Deserialize)]
struct TranslationCatalogQuery {
    #[serde(default = "default_translation_lang")]
    lang: String,
}

fn default_translation_lang() -> String {
    "en".to_string()
}

fn software_command_dedup_ms() -> u64 {
    std::env::var("GS_SOFTWARE_COMMAND_DEDUP_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(SOFTWARE_COMMAND_DEDUP_MS_DEFAULT)
}

// Debouncing measures elapsed time, never synchronized network/GPS time.
// A backward clock correction must not suppress commands until it catches up.
fn software_command_clock_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[cfg(test)]
mod alert_reviews_tests;
#[cfg(test)]
mod disconnection_contract_tests;
#[cfg(test)]
mod display_history_tests;
#[cfg(test)]
mod fill_safety_http_tests;
#[cfg(test)]
mod fill_targets_idle_tests;
#[cfg(test)]
mod recent_reader_tests;

fn wants_ndjson(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .any(|mime| mime.starts_with("application/x-ndjson"))
        })
        .unwrap_or(false)
}

/// Public router constructor
pub fn router(state: Arc<AppState>, video_password: String) -> Router {
    crate::raw_stream::start(&state);
    let voice = Arc::new(crate::voice::VoiceHub::default());
    let spa_index = ServeFile::new("./frontend/dist/public/index.html");
    let static_dir = ServeDir::new("./frontend/dist/public")
        .precompressed_br()
        .precompressed_gzip()
        .not_found_service(spa_index.clone());
    Router::new()
        .layer(CompressionLayer::new())
        .route("/", get_service(spa_index.clone()))
        .route("/connect", get_service(spa_index.clone()))
        .route("/login", get_service(spa_index.clone()))
        .route("/dashboard", get_service(spa_index))
        .route(
            "/version",
            get_service(ServeFile::new("./frontend/dist/public/index.html")),
        )
        .route("/api/auth/challenge", post(login_challenge))
        .route("/api/auth/login", post(login))
        .route("/api/auth/session", get(get_session_status))
        .route(
            "/api/station/discovery",
            get(crate::station_pairing::discover)
                .options(crate::station_pairing::discovery_preflight),
        )
        .route("/api/auth/logout", post(logout))
        .route("/api/recent", get(get_recent))
        .route("/api/command", post(send_command_entry))
        .route(
            "/api/network-health/daq/sd/retry",
            post(crate::daq_sd::retry),
        )
        .route("/api/daq/dac", get(crate::daq_dac::get_status))
        .route("/api/daq/dac/config", post(crate::daq_dac::post_config))
        .route("/api/daq/dac/preview", post(crate::daq_dac::post_preview))
        .route("/api/daq/dac/disable", post(crate::daq_dac::disable))
        .route(
            "/api/daq/dac/validation",
            get(crate::daq_dac::get_validation).post(crate::daq_dac::post_validation),
        )
        .route(
            "/api/daq/dac/sweep",
            get(crate::daq_dac::get_sweep).post(crate::daq_dac::post_sweep),
        )
        .route(
            "/api/daq/dac/sweep/cancel",
            post(crate::daq_dac::sweep_cancel),
        )
        .route("/api/rrls/control", get(crate::command_proxy::get_status))
        .route("/api/auto_zero", get(get_auto_zero).post(set_auto_zero))
        .route("/api/auto_zero/launch/cancel", post(cancel_launch_zero))
        .route("/api/alerts", get(get_alerts))
        .route("/api/alert_conditions", get(get_alert_conditions))
        .route(
            "/api/alerts/disconnections",
            get(disconnections::list).post(disconnections::acknowledge),
        )
        .route(
            "/api/alerts/reviews",
            get(alert_reviews::list).post(alert_reviews::review),
        )
        .route("/api/boards", get(get_boards))
        .merge(crate::board_recovery::routes())
        .merge(crate::actuator_plumbing::routes())
        .merge(crate::board_config_sync::routes())
        .merge(crate::valve_board_zero::routes())
        .route("/api/layout", get(get_layout))
        .route("/api/i18n/catalog", get(get_translation_catalog))
        .route("/api/i18n/translate", post(post_translate_texts))
        .route("/api/calibration_config", get(get_calibration_config))
        .route("/api/map_config", get(get_map_config))
        .route(
            "/api/loadcell_calibration",
            get(get_loadcell_calibration).post(set_loadcell_calibration),
        )
        .route(
            "/api/loadcell_calibration/capture_zero",
            post(capture_loadcell_zero),
        )
        .route(
            "/api/loadcell_calibration/capture_span",
            post(capture_loadcell_span),
        )
        .route(
            "/api/loadcell_calibration/refit",
            post(refit_loadcell_channel),
        )
        .route(
            "/api/calibration",
            get(get_loadcell_calibration).post(set_loadcell_calibration),
        )
        .route("/api/calibration/inputs", get(get_loadcell_inputs))
        .route(
            "/api/calibration/kg50_input",
            get(get_kg50_input_status).post(set_kg50_input),
        )
        .route(
            "/api/calibration/kg1000_input",
            get(get_kg1000_input_status).post(set_kg1000_input),
        )
        .route(
            "/api/calibration/chamber_pt",
            get(get_chamber_pt).post(set_chamber_pt),
        )
        .route(
            "/api/calibration/mcp_vref",
            get(get_mcp_reference).post(set_mcp_reference),
        )
        .route(
            "/api/calibration/long_zero",
            get(long_zero_status).post(long_zero_start),
        )
        .route("/api/calibration/long_zero/stop", post(long_zero_stop))
        .route("/api/calibration/long_zero/apply", post(long_zero_apply))
        .route(
            "/api/calibration/thermal_settling",
            get(thermal_settling_status),
        )
        .route(
            "/api/calibration/capture_thermal_zero",
            post(capture_thermal_zero),
        )
        .route("/api/calibration/capture_zero", post(capture_loadcell_zero))
        .route("/api/calibration/capture_span", post(capture_loadcell_span))
        .route("/api/calibration/refit", post(refit_loadcell_channel))
        .route(
            "/api/network_time",
            get(get_network_time).post(crate::system_clock::sync_network),
        )
        .route("/api/launch_clock", get(get_launch_clock))
        .route("/api/network_topology", get(get_network_topology))
        .route("/api/network_diagnostics", get(get_network_diagnostics))
        .route(
            "/api/rrls/status",
            get(|| async { Json(crate::rrls::status()) }),
        )
        .route("/api/radio/modem", get(get_radio_modem))
        .route("/api/radio/modem/check", post(post_radio_modem_check))
        .route("/api/radio/link_stats", get(get_radio_link_stats))
        .route(
            "/api/radio/link_stats/read",
            post(post_radio_link_stats_read),
        )
        .route("/api/firmware/targets", get(get_firmware_targets))
        .route("/api/firmware/updates", get(get_firmware_updates))
        .route("/api/firmware/updates/{id}", get(get_firmware_update))
        .route(
            "/api/firmware/updates/{id}/cancel",
            post(cancel_firmware_update),
        )
        .route("/api/firmware/flash/{board}", post(start_firmware_update))
        .route(
            "/api/firmware/targets/{board}/probe",
            post(probe_firmware_target),
        )
        .route("/api/firmware/inspect", post(inspect_firmware))
        .route("/api/firmware/targets/{board}/install", post(post_install))
        .route("/api/firmware/targets/{board}/abort", post(post_abort))
        .route("/api/firmware/targets/{board}/confirm", post(post_confirm))
        .route("/api/recording_status", get(get_recording_status))
        .merge(crate::recording_export::routes())
        .merge(crate::recording_bundle::routes(voice.clone()))
        .merge(crate::recording_import::routes())
        .merge(crate::recording_firmware::routes())
        .merge(crate::host_power::routes())
        .merge(crate::sd_download::routes())
        .merge(crate::htfp_live::routes())
        .merge(crate::calibration_rezero::routes::routes())
        .route("/api/notifications", get(get_notifications))
        .route("/api/messages", get(get_messages))
        .route(
            "/api/notifications/{id}/dismiss",
            post(dismiss_notification),
        )
        .route("/api/alerts/ack", post(post_alert_ack))
        .route("/api/alerts/history/clear", post(post_alert_history_clear))
        .route("/api/alerts/history/clears", get(get_alert_history_clears))
        .route("/api/action_policy", get(get_action_policy))
        .route("/api/board_abort", get(crate::board_abort::get_status))
        .route(
            "/api/board_abort/refresh",
            post(crate::board_abort::refresh_status),
        )
        .route(
            "/api/fill_targets",
            get(get_fill_targets).post(set_fill_targets),
        )
        .route("/favicon", get(get_favicon))
        .route("/flightstate", get(get_flight_state))
        .route("/api/mission_phase", get(get_mission_phase))
        .route("/api/flight_maxima", get(get_flight_maxima))
        .route("/api/fc_estimator", get(get_fc_estimator))
        .route("/api/gps", get(get_gps))
        .route(crate::station_site::PATH, get(crate::station_site::get))
        .route("/api/antenna/status", get(get_antenna_status))
        .route(
            "/api/station_positions",
            get(crate::antenna::positions::get).post(crate::antenna::positions::set),
        )
        .route("/ws", get(ws_handler))
        .route("/tiles/{z}/{x}/{y}", get(get_tile_jpg))
        .merge(crate::terrain::routes())
        .merge(crate::buildings::routes())
        .merge(crate::credits::routes())
        .merge(crate::flight_phases::routes())
        .route("/favicon.ico", get(get_favicon))
        .route("/valvestate", get(get_valve_state))
        .merge(if crate::flight_sim_runtime::enabled() {
            crate::flight_sim_runtime::unavailable_media_routes()
        } else {
            crate::media::router(state.clone(), video_password, voice.clone())
        })
        .merge(crate::voice::routes(state.clone(), voice))
        .merge(crate::gse::routes())
        .merge(crate::admin::routes())
        .merge(crate::sequence_access::routes())
        .merge(crate::panel_control::routes())
        .merge(crate::checklists::routes())
        .merge(crate::client_settings::routes())
        .merge(crate::watch::routes())
        .merge(crate::diagrams::routes())
        .merge(crate::definitions::routes())
        .merge(crate::vehicle_geometry::routes())
        .merge(crate::raw_stream::routes())
        .merge(crate::mission_sync::routes())
        .merge(crate::station_mode::routes())
        .merge(crate::station_mode_switch::routes())
        .merge(crate::firmware_sim_mode::routes())
        .merge(crate::igt::routes())
        .merge(crate::launch_site::routes())
        .merge(crate::apogee_planner::routes())
        .merge(crate::flight_plan::routes())
        .merge(crate::sim_runs::routes())
        .merge(crate::sim_progress::routes())
        .merge(crate::sim_planning::routes())
        .merge(crate::sim_compare::routes())
        .merge(crate::flightforge_worker::routes())
        .merge(crate::los_predict::routes())
        .merge(crate::live_prediction::routes())
        .merge(crate::sim_weather::routes())
        .merge(crate::launch_weather::routes())
        .merge(crate::model_learning::routes())
        .merge(crate::burn_report::routes())
        .merge(crate::board_upload::routes())
        .merge(crate::flight_review::routes())
        .merge(crate::fire_archive::routes())
        .merge(crate::data_delete::routes())
        .merge(crate::proximity_lock::routes())
        .merge(crate::station_parameters::routes())
        .merge(crate::motor_provider::routes())
        .merge(crate::settings_access::routes())
        .merge(crate::recovery_search::routes())
        .merge(crate::radio_reject_test::routes())
        .merge(crate::station_pairing::manage::routes())
        .merge(crate::device_pairing::routes())
        .merge(crate::launch_history::api::routes())
        // anything that doesn’t match the above routes goes to the static files
        .fallback_service(static_dir)
        // A new web build is picked up on the next load (bundle_cache).
        .layer(axum::middleware::from_fn(crate::bundle_cache::headers))
        // Watch tokens reach only the watch status, map tiles, /api/command and logout.
        .layer(axum::middleware::from_fn(crate::watch::scope_watch_tokens))
        // Stream viewer tokens reach only the raw stream feed and their logout.
        .layer(axum::middleware::from_fn(
            crate::raw_stream::scope_stream_tokens,
        ))
        // Board data upload tokens reach only the board-data upload endpoints.
        .layer(axum::middleware::from_fn(
            crate::board_upload::scope_upload_tokens,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tile_bundle_lifecycle_tests;

#[cfg(test)]
mod live_flight_state_tests;

#[cfg(test)]
pub(crate) mod command_dispatch_tests;

#[cfg(test)]
pub(crate) mod clock_worker_tests;

#[cfg(test)]
mod fill_dump_permission_tests;

#[cfg(test)]
mod notification_delivery_tests;

#[cfg(test)]
mod ws_freshness_tests;

#[cfg(test)]
mod input_setting_admission_tests;
#[cfg(test)]
mod kg50_guard_http_tests;
#[cfg(test)]
mod recovery_direct_ingress_tests;
#[cfg(test)]
mod settings_admission_tests;

#[cfg(test)]
mod recovery_control_settings_tests;

#[cfg(test)]
mod alert_condition_readonly_tests {
    include!("alert_condition_readonly_tests.rs");
}

#[cfg(test)]
#[path = "operator_queue/safe_manual_http_tests.rs"]
mod safe_manual_http_tests;

#[cfg(test)]
mod alert_history_clear_tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
/// Validates, persists and broadcasts new fill targets: the one path for a
/// manual edit and an approved apogee plan. The caller holds the operator
/// dispatch claim and has checked the permission.
pub(crate) fn save_fill_targets(
    state: &AppState,
    cfg: FillTargetsConfig,
) -> Result<FillTargetsConfig, (StatusCode, String)> {
    // The planner's own gate (apogee_planner::apply_refusal) admits an
    // apply only before the fill; the quiet-ground gate is for manual saves.
    save_fill_targets_checked(state, cfg, false, None)
}
/// `source_only`: the caller admitted this request as a fill-source change
/// alone (no operator admission); a target that changed meanwhile refuses it.
/// `actions_unlocked`: None for the planner (gated by its apply_refusal);
/// otherwise whether the request said the app's Actions toggle is unlocked.
/// Outside a quiet ground phase (gse::quiet_ground_refusal) a target change
/// needs it, and, when the layout's `fill_targets_require_actions_enabled`
/// asks, the station's software buttons on too. The toggle itself is
/// client-side, so the station trusts the flag for it. A source-only change
/// keeps its own refusal.
pub(crate) fn save_fill_targets_checked(
    state: &AppState,
    cfg: FillTargetsConfig,
    source_only: bool,
    actions_unlocked: Option<bool>,
) -> Result<FillTargetsConfig, (StatusCode, String)> {
    let flight = state.local_flight_state_snapshot();
    // Read before any lock (a file read); an unreadable layout asks for them.
    let buttons_required = actions_unlocked == Some(true)
        && !source_only
        && crate::layout::load_layout()
            .map(|layout| layout.actions_tab.fill_targets_require_actions_enabled)
            .unwrap_or(true);
    let buttons_on = state.action_policy_snapshot().software_buttons_enabled;
    let result = (|| -> Result<(FillTargetsConfig, bool), (StatusCode, String)> {
        let mut gse = state.gse.lock().unwrap();
        if let (false, Some(unlocked)) = (source_only, actions_unlocked) {
            if let Some(reason) = crate::gse::quiet_ground_refusal(flight, &gse) {
                if !unlocked {
                    return Err((StatusCode::CONFLICT, reason.into()));
                }
                if buttons_required && !buttons_on {
                    return Err((
                        StatusCode::CONFLICT,
                        crate::gse::SOFTWARE_BUTTONS_REFUSAL.into(),
                    ));
                }
            }
        }
        let zero = state.auto_zero.lock().unwrap();
        let mut current = state.fill_targets.lock().unwrap();
        if source_only && !fill_targets::only_source_changed(&current, &cfg) {
            return Err((
                StatusCode::CONFLICT,
                "The fill targets changed meanwhile; reload them and choose the fill source again"
                    .into(),
            ));
        }
        let source_changed = cfg.fill_source != current.fill_source;
        if source_changed && (gse.engine.active() || zero.pending()) {
            return Err((
                StatusCode::CONFLICT,
                "Cancel the fill/zero capture before changing its loadcell source".into(),
            ));
        }
        if let Some(reason) = crate::gse::fill_source::switch_refusal(
            state,
            &gse,
            current.fill_source,
            cfg.fill_source,
        ) {
            return Err((StatusCode::CONFLICT, reason.into()));
        }
        let next = fill_targets::canonical_settings(cfg);
        fill_targets::save(&next).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
        *current = next.clone();
        if source_changed {
            *state.latest_fill_mass_kg.lock().unwrap() = None;
            gse.observe_mass(None);
        }
        Ok((next, source_changed))
    })();
    if result.is_ok() {
        state.broadcast_fill_targets_snapshot();
    }
    let (next, source_changed) = result?;
    if source_changed {
        crate::gse::mass_lock::end_ignore(state, "the fill source changed");
    }
    Ok(next)
}
