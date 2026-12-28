//! Authenticated WebRTC signaling, camera discovery and persistent per-stage GLB assets.
#[path = "media/cameras.rs"]
mod cameras;
#[path = "media/contract.rs"]
mod contract;
#[path = "media/obs_keys.rs"]
mod obs_keys;
#[path = "media/publishing.rs"]
mod publishing;
#[path = "media/recorded_vehicle.rs"]
mod recorded_vehicle;
#[path = "media/recordings.rs"]
mod recordings;
#[path = "media/rundown.rs"]
mod rundown;
#[path = "media/studio.rs"]
mod studio;
#[path = "media/transcoding.rs"]
mod transcoding;
use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::{auth::Permission, state::AppState};

const MAX_MODEL: usize = 64 * 1024 * 1024;
type ApiResult<T> = Result<T, Response>;

struct MediaState {
    app: Arc<AppState>,
    client: reqwest::Client,
    api_url: String,
    webrtc_url: String,
    hls_url: String,
    relay_password: String,
    model_write: Mutex<()>,
    models: PathBuf,
    recordings: PathBuf,
    voice: Arc<crate::voice::VoiceHub>,
    presentation_write: Mutex<()>,
    tickets: Mutex<Vec<contract::Ticket>>,
    replays: Mutex<contract::replay::ReplayStore>,
    program_history: Mutex<std::collections::VecDeque<(u64, serde_json::Value)>>,
    /// Mission Live's flight track (contract::program::trajectory).
    program_trajectory: std::sync::Mutex<contract::TrajectoryStore>,
    hls_segments: Mutex<std::collections::HashMap<(String, String), u64>>,
    preview_sessions: Mutex<Vec<(String, String, String)>>,
    publishers: Mutex<Vec<publishing::Publisher>>,
    /// Cameras an operator started; empty at boot (see `cameras`).
    cameras: std::sync::Mutex<cameras::Cameras>,
    publish_offer: Mutex<()>,
    transcoding: Mutex<transcoding::Registry>,
    recorded_vehicle_cache: Mutex<recorded_vehicle::SceneCache>,
}

/// Mission Live's trajectory reply for the contract fixtures (docs/backend/program-trajectory.md).
#[cfg(test)]
pub(crate) fn program_trajectory_fixture(app: &AppState, two_stage: bool) -> serde_json::Value {
    contract::program::trajectory::contract_fixture(app, two_stage)
}

fn media_state(
    app: Arc<AppState>,
    relay_password: String,
    voice: Arc<crate::voice::VoiceHub>,
) -> MediaState {
    MediaState {
        app,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("media HTTP client"),
        api_url: std::env::var("GS_VIDEO_API_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:9997".into()),
        webrtc_url: std::env::var("GS_VIDEO_WEBRTC_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8889".into()),
        hls_url: std::env::var("GS_VIDEO_HLS_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8888".into()),
        relay_password,
        voice,
        recordings: recordings_directory(),
        model_write: Mutex::new(()),
        presentation_write: Mutex::new(()),
        tickets: Mutex::new(Vec::new()),
        replays: Mutex::new(Default::default()),
        program_history: Mutex::new(std::collections::VecDeque::new()),
        program_trajectory: Default::default(),
        hls_segments: Mutex::new(std::collections::HashMap::new()),
        preview_sessions: Mutex::new(Vec::new()),
        publishers: Mutex::new(Vec::new()),
        cameras: Default::default(),
        publish_offer: Mutex::new(()),
        transcoding: Mutex::default(),
        recorded_vehicle_cache: Mutex::new(Default::default()),
        models: std::env::var_os("GS_STAGE_MODELS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data/stage_models")),
    }
}

pub fn router(
    app: Arc<AppState>,
    relay_password: String,
    voice: Arc<crate::voice::VoiceHub>,
) -> Router<Arc<AppState>> {
    let state = Arc::new(media_state(app, relay_password, voice));
    tokio::spawn(publishing::reap(state.clone()));
    tokio::spawn(contract::capture_program_history(state.clone()));
    let initial = state.clone();
    tokio::spawn(async move {
        contract::initialize_voice_broadcast(&initial).await;
    });
    Router::new()
        .merge(contract::routes())
        .merge(obs_keys::routes())
        .merge(recordings::routes())
        .merge(publishing::routes())
        .merge(cameras::routes())
        .merge(transcoding::routes())
        .merge(recorded_vehicle::routes())
        .merge(studio::routes())
        .route("/api/video/streams", get(list_streams))
        .route(
            "/api/video/streams/{id}/name",
            post(contract::rename_camera).layer(DefaultBodyLimit::max(1024)),
        )
        .route(
            "/api/video/streams/{id}/whep",
            post(whep_offer).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/video/streams/{id}/whep/{session}",
            delete(whep_delete),
        )
        .route("/api/stage-models", get(list_models))
        .route(
            "/api/stage-models/{stage}/{name}",
            get(download_model)
                .put(upload_model)
                .layer(DefaultBodyLimit::max(MAX_MODEL)),
        )
        .with_state(state)
        .route(
            "/media",
            get(|| async { Html(gs_browser_assets::MEDIA_HTML) }),
        )
}

/// The studio and programme routes over a media state in `root`, with no
/// relay and no background tasks (contract fixtures).
#[cfg(test)]
pub(crate) fn studio_fixture_router(app: Arc<AppState>, root: &std::path::Path) -> Router {
    contract::routes()
        .merge(studio::routes())
        .with_state(studio::test_state(app, root))
}

/// Camera listing and start/stop over a media state in `root` whose relay
/// API is `api_url` (contract fixtures).
#[cfg(test)]
pub(crate) fn camera_fixture_router(
    app: Arc<AppState>,
    root: &std::path::Path,
    api_url: String,
) -> Router {
    let mut state = studio::test_state(app, root);
    let media = Arc::get_mut(&mut state).expect("fresh fixture state");
    media.api_url = api_url;
    media.relay_password = "fixture-only".into();
    contract::routes()
        .merge(cameras::routes())
        .route("/api/video/streams", get(list_streams))
        .with_state(state)
}

/// `GET /api/vehicle_visualization` on its own (the replay bundle snapshots
/// it): the station's handler over a media state that starts no background
/// tasks. Absent when the media routes are (internal flight simulation).
pub(crate) fn view_config_routes(app: Arc<AppState>) -> Router<Arc<AppState>> {
    if crate::flight_sim_runtime::enabled() {
        return Router::new();
    }
    let state = Arc::new(media_state(
        app,
        String::new(),
        Arc::new(crate::voice::VoiceHub::default()),
    ));
    Router::new()
        .route("/api/vehicle_visualization", get(contract::vehicle))
        .with_state(state)
}

pub(crate) fn recordings_directory() -> PathBuf {
    std::env::var_os("GS_VIDEO_RECORDINGS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("backend/data/video_recordings"))
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
fn check_id(id: &str) -> ApiResult<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(error(
            StatusCode::BAD_REQUEST,
            "IDs must be 1–64 ASCII letters, digits, hyphens or underscores",
        ))
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn authorize(
    state: &MediaState,
    headers: &HeaderMap,
    permission: Permission,
) -> ApiResult<()> {
    crate::web::authorize_headers(&state.app, headers, permission)
        .await
        .map(|_| ())
}

fn upstream_error(err: reqwest::Error) -> Response {
    let err = err.without_url();
    log::warn!("video relay: {err}");
    error(
        StatusCode::BAD_GATEWAY,
        "Video relay unavailable; check MediaMTX and video configuration",
    )
}

#[derive(Serialize)]
struct StreamInfo {
    id: String,
    name: String,
    live: bool,
    /// Started by an operator. A stopped camera sends nothing.
    running: bool,
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn list_streams(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Vec<StreamInfo>>> {
    contract::authorize_preview(&state, &headers).await?;
    let mut streams = fetch_streams(&state).await?.0;
    let presentation = contract::read_presentation(&state).await?;
    for stream in &mut streams {
        let logical = stream.id.strip_prefix("transcoded-").unwrap_or(&stream.id);
        if let Some(label) = presentation.stream_labels.get(logical) {
            stream.name = label.clone();
        }
    }
    Ok(axum::Json(streams))
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn fetch_streams(state: &MediaState) -> ApiResult<axum::Json<Vec<StreamInfo>>> {
    Ok(axum::Json(
        transcoding::choose(state, fetch_streams_raw(state).await?.0).await,
    ))
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn fetch_streams_raw(state: &MediaState) -> ApiResult<axum::Json<Vec<StreamInfo>>> {
    let response = state
        .client
        .get(format!(
            "{}/v3/paths/list?itemsPerPage=1000",
            state.api_url.trim_end_matches('/')
        ))
        .basic_auth("groundstation", Some(&state.relay_password))
        .send()
        .await
        .map_err(upstream_error)?
        .error_for_status()
        .map_err(upstream_error)?;
    let body: serde_json::Value = response.json().await.map_err(upstream_error)?;
    let labels: std::collections::HashMap<_, _> = state
        .publishers
        .lock()
        .await
        .iter()
        .map(|p| (p.id.clone(), p.label.clone()))
        .collect();
    let cameras = state.cameras.lock().unwrap();
    let mut streams: Vec<StreamInfo> = body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["name"].as_str()?;
            let running = cameras.is_running(id);
            valid_id(id).then(|| StreamInfo {
                id: id.into(),
                name: labels.get(id).cloned().unwrap_or_else(|| id.to_owned()),
                // A stopped camera is being disconnected; show it off now.
                live: running && item["ready"].as_bool().unwrap_or(false),
                running,
            })
        })
        .collect();
    // Started cameras still connecting and stopped cameras that asked to send.
    for (id, running) in cameras.idle(std::time::Instant::now()) {
        if !streams.iter().any(|s| s.id == id) {
            streams.push(StreamInfo {
                name: id.clone(),
                id,
                live: false,
                running,
            });
        }
    }
    Ok(axum::Json(streams))
}

fn session_id(location: &str) -> Option<&str> {
    let id = location.rsplit('/').next()?;
    valid_id(id).then_some(id)
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn whep_offer(
    State(state): State<Arc<MediaState>>,
    Path(id): Path<String>,
    Query(query): Query<contract::MediaQuery>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Response> {
    contract::authorize_preview_media(&state, &headers, &query, &format!("stream:{id}")).await?;
    check_id(&id)?;
    // Watching never starts a camera.
    if !state.cameras.lock().unwrap().is_running(&id) {
        return Err(error(StatusCode::CONFLICT, "Camera off"));
    }
    let upstream = state
        .client
        .post(format!(
            "{}/{id}/whep",
            state.webrtc_url.trim_end_matches('/')
        ))
        .basic_auth("groundstation", Some(&state.relay_password))
        .header(header::CONTENT_TYPE, "application/sdp")
        .body(bytes)
        .send()
        .await
        .map_err(upstream_error)?;
    let status = upstream.status();
    if !status.is_success() {
        return Err(error(status, "Camera playback unavailable"));
    }
    let session = upstream
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(session_id)
        .ok_or_else(|| error(StatusCode::BAD_GATEWAY, "Invalid video session response"))?
        .to_owned();
    let body = upstream.bytes().await.map_err(upstream_error)?;
    // Serialize registration against role changes: an in-flight offer must not
    // establish a new live preview after its owner's role has been revoked.
    let _guard = state.presentation_write.lock().await;
    let mut owner =
        contract::preview_owner(&state, &headers, &query, &format!("stream:{id}")).await;
    if owner.is_ok() && state.preview_sessions.lock().await.len() >= 16384 {
        owner = Err(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Live preview session limit reached",
        ));
    }
    match owner {
        Ok(owner) => {
            state
                .preview_sessions
                .lock()
                .await
                .push((owner, id.clone(), session.clone()));
        }
        Err(err) => {
            let _ = state
                .client
                .delete(format!(
                    "{}/{id}/whep/{session}",
                    state.webrtc_url.trim_end_matches('/')
                ))
                .basic_auth("groundstation", Some(&state.relay_password))
                .send()
                .await;
            return Err(err);
        }
    }
    Ok((
        status,
        [
            (header::CONTENT_TYPE, "application/sdp".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (
                header::LOCATION,
                format!("/api/video/streams/{id}/whep/{session}"),
            ),
        ],
        body,
    )
        .into_response())
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn whep_delete(
    State(state): State<Arc<MediaState>>,
    Path((id, session)): Path<(String, String)>,
    Query(query): Query<contract::MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    contract::authorize_media(&state, &headers, &query, &format!("stream:{id}")).await?;
    check_id(&id)?;
    check_id(&session)?;
    state
        .preview_sessions
        .lock()
        .await
        .retain(|(_, stream, key)| stream != &id || key != &session);
    let upstream = state
        .client
        .request(
            Method::DELETE,
            format!(
                "{}/{id}/whep/{session}",
                state.webrtc_url.trim_end_matches('/')
            ),
        )
        .basic_auth("groundstation", Some(&state.relay_password))
        .send()
        .await
        .map_err(upstream_error)?;
    Ok(upstream.status())
}

fn valid_glb(bytes: &[u8]) -> bool {
    if bytes.len() < 20 || &bytes[..4] != b"glTF" {
        return false;
    }
    let number =
        |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
    if number(4) != 2 || number(8) != bytes.len() || &bytes[16..20] != b"JSON" {
        return false;
    }
    let mut offset = 12;
    while offset < bytes.len() {
        if bytes.len() - offset < 8 {
            return false;
        }
        let len = number(offset);
        if len % 4 != 0 || len > bytes.len() - offset - 8 {
            return false;
        }
        if offset == 12
            && serde_json::from_slice::<serde_json::Value>(&bytes[20..20 + len]).is_err()
        {
            return false;
        }
        offset += 8 + len;
    }
    offset == bytes.len()
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
fn model_path(state: &MediaState, stage: &str, name: &str) -> ApiResult<PathBuf> {
    check_id(stage)?;
    check_id(name)?;
    Ok(state.models.join(stage).join(format!("{name}.glb")))
}

fn io_error(err: std::io::Error) -> Response {
    if err.kind() == std::io::ErrorKind::NotFound {
        error(StatusCode::NOT_FOUND, "Model not found")
    } else {
        log::error!("stage model storage: {err}");
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Model storage unavailable",
        )
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn upload_model(
    State(state): State<Arc<MediaState>>,
    Path((stage, name)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<StatusCode> {
    authorize(&state, &headers, Permission::SendCommands).await?;
    let path = model_path(&state, &stage, &name)?;
    if !valid_glb(&bytes) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Expected a GLB version 2 file",
        ));
    }
    let _guard = state.model_write.lock().await;
    tokio::fs::create_dir_all(path.parent().unwrap())
        .await
        .map_err(io_error)?;
    let temporary = path.with_extension("upload");
    tokio::fs::write(&temporary, &bytes)
        .await
        .map_err(io_error)?;
    tokio::fs::rename(&temporary, &path)
        .await
        .map_err(io_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn download_model(
    State(state): State<Arc<MediaState>>,
    Path((stage, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    authorize(&state, &headers, Permission::ViewData).await?;
    let path = model_path(&state, &stage, &name)?;
    let bytes = tokio::fs::read(path).await.map_err(io_error)?;
    Ok((
        [
            (header::CONTENT_TYPE, "model/gltf-binary"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Serialize)]
struct ModelInfo {
    stage: String,
    name: String,
    size_bytes: u64,
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn list_models(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Vec<ModelInfo>>> {
    authorize(&state, &headers, Permission::ViewData).await?;
    let mut models = Vec::new();
    let mut stages = match tokio::fs::read_dir(&state.models).await {
        Ok(stages) => stages,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(axum::Json(models)),
        Err(err) => return Err(io_error(err)),
    };
    while let Some(stage) = stages.next_entry().await.map_err(io_error)? {
        let stage_id = stage.file_name().to_string_lossy().into_owned();
        if !valid_id(&stage_id) || !stage.file_type().await.map_err(io_error)?.is_dir() {
            continue;
        }
        let mut files = tokio::fs::read_dir(stage.path()).await.map_err(io_error)?;
        while let Some(file) = files.next_entry().await.map_err(io_error)? {
            let path = file.path();
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if path.extension().is_some_and(|ext| ext == "glb")
                && valid_id(&name)
                && file.file_type().await.map_err(io_error)?.is_file()
            {
                models.push(ModelInfo {
                    stage: stage_id.clone(),
                    name,
                    size_bytes: file.metadata().await.map_err(io_error)?.len(),
                });
            }
        }
    }
    models.sort_by(|a, b| (&a.stage, &a.name).cmp(&(&b.stage, &b.name)));
    Ok(axum::Json(models))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loopback-only synthetic media fixture. No sequence tasks or hardware I/O.
    #[tokio::test]
    #[ignore = "manual browser/MediaMTX integration fixture; requires GS_MEDIA_TEST_DIR"]
    async fn serve_synthetic_media() {
        let dir = PathBuf::from(
            std::env::var("GS_MEDIA_TEST_DIR").expect("Set an isolated test directory"),
        );
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("users.json");
        let accounts = [
            ("producer", vec!["stream_master"]),
            ("administrator", vec!["admin"]),
            ("viewer", vec![]),
            ("publisher", vec![]),
            ("operator", vec![]),
        ];
        let mut verifier = [0u8; 32];
        ring::pbkdf2::derive(
            ring::pbkdf2::PBKDF2_HMAC_SHA256,
            std::num::NonZeroU32::new(10000).unwrap(),
            b"fixture-media-salt",
            b"fixture-only-password",
            &mut verifier,
        );
        use base64::Engine;
        let password = serde_json::json!({"algorithm":"pbkdf2_sha256","iterations":10000,"salt_b64":base64::engine::general_purpose::STANDARD.encode(b"fixture-media-salt"),"hash_b64":base64::engine::general_purpose::STANDARD.encode(verifier)});
        let users:Vec<_>=accounts.iter().map(|(name,roles)|serde_json::json!({"username":name,"roles":roles,"password":password,"permissions":{"view_data":true,"send_commands":*name=="operator","voice_transmit":*name=="producer","camera_publish":*name=="producer"||*name=="publisher"}})).collect();
        std::fs::write(&path,serde_json::to_vec(&serde_json::json!({"anonymous":{"view_data":true,"send_commands":false},"users":users})).unwrap()).unwrap();
        let mut app = crate::state::tests::test_app_state().await;
        Arc::get_mut(&mut app).unwrap().auth = Arc::new(crate::auth::AuthManager::new(path));
        crate::ensure_auth_sessions_table(&app.auth_db)
            .await
            .unwrap();
        for (name, _) in accounts {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,'[]',0,9999999999999)")
                .bind(crate::auth::session_row_key(&format!("synthetic-{name}"))).bind(name).execute(&app.auth_db).await.unwrap();
        }
        let voice = Arc::new(crate::voice::VoiceHub::default());
        let routes = router(
            app.clone(),
            std::env::var("GS_VIDEO_PASSWORD").unwrap_or_default(),
            voice.clone(),
        )
        .merge(crate::voice::routes(app.clone(), voice))
        .route("/api/auth/challenge", post(crate::web::login_challenge))
        .route("/api/auth/login", post(crate::web::login))
        .with_state(app);
        let address: std::net::SocketAddr = std::env::var("GS_MEDIA_TEST_BIND")
            .unwrap_or_else(|_| "127.0.0.1:19090".into())
            .parse()
            .expect("synthetic fixture requires a numeric loopback socket address");
        assert!(
            address.ip().is_loopback(),
            "synthetic fixture must remain on loopback"
        );
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        println!("GS_MEDIA_TEST_LISTEN={}", listener.local_addr().unwrap());
        use std::io::Write as _;
        std::io::stdout().flush().unwrap();
        axum::serve(listener, routes).await.unwrap();
    }

    #[test]
    fn ids_cannot_escape_storage() {
        for id in ["", "..", "../stage", "a/b", "a\\b", "stage.glb", "é"] {
            assert!(!valid_id(id));
        }
        assert!(valid_id("stage-1_booster"));
        assert!(!valid_id(&"a".repeat(65)));
    }

    #[test]
    fn glb_container_validation() {
        let json = br#"{"asset":{"version":"2.0"}} "#;
        let mut glb = b"glTF".to_vec();
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&((20 + json.len()) as u32).to_le_bytes());
        glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(json);
        assert!(valid_glb(&glb));
        glb.pop();
        assert!(!valid_glb(&glb));
        assert!(!valid_glb(b"not a model"));
    }

    #[test]
    fn whep_locations_are_rewritten_without_trusting_upstream_hosts() {
        assert_eq!(
            session_id("http://video:8889/front/whep/abc-123"),
            Some("abc-123")
        );
        assert_eq!(session_id("/front/whep/abc-123"), Some("abc-123"));
        assert_eq!(session_id("/front/whep/.."), None);
        assert_eq!(session_id("/front/whep/id?token=secret"), None);
    }
}
