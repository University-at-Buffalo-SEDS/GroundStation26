//! Publishing, report/override handling, persistence and HTTP routes.

use super::*;

pub(super) fn publish(state: &AppState, status: Status, active_changed: bool) {
    let changed = state.proximity.tx.send_if_modified(|current| {
        if same_shape(current, &status) {
            return false;
        }
        *current = status.clone();
        true
    });
    if changed {
        let _ = state
            .db_queue_tx
            .try_send(crate::telemetry_db::DbQueueItem::Write(status_row(&status)));
    }
    if changed || active_changed {
        state.broadcast_action_policy_snapshot();
    }
}
/// The recorded row: the lock state and the counts, no names.
pub(crate) fn status_row(status: &Status) -> crate::telemetry_db::DbWrite {
    crate::telemetry_db::DbWrite::Telemetry {
        timestamp_ms: now_ms(),
        source_timestamp_ms: None,
        data_type: "GS_PROXIMITY_LOCK".into(),
        sender_id: "GS".into(),
        values_json: None,
        payload_json: json!({
            "enabled": status.settings.enabled,
            "active": status.active,
            "condition": status.condition,
            "overridden": status.override_view.is_some(),
            "radius_m": status.settings.radius_m,
            "stale_policy": status.settings.stale_policy,
            "reporting": status.counts.reporting,
            "in_range": status.counts.in_range,
            "unknown": status.counts.unknown,
            "opted_out": status.counts.opted_out,
        })
        .to_string(),
    }
}
pub(super) fn refusal_body(status: StatusCode, text: impl Into<String>) -> (StatusCode, String) {
    (status, text.into())
}
pub(super) fn error_response((status, text): (StatusCode, String)) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}
pub(crate) fn update_settings(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
) -> Result<Status, (StatusCode, String)> {
    if principal.anonymous || !principal.is_admin() {
        return Err(refusal_body(
            StatusCode::FORBIDDEN,
            "Only an administrator may change the proximity lock.",
        ));
    }
    let update: SettingsUpdate = serde_json::from_slice(body).map_err(|e| {
        refusal_body(
            StatusCode::BAD_REQUEST,
            format!("Invalid proximity lock settings: {e}"),
        )
    })?;
    let actor = principal.username.clone().unwrap_or_default();
    {
        let mut inner = state.proximity.inner.lock().unwrap();
        let current = inner.settings.clone();
        let next = update.apply(current.clone());
        next.validate()
            .map_err(|e| refusal_body(StatusCode::BAD_REQUEST, e))?;
        let changes = current.diff(&next);
        if changes.is_empty() {
            drop(inner);
            return Ok(status(state));
        }
        let enabled = next.enabled;
        inner.settings = next;
        if let Err(error) = save(&inner) {
            inner.settings = current;
            return Err(refusal_body(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Proximity lock settings were not saved: {error}"),
            ));
        }
        if !enabled {
            inner.devices.clear();
            inner.override_ = None;
            inner.ignored.clear();
        }
        let text = format!(
            "Proximity lock settings changed by {actor}: {}.",
            changes.join(", ")
        );
        let event = Tracker::record(&mut inner, AuditKind::Settings, text);
        drop(inner);
        log::info!("{}", event.text);
        crate::web::persist_message_db_only(state, event.text.clone());
        crate::web::emit_notification_warning(state, event.text);
    }
    refresh(state);
    state.broadcast_action_policy_snapshot();
    Ok(status(state))
}
// ---------------------------------------------------------------------------
// Persistence

pub(super) fn read(dir: &Path) -> Settings {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Settings>(&bytes)
            .ok()
            .filter(|s| s.validate().is_ok())
            .unwrap_or_else(|| {
                log::warn!(
                    "Ignoring unreadable {}; the proximity lock is off.",
                    path.display()
                );
                Settings::default()
            }),
        Err(_) => Settings::default(),
    }
}
pub(super) fn save(inner: &Inner) -> std::io::Result<()> {
    use std::io::Write;
    let Some(dir) = &inner.data_dir else {
        return Ok(());
    };
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE);
    let tmp = path.with_extension("pending");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(&inner.settings).unwrap_or_default())?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)
}
pub(crate) fn load(state: &AppState, dir: PathBuf) {
    let settings = read(&dir);
    let mut inner = state.proximity.inner.lock().unwrap();
    inner.settings = settings;
    inner.data_dir = Some(dir);
}
/// Re-evaluates every second: staleness, override expiry, publication.
pub(crate) fn spawn_tick(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    refresh(&state);
                    apply_auto_pause(&state, Instant::now());
                }
                _ = shutdown.recv() => break,
            }
        }
    });
}
// ---------------------------------------------------------------------------
// Routes

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/proximity", get(get_status))
        .route("/api/proximity/audit", get(get_audit))
        .route("/api/proximity/settings", put(put_settings))
        .route("/api/proximity/report", post(post_report))
        .route("/api/proximity/override", post(post_override))
        .route("/api/proximity/override/end", post(post_end_override))
        .route("/api/proximity/dismiss", post(post_dismiss))
        .route("/api/proximity/ignore", post(post_ignore))
        .route("/api/proximity/ignore/end", post(post_end_ignore))
}
pub(super) fn reply(result: Result<Status, (StatusCode, String)>) -> Response {
    match result {
        Ok(status) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(status),
        )
            .into_response(),
        Err(error) => error_response(error),
    }
}
pub(super) async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    reply(Ok(status(&state)))
}
pub(super) async fn get_audit(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(state.proximity.audit()),
    )
        .into_response()
}
pub(super) async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(update_settings(&state, &principal, &body))
}
pub(super) async fn post_report(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    let now = Instant::now();
    let result = accept_report(&state, &principal, &body, now);
    if result.is_ok() {
        apply_auto_pause(&state, now);
    }
    reply(result)
}
pub(super) async fn post_override(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(start_override(&state, &principal, &body, Instant::now()))
}
pub(super) async fn post_end_override(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(end_override(&state, &principal))
}
pub(super) async fn post_dismiss(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(dismiss(&state, &principal, &body))
}
pub(super) async fn post_ignore(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(start_ignore(&state, &principal, &body, Instant::now()))
}
pub(super) async fn post_end_ignore(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    reply(end_ignore(&state, &principal, &body))
}
