//! Opt-in cameras. No camera sends video until an operator starts it.
//!
//! The relay (MediaMTX) asks the station about every publish, read and API
//! request (`authMethod: http`, `POST /api/video/relay-auth`). A camera
//! account may publish, and its sender may probe with a read, only on a path
//! an operator has started; everything else is refused and the path is
//! remembered as a stopped camera so the UI can offer Start. The running set
//! lives in memory only, so a station restart comes back with every camera
//! stopped. Viewing never starts a camera: the relay has no on-demand sources.
use super::*;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

/// How long a refused camera stays listed (senders retry every few seconds).
const REMEMBER: Duration = Duration::from_secs(120);
const MAX_REMEMBERED: usize = 256;

#[derive(Default)]
pub(super) struct Cameras {
    running: HashSet<String>,
    refused: HashMap<String, Instant>,
}

impl Cameras {
    /// A path may receive video: started by an operator, or a transcoded copy
    /// of a started camera.
    pub(super) fn is_running(&self, path: &str) -> bool {
        self.running
            .contains(path.strip_prefix("transcoded-").unwrap_or(path))
    }
    pub(super) fn start(&mut self, id: &str) {
        self.refused.remove(id);
        self.running.insert(id.to_owned());
    }
    pub(super) fn stop(&mut self, id: &str) -> bool {
        self.running.remove(id)
    }
    fn refuse(&mut self, path: &str, now: Instant) {
        // Browser and transcoded paths are named by the station itself.
        if !valid_id(path) || path.starts_with("browser-") || path.starts_with("transcoded-") {
            return;
        }
        self.refused
            .retain(|_, seen| now.duration_since(*seen) < REMEMBER);
        if self.refused.len() < MAX_REMEMBERED || self.refused.contains_key(path) {
            self.refused.insert(path.to_owned(), now);
        }
    }
    /// Cameras that are not sending: started ones still connecting, and
    /// stopped ones that asked recently.
    pub(super) fn idle(&self, now: Instant) -> Vec<(String, bool)> {
        let mut out: Vec<(String, bool)> = self
            .running
            .iter()
            .filter(|id| !id.starts_with("browser-"))
            .map(|id| (id.clone(), true))
            .chain(
                self.refused
                    .iter()
                    .filter(|(id, seen)| {
                        now.duration_since(**seen) < REMEMBER && !self.running.contains(*id)
                    })
                    .map(|(id, _)| (id.clone(), false)),
            )
            .collect();
        out.sort();
        out
    }
}

pub(super) fn routes() -> Router<Arc<MediaState>> {
    Router::new()
        .route(
            "/api/video/relay-auth",
            post(relay_auth).layer(DefaultBodyLimit::max(8 * 1024)),
        )
        .route("/api/video/streams/{id}/start", post(start))
        .route("/api/video/streams/{id}/stop", post(stop))
}

#[derive(serde::Deserialize)]
struct RelayRequest {
    #[serde(default)]
    user: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    path: String,
}

fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// The relay's authentication hook. Credentials are the relay password the
/// station already holds; an empty password fails closed.
fn relay_decision(state: &MediaState, request: &RelayRequest) -> bool {
    if state.relay_password.is_empty() || !same_secret(&request.password, &state.relay_password) {
        return false;
    }
    match (request.user.as_str(), request.action.as_str()) {
        ("groundstation", "read" | "playback" | "api") => true,
        // A sender probes with a read before it opens its camera.
        ("camera", "publish" | "read") => {
            let mut cameras = state.cameras.lock().unwrap();
            let allowed = cameras.is_running(&request.path);
            if !allowed {
                cameras.refuse(&request.path, Instant::now());
            }
            allowed
        }
        _ => false,
    }
}

async fn relay_auth(
    State(state): State<Arc<MediaState>>,
    axum::Json(request): axum::Json<RelayRequest>,
) -> StatusCode {
    if relay_decision(&state, &request) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::UNAUTHORIZED
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn manager(state: &MediaState, headers: &HeaderMap) -> ApiResult<()> {
    let principal =
        crate::web::authorize_headers(&state.app, headers, Permission::ViewData).await?;
    if principal.can_manage_stream() {
        Ok(())
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "Stream-manager access required",
        ))
    }
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
fn camera_id(id: &str) -> ApiResult<String> {
    check_id(id)?;
    Ok(id.strip_prefix("transcoded-").unwrap_or(id).to_owned())
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn start(
    State(state): State<Arc<MediaState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    manager(&state, &headers).await?;
    let id = camera_id(&id)?;
    if id.starts_with("browser-") {
        return Err(error(
            StatusCode::CONFLICT,
            "A shared camera starts from its own device",
        ));
    }
    state.cameras.lock().unwrap().start(&id);
    Ok(axum::Json(serde_json::json!({"id": id, "running": true})))
}

#[expect(
    clippy::result_large_err,
    reason = "Axum HTTP helpers retain the explicit Response rejection API without boxing or changing endpoint behavior"
)]
async fn stop(
    State(state): State<Arc<MediaState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    manager(&state, &headers).await?;
    let id = camera_id(&id)?;
    state.cameras.lock().unwrap().stop(&id);
    if id.starts_with("browser-") {
        let removed = {
            let mut publishers = state.publishers.lock().await;
            publishers
                .iter()
                .position(|p| p.id == id)
                .map(|index| publishers.remove(index))
        };
        if let Some(publisher) = removed {
            publishing::close(&state, &publisher).await;
        }
    }
    // Refused from now on; end what is already flowing.
    for path in [id.clone(), format!("transcoded-{id}")] {
        kick(&state, &path).await;
    }
    Ok(axum::Json(serde_json::json!({"id": id, "running": false})))
}

/// Disconnects a path's publisher. Its sender's next attempt is refused.
async fn kick(state: &MediaState, path: &str) {
    let base = state.api_url.trim_end_matches('/');
    let Ok(response) = state
        .client
        .get(format!("{base}/v3/paths/get/{path}"))
        .basic_auth("groundstation", Some(&state.relay_password))
        .send()
        .await
    else {
        return;
    };
    let Ok(body) = response.json::<serde_json::Value>().await else {
        return;
    };
    let collection = match body["source"]["type"].as_str() {
        Some("rtspSession") => "rtspsessions",
        Some("rtspsSession") => "rtspssessions",
        Some("webRTCSession") => "webrtcsessions",
        Some("rtmpConn") => "rtmpconns",
        Some("rtmpsConn") => "rtmpsconns",
        Some("srtConn") => "srtconns",
        _ => return,
    };
    let Some(session) = body["source"]["id"].as_str().filter(|id| valid_id(id)) else {
        return;
    };
    let _ = state
        .client
        .post(format!("{base}/v3/{collection}/kick/{session}"))
        .basic_auth("groundstation", Some(&state.relay_password))
        .send()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn fixture(api_url: String) -> (Arc<MediaState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("gs-camera-control-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let users_path = dir.join("users.json");
        std::fs::write(&users_path, serde_json::to_vec(&serde_json::json!({"anonymous":{"view_data":true},"users":[
            {"username":"producer","roles":["stream_master"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}
        ]})).unwrap()).unwrap();
        let mut app = crate::state::tests::test_app_state().await;
        Arc::get_mut(&mut app).unwrap().auth = Arc::new(crate::auth::AuthManager::new(users_path));
        crate::ensure_auth_sessions_table(&app.auth_db)
            .await
            .unwrap();
        for name in ["producer", "viewer"] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,0,'[]',0,9999999999999)")
                .bind(crate::auth::session_row_key(&format!("test-{name}"))).bind(name).execute(&app.auth_db).await.unwrap();
        }
        let mut state = media_state(
            app,
            "secret".into(),
            Arc::new(crate::voice::VoiceHub::default()),
        );
        state.api_url = api_url;
        state.models = dir.join("models");
        state.recordings = dir.join("video");
        (Arc::new(state), dir)
    }

    fn hook(user: &str, password: &str, action: &str, path: &str) -> RelayRequest {
        RelayRequest {
            user: user.into(),
            password: password.into(),
            action: action.into(),
            path: path.into(),
        }
    }

    async fn call(
        app: &Router,
        uri: &str,
        user: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        let mut request = axum::http::Request::post(uri);
        if let Some(user) = user {
            request = request.header(header::AUTHORIZATION, format!("Bearer test-{user}"));
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = app.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn nothing_runs_at_boot_and_cameras_need_an_explicit_start() {
        let (state, dir) = fixture("http://127.0.0.1:9".into()).await;
        // A fresh station (also after a restart) has no camera running.
        assert!(state.cameras.lock().unwrap().running.is_empty());
        // Discovery: a sender probing and an FFmpeg publisher are both refused
        // and the camera is listed as stopped.
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "read", "pad")
        ));
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "publish", "pad")
        ));
        assert_eq!(
            state.cameras.lock().unwrap().idle(Instant::now()),
            vec![("pad".to_owned(), false)]
        );
        // Viewing is a groundstation read; it never starts the camera.
        assert!(relay_decision(
            &state,
            &hook("groundstation", "secret", "read", "pad")
        ));
        assert!(!state.cameras.lock().unwrap().is_running("pad"));
        // Wrong or missing credentials never list or allow anything.
        assert!(!relay_decision(
            &state,
            &hook("camera", "wrong", "publish", "ghost")
        ));
        assert!(!relay_decision(&state, &hook("", "", "publish", "ghost")));
        assert!(!relay_decision(
            &state,
            &hook("groundstation", "secret", "publish", "pad")
        ));
        assert!(!relay_decision(
            &state,
            &hook("groundstation", "secret", "metrics", "")
        ));
        assert_eq!(state.cameras.lock().unwrap().idle(Instant::now()).len(), 1);

        let app: Router = routes().with_state(state.clone());
        let (status, _) = call(&app, "/api/video/relay-auth", None,
            Some(serde_json::json!({"user":"camera","password":"secret","action":"publish","path":"pad","protocol":"rtsp"}))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Start/stop are stream-manager controls (anonymous viewers are refused).
        assert_eq!(
            call(&app, "/api/video/streams/pad/start", None, None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, "/api/video/streams/pad/start", Some("viewer"), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert!(!state.cameras.lock().unwrap().is_running("pad"));
        let (status, body) =
            call(&app, "/api/video/streams/pad/start", Some("producer"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"id":"pad","running":true})
        );
        let (status, _) = call(&app, "/api/video/relay-auth", None,
            Some(serde_json::json!({"user":"camera","password":"secret","action":"publish","path":"pad","protocol":"rtsp"}))).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(relay_decision(
            &state,
            &hook("camera", "secret", "publish", "transcoded-pad")
        ));
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "publish", "side")
        ));
        assert_eq!(
            call(
                &app,
                "/api/video/streams/browser-ab/start",
                Some("producer"),
                None
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(
                &app,
                "/api/video/streams/..%2Fx/start",
                Some("producer"),
                None
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            call(&app, "/api/video/streams/pad/stop", Some("viewer"), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let (status, body) = call(
            &app,
            "/api/video/streams/transcoded-pad/stop",
            Some("producer"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["running"],
            false
        );
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "publish", "pad")
        ));
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "publish", "transcoded-pad")
        ));

        // A restart builds a new media state: every camera is stopped again.
        state.cameras.lock().unwrap().start("pad");
        let (restarted, restarted_dir) = fixture("http://127.0.0.1:9".into()).await;
        assert!(!relay_decision(
            &restarted,
            &hook("camera", "secret", "publish", "pad")
        ));
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(restarted_dir).unwrap();
    }

    #[tokio::test]
    async fn an_empty_relay_password_fails_closed() {
        let (state, dir) = fixture("http://127.0.0.1:9".into()).await;
        let open = media_state(
            state.app.clone(),
            String::new(),
            Arc::new(crate::voice::VoiceHub::default()),
        );
        open.cameras.lock().unwrap().start("pad");
        assert!(!relay_decision(
            &open,
            &hook("camera", "", "publish", "pad")
        ));
        assert!(!relay_decision(
            &open,
            &hook("groundstation", "", "api", "")
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stopping_disconnects_the_publisher_and_listing_shows_state() {
        let kicked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let relay = Router::new()
            .route("/v3/paths/list", get(|| async {
                axum::Json(serde_json::json!({"items":[{"name":"pad","ready":true}]}))
            }))
            .route("/v3/paths/get/{name}", get(|Path(name): Path<String>| async move {
                if name == "pad" {
                    axum::Json(serde_json::json!({"name":"pad","ready":true,"source":{"type":"rtspSession","id":"0a1b-2c"}})).into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }))
            .route("/v3/rtspsessions/kick/{id}", post({
                let kicked = kicked.clone();
                move |Path(id): Path<String>| {
                    let kicked = kicked.clone();
                    async move { kicked.lock().unwrap().push(id); StatusCode::OK }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await.unwrap() });
        let (state, dir) = fixture(format!("http://{address}")).await;
        state.cameras.lock().unwrap().start("pad");
        state.cameras.lock().unwrap().start("side");
        assert!(!relay_decision(
            &state,
            &hook("camera", "secret", "read", "aft")
        ));
        let streams = fetch_streams(&state).await.unwrap().0;
        let summary: Vec<_> = streams
            .iter()
            .map(|s| (s.id.as_str(), s.live, s.running))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("pad", true, true),
                ("aft", false, false),
                ("side", false, true)
            ]
        );
        let app: Router = routes().with_state(state.clone());
        let (status, body) =
            call(&app, "/api/video/streams/pad/stop", Some("producer"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(*kicked.lock().unwrap(), vec!["0a1b-2c".to_owned()]);
        let streams = fetch_streams(&state).await.unwrap().0;
        assert!(streams.iter().any(|s| s.id == "pad" && !s.running));
        relay_task.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
