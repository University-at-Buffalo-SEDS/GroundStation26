//! Audience-only saved-flight scene. Tickets authorize only the currently
//! selected recording; query parameters cannot select a different database.
use super::*;
use crate::recording_replay;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct RecordedReplayPlan {
    pub recording_id: String,
    pub upper_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub position_ms: u64,
    pub anchor_server_ms: u64,
    pub speed: f64,
    pub paused: bool,
    pub loop_playback: bool,
    #[serde(default)]
    pub follow_saved: bool,
}
impl RecordedReplayPlan {
    fn valid(&self) -> bool {
        !self.recording_id.is_empty()
            && self.recording_id.len() <= 256
            && (0..=9_007_199_254_740_991).contains(&self.upper_id)
            && self.start_ms >= 0
            && self.end_ms <= 8_640_000_000_000_000
            && self.end_ms >= self.start_ms
            && self.position_ms <= self.end_ms.saturating_sub(self.start_ms) as u64
            && self.speed.is_finite()
            && (0.25..=4.).contains(&self.speed)
    }
    pub(super) fn elapsed(&self, now: u64) -> u64 {
        let duration = self.end_ms.saturating_sub(self.start_ms) as u64;
        let elapsed = if self.paused {
            0.
        } else {
            now.saturating_sub(self.anchor_server_ms) as f64 * self.speed
        };
        let value = self
            .position_ms
            .saturating_add(elapsed.max(0.).min(u64::MAX as f64) as u64);
        if self.loop_playback && duration > 0 {
            value % duration
        } else {
            value.min(duration)
        }
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
pub(super) async fn validate_plan(
    state: &MediaState,
    plan: &mut RecordedReplayPlan,
) -> ApiResult<()> {
    if !plan.valid() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Invalid recorded replay selection or playback controls",
        ));
    }
    let saved = recording_replay::saved_snapshot(&state.app, &plan.recording_id)
        .await
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Selected recording is unavailable"))?;
    let (Some(first), Some(last)) = (saved.start_ms, saved.end_ms) else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Selected recording has no saved samples",
        ));
    };
    if plan.upper_id == 0 && plan.start_ms == 0 && plan.end_ms == 0 {
        plan.upper_id = saved.upper_id;
        plan.start_ms = first;
        plan.end_ms = last;
    }
    if plan.upper_id > saved.upper_id
        || plan.start_ms < first
        || plan.end_ms > last
        || !plan.valid()
    {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Recorded replay selection exceeds saved recording bounds",
        ));
    }
    if plan.anchor_server_ms == 0 {
        plan.anchor_server_ms = contract::program_now_ms();
    }
    Ok(())
}

pub(super) fn preserve_grown_snapshot(
    requested: &mut RecordedReplayPlan,
    current: &RecordedReplayPlan,
) {
    if current.follow_saved
        && requested.recording_id == current.recording_id
        && requested.start_ms == current.start_ms
        && requested.upper_id < current.upper_id
    {
        requested.upper_id = current.upper_id;
        requested.end_ms = requested.end_ms.max(current.end_ms);
    }
}

#[derive(Default)]
pub(super) struct SceneCache {
    track: Option<(String, i64, serde_json::Value)>,
    refresh: Option<(String, std::time::Instant)>,
}
#[derive(Deserialize)]
struct WindowQuery {
    recording_id: String,
    after_id: i64,
    start_ms: i64,
    end_ms: i64,
    upper_id: i64,
}

pub(super) fn routes() -> Router<Arc<MediaState>> {
    Router::new()
        .route("/api/media-assets/recorded-vehicle", get(page))
        .route("/api/media-assets/recorded-vehicle/state", get(scene_state))
        .route(
            "/api/media-assets/recorded-vehicle/control",
            post(contract::control_recorded_broadcast),
        )
        .route("/api/media-assets/recorded-vehicle/window", get(window))
        .route(
            "/api/media-assets/recorded-vehicle/trajectory",
            get(trajectory),
        )
        .route("/assets/three/saved-replay-player.js", get(player_asset))
}
fn no_store(value: impl Serialize) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn selected(state: &MediaState) -> ApiResult<(RecordedReplayPlan, serde_json::Value)> {
    let presentation = contract::read_presentation(state).await?;
    let plan = presentation
        .broadcast
        .recorded_replay
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "No recorded flight replay selected"))?;
    if !plan.valid() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Saved replay controls are invalid",
        ));
    }
    let config = serde_json::to_value(&presentation.vehicle).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Replay configuration unavailable",
        )
    })?;
    // Window filters use saved configured bindings. The scene endpoint
    // separately normalizes model URLs into narrow media capabilities.
    Ok((plan, config))
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn page(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<contract::MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    contract::authorize_media(&state, &headers, &query, "program").await?;
    selected(&state).await?;
    let html = gs_browser_assets::asset_bytes("RECORDED_VEHICLE_HTML").ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "Selected frontend has no recorded flight scene",
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response())
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn player_asset() -> ApiResult<Response> {
    let bytes = gs_browser_assets::asset_bytes("SAVED_REPLAY_PLAYER_JS")
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "Replay player asset unavailable"))?;
    Ok(([(header::CONTENT_TYPE, "text/javascript")], bytes).into_response())
}
/// Expand only the selected saved flight, at most once per five seconds for all
/// viewers together. Never silently jump into a later flight in the same file.
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn refresh_saved(state: &Arc<MediaState>) -> ApiResult<()> {
    let presentation = contract::read_presentation(state).await?;
    let Some(plan) = presentation.broadcast.recorded_replay else {
        return Ok(());
    };
    if !plan.follow_saved {
        return Ok(());
    }
    let identity = format!("{}:{}:{}", plan.recording_id, plan.start_ms, plan.upper_id);
    {
        let mut cache = state.recorded_vehicle_cache.lock().await;
        if cache.refresh.as_ref().is_some_and(|(id, at)| {
            id == &identity && at.elapsed() < std::time::Duration::from_secs(5)
        }) {
            return Ok(());
        }
        cache.refresh = Some((identity, std::time::Instant::now()));
    }
    let saved = recording_replay::saved_flight_snapshot(&state.app, &plan.recording_id)
        .await
        .map_err(|_| {
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Saved flight refresh unavailable",
            )
        })?;
    let Some(end) = saved.end_ms else {
        return Ok(());
    };
    if saved.start_ms != Some(plan.start_ms) || saved.upper_id <= plan.upper_id || end < plan.end_ms
    {
        return Ok(());
    }
    let mut next = plan.clone();
    let now = contract::program_now_ms();
    next.position_ms = plan.elapsed(now);
    next.anchor_server_ms = now;
    next.upper_id = saved.upper_id;
    next.end_ms = end;
    if !next.valid() {
        return Ok(());
    }
    // A saved-DB scan never holds the presentation write lock. Preserve any
    // operator edit made while that scan was running.
    let _guard = state.presentation_write.lock().await;
    let mut presentation = contract::read_presentation(state).await?;
    if presentation.broadcast.recorded_replay.as_ref() != Some(&plan) {
        return Ok(());
    }
    presentation.broadcast.recorded_replay = Some(next.clone());
    // This is playback state advancement, not an operator configuration edit.
    // Audience selection identity includes bounds, independently of revision.
    contract::write_presentation(state, &presentation).await?;
    state.recorded_vehicle_cache.lock().await.refresh = Some((
        format!("{}:{}:{}", next.recording_id, next.start_ms, next.upper_id),
        std::time::Instant::now(),
    ));
    Ok(())
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn scene_state(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<contract::MediaQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    contract::authorize_media(&state, &headers, &query, "program").await?;
    refresh_saved(&state).await?;
    let (plan, _) = selected(&state).await?;
    let config = contract::recorded_vehicle_config(&state, &headers, &query).await?;
    let now = contract::program_now_ms();
    // The audience page labels the replay with the data it reads.
    let data_source =
        recording_replay::data_source::describe_id(&state.app, &plan.recording_id).await;
    Ok(no_store(
        serde_json::json!({"replay_position_ms":plan.elapsed(now),"plan":plan,"config":config,"server_now_ms":now,"vehicle_geometry":crate::vehicle_geometry::current(&state.app).as_ref(),"data_source":data_source}),
    ))
}
fn requested_types(config: &serde_json::Value) -> Vec<String> {
    let mut types = BTreeSet::from([
        "GPS_DATA".to_owned(),
        "GPS_NAV".to_owned(),
        "GPS".to_owned(),
        "ROCKET_GPS".to_owned(),
        "FLIGHT_STATE".to_owned(),
    ]);
    fn visit(value: &serde_json::Value, out: &mut BTreeSet<String>) {
        match value {
            serde_json::Value::Object(values) => {
                if let Some(ty) = values.get("data_type").and_then(|v| v.as_str())
                    && !ty.is_empty()
                    && ty.len() <= 128
                {
                    out.insert(ty.to_owned());
                }
                for value in values.values() {
                    visit(value, out);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(value, out);
                }
            }
            _ => {}
        }
    }
    visit(config, &mut types);
    types.into_iter().collect()
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn window(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<contract::MediaQuery>,
    Query(window): Query<WindowQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    contract::authorize_media(&state, &headers, &query, "program").await?;
    let (plan, config) = selected(&state).await?;
    if window.recording_id != plan.recording_id
        || window.upper_id != plan.upper_id
        || window.start_ms < plan.start_ms
        || window.end_ms > plan.end_ms
    {
        return Err(error(
            StatusCode::CONFLICT,
            "Selected recorded replay changed; reload its snapshot",
        ));
    }
    let page = recording_replay::saved_window(
        &state.app,
        &plan.recording_id,
        plan.upper_id,
        window.after_id,
        window.start_ms,
        window.end_ms,
        requested_types(&config),
    )
    .await
    .map_err(|_| {
        error(
            StatusCode::BAD_REQUEST,
            "Invalid or unavailable saved replay window",
        )
    })?;
    let mut value = serde_json::to_value(page).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Replay serialization failed",
        )
    })?;
    value["recording_id"] = serde_json::json!(plan.recording_id);
    Ok(no_store(value))
}
#[derive(Deserialize)]
struct TrajectoryQuery {
    recording_id: String,
    upper_id: i64,
}
#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn trajectory(
    State(state): State<Arc<MediaState>>,
    Query(query): Query<contract::MediaQuery>,
    Query(expected): Query<TrajectoryQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    contract::authorize_media(&state, &headers, &query, "program").await?;
    let (plan, _) = selected(&state).await?;
    if expected.recording_id != plan.recording_id || expected.upper_id != plan.upper_id {
        return Err(error(
            StatusCode::CONFLICT,
            "Selected recorded replay changed; reload its snapshot",
        ));
    }
    let mut cache = state.recorded_vehicle_cache.lock().await;
    if let Some((id, upper, value)) = &cache.track
        && id == &plan.recording_id
        && *upper == plan.upper_id
    {
        return Ok(no_store(value.clone()));
    }
    let value = recording_replay::saved_trajectory(&state.app, &plan.recording_id, plan.upper_id)
        .await
        .map_err(|_| {
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Selected saved trajectory is unavailable",
            )
        })?;
    let mut value = serde_json::to_value(value).map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Trajectory serialization failed",
        )
    })?;
    value["recording_id"] = serde_json::json!(plan.recording_id);
    cache.track = Some((plan.recording_id, plan.upper_id, value.clone()));
    Ok(no_store(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> RecordedReplayPlan {
        RecordedReplayPlan {
            recording_id: "one.db".into(),
            upper_id: 10,
            start_ms: 1000,
            end_ms: 11000,
            position_ms: 2000,
            anchor_server_ms: 50000,
            speed: 1.,
            paused: false,
            loop_playback: false,
            follow_saved: false,
        }
    }

    async fn media_state(root: &std::path::Path, allow: bool) -> Arc<MediaState> {
        Arc::new(MediaState {
            app: crate::recording_export::tests::export_state(root, allow).await,
            client: reqwest::Client::new(),
            api_url: String::new(),
            webrtc_url: String::new(),
            hls_url: String::new(),
            relay_password: String::new(),
            models: root.to_path_buf(),
            recordings: root.to_path_buf(),
            model_write: Mutex::new(()),
            voice: Arc::new(crate::voice::VoiceHub::default()),
            presentation_write: Mutex::new(()),
            tickets: Mutex::new(Vec::new()),
            replays: Mutex::new(Default::default()),
            program_history: Mutex::new(Default::default()),
            program_trajectory: Default::default(),
            hls_segments: Mutex::new(Default::default()),
            preview_sessions: Mutex::new(Vec::new()),
            publishers: Mutex::new(Vec::new()),
            cameras: Default::default(),
            publish_offer: Mutex::new(()),
            transcoding: Mutex::default(),
            recorded_vehicle_cache: Mutex::new(Default::default()),
        })
    }
    async fn insert(db: &sqlx::SqlitePool, time: i64, kind: &str, values: &str) {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json) VALUES (?,'FC',?,?)")
            .bind(time).bind(kind).bind(values).execute(db).await.unwrap();
    }
    #[tokio::test]
    async fn follow_saved_is_opt_in_bounded_preserves_playback_and_never_changes_flights() {
        let root = crate::recording_export::tests::TestDirectory::new();
        let state = media_state(&root.0, true).await;
        let id = "groundstation_recording_1.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "FLIGHT_STATE", "[8]").await;
        insert(&db, 2000, "GPS_DATA", "[43,-78,300]").await;
        let mut p = plan();
        p.recording_id = id.into();
        p.upper_id = 2;
        p.end_ms = 2000;
        p.position_ms = 500;
        p.paused = true;
        let mut presentation = contract::read_presentation(&state).await.unwrap();
        presentation.broadcast.recorded_replay = Some(p.clone());
        contract::write_presentation(&state, &presentation)
            .await
            .unwrap();
        insert(&db, 3000, "GPS_DATA", "[43,-78,4000]").await;
        refresh_saved(&state).await.unwrap();
        assert_eq!(
            selected(&state).await.unwrap().0.upper_id,
            2,
            "default snapshot stays frozen"
        );
        p.follow_saved = true;
        presentation.broadcast.recorded_replay = Some(p);
        contract::write_presentation(&state, &presentation)
            .await
            .unwrap();
        refresh_saved(&state).await.unwrap();
        let grown = selected(&state).await.unwrap().0;
        assert_eq!(
            (
                grown.upper_id,
                grown.end_ms,
                grown.position_ms,
                grown.paused
            ),
            (3, 3000, 500, true)
        );
        insert(&db, 4000, "GPS_DATA", "[43,-78,5000]").await;
        refresh_saved(&state).await.unwrap();
        assert_eq!(
            selected(&state).await.unwrap().0.upper_id,
            3,
            "shared refresh is throttled"
        );
        state.recorded_vehicle_cache.lock().await.refresh = None;
        refresh_saved(&state).await.unwrap();
        assert_eq!(selected(&state).await.unwrap().0.upper_id, 4);
        let mut stored = contract::read_presentation(&state).await.unwrap();
        let running = stored.broadcast.recorded_replay.as_mut().unwrap();
        running.paused = false;
        running.anchor_server_ms = contract::program_now_ms().saturating_sub(1000);
        contract::write_presentation(&state, &stored).await.unwrap();
        insert(&db, 4500, "GPS_DATA", "[43,-78,6000]").await;
        state.recorded_vehicle_cache.lock().await.refresh = None;
        refresh_saved(&state).await.unwrap();
        let playing = selected(&state).await.unwrap().0;
        assert_eq!(
            (playing.upper_id, playing.end_ms, playing.paused),
            (5, 4500, false)
        );
        assert!(
            (1500..=1600).contains(&playing.position_ms),
            "growing snapshot preserves elapsed replay position"
        );
        insert(&db, 5000, "FLIGHT_STATE", "[1]").await;
        insert(&db, 6000, "FLIGHT_STATE", "[8]").await;
        state.recorded_vehicle_cache.lock().await.refresh = None;
        refresh_saved(&state).await.unwrap();
        let persisted = selected(&state).await.unwrap().0;
        assert_eq!(
            persisted.upper_id, 5,
            "a later flight requires explicit selection"
        );
        assert!(
            persisted.follow_saved,
            "persisted opt-in works without operator presence"
        );
    }
    #[tokio::test]
    async fn audience_capability_is_selected_snapshot_only_and_revocation_is_rechecked() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = crate::recording_export::tests::TestDirectory::new();
        let state = media_state(&root.0, true).await;
        let id = "groundstation_recording_1.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "GPS_DATA", "[43,-78,300]").await;
        insert(&db, 2000, "GPS_DATA", "[43.001,-78,4000]").await;
        let mut plan = plan();
        plan.recording_id = id.into();
        plan.upper_id = 0;
        plan.start_ms = 0;
        plan.end_ms = 0;
        plan.position_ms = 0;
        plan.anchor_server_ms = 0;
        validate_plan(&state, &mut plan).await.unwrap();
        assert_eq!((plan.upper_id, plan.start_ms, plan.end_ms), (2, 1000, 2000));
        assert!(plan.anchor_server_ms > 0);
        let mut presentation: contract::Presentation =
            serde_json::from_value(serde_json::json!({})).unwrap();
        presentation.broadcast.recorded_replay = Some(plan.clone());
        tokio::fs::write(
            root.0.join("_presentation.json"),
            serde_json::to_vec(&presentation).unwrap(),
        )
        .await
        .unwrap();
        let ticket = contract::ticket(&state, &HeaderMap::new(), "program")
            .await
            .unwrap();
        let app = routes().with_state(state.clone());
        let request = |path: String| Request::builder().uri(path).body(Body::empty()).unwrap();
        let state_url = format!("/api/media-assets/recorded-vehicle/state?ticket={ticket}");
        let response = app
            .clone()
            .oneshot(request(state_url.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(body["plan"]["recording_id"], id);
        let window_url = format!(
            "/api/media-assets/recorded-vehicle/window?ticket={ticket}&recording_id={id}&upper_id=2&after_id=0&start_ms=1000&end_ms=2000"
        );
        let response = app
            .clone()
            .oneshot(request(window_url.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(body["rows"].as_array().unwrap().len(), 2);
        assert_eq!(
            app.clone()
                .oneshot(request(
                    window_url.replace(id, "groundstation_recording_2.db")
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(request(window_url.replace("upper_id=2", "upper_id=3")))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            app.clone()
                .oneshot(request(window_url.replace("end_ms=2000", "end_ms=9000")))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let track_url = format!(
            "/api/media-assets/recorded-vehicle/trajectory?ticket={ticket}&recording_id={id}&upper_id=2"
        );
        let response = app
            .clone()
            .oneshot(request(track_url.clone()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let before = to_bytes(response.into_body(), 100000).await.unwrap();
        insert(&db, 3000, "GPS_DATA", "[43.002,-78,9000]").await;
        let response = app.clone().oneshot(request(track_url)).await.unwrap();
        assert_eq!(
            to_bytes(response.into_body(), 100000).await.unwrap(),
            before,
            "newlyappendeddata cannotchangefrozenreplay"
        );
        let mut invalid = plan.clone();
        invalid.recording_id = "../outside.db".into();
        assert!(validate_plan(&state, &mut invalid).await.is_err());
        state.tickets.lock().await.clear();
        assert_eq!(
            app.clone()
                .oneshot(request(state_url))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let denied = routes().with_state(media_state(&root.0, false).await);
        assert!(matches!(
            denied
                .oneshot(request("/api/media-assets/recorded-vehicle/state".into()))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ));
        assert!(!root.0.join("outside.db").exists());
    }
    #[tokio::test]
    async fn uploaded_replay_models_receive_only_their_own_media_capability() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = crate::recording_export::tests::TestDirectory::new();
        let state = media_state(&root.0, true).await;
        std::fs::create_dir(root.0.join("stage-1")).unwrap();
        std::fs::write(
            root.0.join("stage-1/rocket.glb"),
            gs_browser_assets::VEHICLE_MODEL,
        )
        .unwrap();
        let id = "groundstation_recording_1.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "GPS_DATA", "[43,-78,300]").await;
        insert(&db, 2000, "GPS_DATA", "[43,-78,4000]").await;
        let mut p = plan();
        p.recording_id = id.into();
        p.upper_id = 2;
        p.start_ms = 1000;
        p.end_ms = 2000;
        p.position_ms = 0;
        std::fs::write(root.0.join("_presentation.json"),serde_json::to_vec(&serde_json::json!({"broadcast":{"recorded_replay":p},"vehicle":{"model_url":"/api/stage-models/stage-1/rocket"}})).unwrap()).unwrap();
        let program = contract::ticket(&state, &HeaderMap::new(), "program")
            .await
            .unwrap();
        let app = contract::routes().merge(routes()).with_state(state);
        let request = |path: String| Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = app
            .clone()
            .oneshot(request(format!(
                "/api/media-assets/recorded-vehicle/state?ticket={program}"
            )))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        let url = body["config"]["model_url"].as_str().unwrap();
        assert!(url.starts_with("/api/media-assets/models/stage-1/rocket?ticket="));
        assert!(!url.ends_with(&program));
        assert_eq!(
            app.clone()
                .oneshot(request(format!(
                    "/api/media-assets/models/stage-1/rocket?ticket={program}"
                )))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = app.oneshot(request(url.into())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            &to_bytes(response.into_body(), 1000000).await.unwrap()[..4],
            b"glTF"
        );
    }
    #[tokio::test]
    async fn stream_manager_selection_is_persisted_and_stale_or_viewer_writes_are_rejected() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = crate::recording_export::tests::TestDirectory::new();
        let mut state = media_state(&root.0, false).await;
        let users = root.0.join("operator-users.json");
        std::fs::write(&users,serde_json::to_vec(&serde_json::json!({"anonymous":{"view_data":false},"users":[
            {"username":"operator","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"viewer","roles":["stream_viewer"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}
        ]})).unwrap()).unwrap();
        let inner = Arc::get_mut(&mut state).unwrap();
        Arc::get_mut(&mut inner.app).unwrap().auth = Arc::new(crate::auth::AuthManager::new(users));
        for name in ["operator", "viewer"] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,'[]',0,9999999999999)")
                .bind(crate::auth::session_row_key(&format!("fixture-{name}"))).bind(name).execute(&state.app.auth_db).await.unwrap();
        }
        let id = "groundstation_recording_1.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "GPS_DATA", "[43,-78,300]").await;
        insert(&db, 2000, "GPS_DATA", "[43,-78,4000]").await;
        let mut selection = plan();
        selection.recording_id = id.into();
        selection.upper_id = 0;
        selection.start_ms = 0;
        selection.end_ms = 0;
        selection.position_ms = 0;
        selection.anchor_server_ms = 0;
        selection.paused = true;
        selection.follow_saved = true;
        let mut broadcast: serde_json::Value =
            serde_json::to_value(contract::Broadcast::default()).unwrap();
        broadcast["layout"] = "recorded-replay".into();
        broadcast["recorded_replay"] = serde_json::to_value(selection).unwrap();
        let app = contract::routes().merge(routes()).with_state(state.clone());
        let request = |name: &str, body: serde_json::Value, path: &str| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer fixture-{name}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        };
        assert_eq!(
            app.clone()
                .oneshot(request(
                    "viewer",
                    broadcast.clone(),
                    "/api/media-assets/recorded-vehicle/control"
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let response = app
            .clone()
            .oneshot(request(
                "operator",
                broadcast.clone(),
                "/api/media-assets/recorded-vehicle/control",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(saved["revision"], 1);
        assert_eq!(saved["recorded_replay"]["upper_id"], 2);
        assert_eq!(saved["recorded_replay"]["start_ms"], 1000);
        assert_eq!(
            app.clone()
                .oneshot(request(
                    "operator",
                    broadcast,
                    "/api/media-assets/recorded-vehicle/control"
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT,
            "oldoperatorpagecannotoverwriteanewprogramme"
        );
        // A long-lived ordinary scene draft must survive automatic playback
        // growth, without rolling back its snapshot or replay clock.
        insert(&db, 3000, "GPS_DATA", "[43,-78,5000]").await;
        refresh_saved(&state).await.unwrap();
        let grown = selected(&state).await.unwrap().0;
        let mut scene_draft = saved.clone();
        scene_draft["label"] = "Recovery replay".into();
        let response = app
            .clone()
            .oneshot(request(
                "operator",
                scene_draft,
                "/api/live_streams/control",
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "automatic growth must not conflict with an operator draft"
        );
        let scene_saved: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(
            scene_saved["revision"], 2,
            "only operator edits advance configuration revision"
        );
        assert_eq!(
            scene_saved["recorded_replay"],
            serde_json::to_value(&grown).unwrap(),
            "ordinary save must preserve latest replay state"
        );
        // Simulate growth between an explicit pause/seek request's read and
        // commit. Its controls apply while the new saved bounds remain intact.
        let mut replay_draft = scene_saved.clone();
        replay_draft["recorded_replay"] = saved["recorded_replay"].clone();
        replay_draft["recorded_replay"]["position_ms"] = 250.into();
        replay_draft["recorded_replay"]["paused"] = false.into();
        replay_draft["recorded_replay"]["anchor_server_ms"] = 0.into();
        insert(&db, 4000, "GPS_DATA", "[43,-78,6000]").await;
        state.recorded_vehicle_cache.lock().await.refresh = None;
        refresh_saved(&state).await.unwrap();
        let response = app
            .clone()
            .oneshot(request(
                "operator",
                replay_draft,
                "/api/media-assets/recorded-vehicle/control",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(saved["revision"], 3);
        assert_eq!(saved["recorded_replay"]["upper_id"], 4);
        assert_eq!(saved["recorded_replay"]["end_ms"], 4000);
        assert_eq!(saved["recorded_replay"]["position_ms"], 250);
        assert_eq!(saved["recorded_replay"]["paused"], false);
        assert_eq!(
            app.clone()
                .oneshot(request(
                    "operator",
                    scene_saved,
                    "/api/live_streams/control"
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT,
            "a genuine intervening operator edit still conflicts"
        );
        let persisted: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(root.0.join("_presentation.json"))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            persisted["broadcast"]["recorded_replay"],
            saved["recorded_replay"]
        );
        let restarted = media_state(&root.0, true).await;
        let replay = selected(&restarted).await.unwrap().0;
        assert_eq!(replay.recording_id, id);
        assert_eq!(replay.upper_id, 4);
        assert!(!replay.paused);
        assert!(!root.0.join("_presentation.upload").exists());
    }
    /// A stream manager without hardware commands puts a saved flight on the
    /// programme; the audience scene state names the data it replays.
    #[tokio::test]
    async fn stream_manager_puts_a_saved_flight_on_the_programme_with_its_source() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let root = crate::recording_export::tests::TestDirectory::new();
        let mut state = media_state(&root.0, false).await;
        let users = root.0.join("producer-users.json");
        std::fs::write(&users,serde_json::to_vec(&serde_json::json!({"anonymous":{"view_data":false},"users":[
            {"username":"producer","roles":["stream_master"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}
        ]})).unwrap()).unwrap();
        let inner = Arc::get_mut(&mut state).unwrap();
        Arc::get_mut(&mut inner.app).unwrap().auth = Arc::new(crate::auth::AuthManager::new(users));
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES(?,'producer','session',1,0,'[]',0,9999999999999)").bind(crate::auth::session_row_key("fixture-producer"))
            .execute(&state.app.auth_db).await.unwrap();
        let id = "groundstation_recording_2.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        insert(&db, 1000, "GPS_DATA", "[43,-78,300]").await;
        insert(&db, 2000, "GPS_DATA", "[43,-78,4000]").await;
        let mut selection = plan();
        selection.recording_id = id.into();
        selection.upper_id = 0;
        selection.start_ms = 0;
        selection.end_ms = 0;
        selection.position_ms = 0;
        selection.anchor_server_ms = 0;
        let mut broadcast: serde_json::Value =
            serde_json::to_value(contract::Broadcast::default()).unwrap();
        broadcast["layout"] = "recorded-replay".into();
        broadcast["recorded_replay"] = serde_json::to_value(selection).unwrap();
        let app = contract::routes().merge(routes()).with_state(state.clone());
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/media-assets/recorded-vehicle/control")
                    .header(header::AUTHORIZATION, "Bearer fixture-producer")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(&broadcast).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/media-assets/recorded-vehicle/state")
                    .header(header::AUTHORIZATION, "Bearer fixture-producer")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let scene: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(scene["plan"]["recording_id"], id);
        assert_eq!(
            scene["data_source"],
            serde_json::json!({"kind":"ground_station","label":"Ground station recording","boards":[]})
        );
    }
    #[test]
    fn recorded_clock_pause_speed_seek_and_loop_are_bounded() {
        let mut p = plan();
        assert!(p.valid());
        assert_eq!(p.elapsed(51000), 3000);
        assert_eq!(p.elapsed(49000), 2000);
        p.paused = true;
        assert_eq!(p.elapsed(90000), 2000);
        p.paused = false;
        p.speed = 4.;
        assert_eq!(p.elapsed(52000), 10000);
        p.loop_playback = true;
        assert_eq!(p.elapsed(53000), 4000);
        p.speed = f64::NAN;
        assert!(!p.valid());
    }
    #[test]
    fn client_cannot_expand_saved_window_types() {
        let config = serde_json::json!({"attitude":{"roll":{"data_type":"ROLL"}},"motions":[{"binding":{"data_type":"EULER_ANGLES"}}]});
        let types = requested_types(&config);
        assert!(types.contains(&"ROLL".into()));
        assert!(types.contains(&"GPS_DATA".into()));
        assert!(types.contains(&"GPS_NAV".into()));
        assert_eq!(types.len(), 7);
    }
}
