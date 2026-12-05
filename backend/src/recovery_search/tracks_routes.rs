//! Track uploads, status/export, persistence and routes.

use super::*;

pub(crate) fn upload(
    state: &AppState,
    principal: &AuthPrincipal,
    body: &[u8],
    now: Instant,
    now_ms: i64,
) -> Result<Value, Refusal> {
    let username = signed_in(principal).ok_or_else(|| {
        refusal(
            StatusCode::FORBIDDEN,
            "sign_in",
            "Sign in to share a search track.",
        )
    })?;
    let batch: TrackBatch = serde_json::from_slice(body).map_err(|e| {
        refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            format!("Invalid track batch: {e}"),
        )
    })?;
    if batch.v != 1 {
        return Err(refusal(
            StatusCode::BAD_REQUEST,
            "invalid",
            "Unsupported track batch version.",
        ));
    }
    if batch.points.len() > MAX_BATCH_POINTS {
        return Err(refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "batch_too_large",
            format!("At most {MAX_BATCH_POINTS} points per batch."),
        ));
    }
    let key = key_of(&username, &batch.device_id);
    let mut inner = state.recovery_search.inner.lock().unwrap();
    let session = &mut inner.session;
    if !Store::accepting(session, now_ms) {
        return Err(refusal(
            StatusCode::CONFLICT,
            "search_off",
            "Recovery search is off: the track was not accepted.",
        ));
    }
    if session.session_id.as_deref() != Some(batch.session_id.as_str()) {
        return Err(refusal(
            StatusCode::CONFLICT,
            "session_mismatch",
            "This track belongs to another search session.",
        ));
    }
    let stopped_ms = session.stopped_ms.filter(|_| !session.active);
    let total: usize = session.searchers.values().map(|s| s.points.len()).sum();
    let Some(searcher) = session.searchers.get_mut(&key) else {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "not_opted_in",
            "This device has not opted in to share its track.",
        ));
    };
    // After a stop the last opt-in id stays valid for the late-upload grace.
    let id_ok = searcher.opt_in_id.as_deref() == Some(batch.opt_in_id.as_str())
        && (searcher.sharing || stopped_ms.is_some());
    if !id_ok {
        return Err(refusal(
            StatusCode::FORBIDDEN,
            "not_opted_in",
            "This device has not opted in to share its track.",
        ));
    }
    while searcher
        .recent
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) > RATE_WINDOW)
    {
        searcher.recent.pop_front();
    }
    if searcher.recent.len() >= RATE_MAX {
        return Err(refusal(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("At most {RATE_MAX} batches per minute."),
        ));
    }
    searcher.recent.push_back(now);
    let earliest = searcher.opted_in_ms.unwrap_or(i64::MAX) - CLOCK_SKEW_MS;
    let latest = stopped_ms.map_or(now_ms, |s| s.min(now_ms)) + CLOCK_SKEW_MS;
    let room = MAX_POINTS_TOTAL.saturating_sub(total);
    let counts = insert_points(
        searcher,
        &mut session.rev,
        batch.points,
        earliest..=latest,
        room,
        false,
    );
    let (accepted, duplicates, rejected, full) = counts;
    searcher.last_upload_ms = Some(now_ms);
    let reply = json!({
        "accepted": accepted,
        "duplicates": duplicates,
        "rejected": rejected,
        "full": full,
        "stored_points": searcher.points.len(),
        "max_seq": searcher.points.keys().next_back().copied(),
    });
    if accepted > 0 {
        Store::bump(&mut inner);
    }
    Ok(reply)
}
/// Stores the valid new fixes of a batch (one per sequence number, inside
/// `window`, within the limits). Each stored fix takes the next change
/// number. Returns (accepted, duplicates, rejected, full).
pub(super) fn insert_points(
    searcher: &mut Searcher,
    rev: &mut u64,
    points: Vec<TrackPoint>,
    window: std::ops::RangeInclusive<i64>,
    mut room: usize,
    peer: bool,
) -> (usize, usize, usize, bool) {
    let (mut accepted, mut duplicates, mut rejected, mut full) = (0usize, 0usize, 0usize, false);
    let floor = searcher.cleared_before_ms;
    for p in points {
        if searcher.points.contains_key(&p.seq) {
            duplicates += 1;
            continue;
        }
        let valid = p.lat.is_finite()
            && p.lon.is_finite()
            && p.lat.abs() <= 90.0
            && p.lon.abs() <= 180.0
            && !(p.lat == 0.0 && p.lon == 0.0)
            && p.acc_m
                .is_none_or(|a| a.is_finite() && (0.0..=MAX_ACCURACY_M).contains(&a))
            && window.contains(&p.t_ms)
            && floor.is_none_or(|f| p.t_ms > f);
        if !valid {
            rejected += 1;
            continue;
        }
        if searcher.points.len() >= MAX_POINTS_PER_DEVICE || room == 0 {
            full = true;
            rejected += 1;
            continue;
        }
        *rev += 1;
        searcher.points.insert(
            p.seq,
            Point {
                t_ms: p.t_ms,
                lat: p.lat,
                lon: p.lon,
                acc_m: p.acc_m.map(|a| a as f32),
                rev: *rev,
                peer,
            },
        );
        room -= 1;
        accepted += 1;
    }
    (accepted, duplicates, rejected, full)
}
/// The caller's own device state (`?device_id=`), so a reloaded client can
/// resume sharing without asking again.
pub(super) fn you(state: &AppState, principal: &AuthPrincipal, device_id: Option<&str>) -> Value {
    let (Some(user), Some(device_id)) = (
        signed_in(principal),
        device_id.filter(|d| valid_device_id(d)),
    ) else {
        return Value::Null;
    };
    let inner = state.recovery_search.inner.lock().unwrap();
    let searcher = inner.session.searchers.get(&key_of(&user, device_id));
    json!({
        "device_id": device_id,
        "id": public_id(&key_of(&user, device_id)),
        "sharing": searcher.is_some_and(|s| s.sharing && inner.session.active),
        "opt_in_id": searcher.filter(|s| s.sharing || !inner.session.active).and_then(|s| s.opt_in_id.clone()),
        "points": searcher.map_or(0, |s| s.points.len()),
        "max_seq": searcher.and_then(|s| s.points.keys().next_back().copied()),
    })
}
pub(crate) fn status(
    state: &AppState,
    principal: &AuthPrincipal,
    device_id: Option<&str>,
) -> Value {
    let mut body = state.recovery_search.status_body(now_ms());
    body["you"] = you(state, principal, device_id);
    let own = signed_in(principal).map(|u| clear::user_id(&u.to_lowercase()));
    body["own_user_id"] = own.into();
    body["can_clear_own"] = clear::has_own_area(
        principal,
        &state.recovery_search.inner.lock().unwrap().session,
    )
    .into();
    body["can_clear_all"] = clear::may_clear(principal, &clear::Scope::All).into();
    body["primary_link"] = peer_sync::link_status(&state.recovery_search.inner.lock().unwrap());
    body
}
/// The session for a replay bundle: tracks trimmed to `[from_ms, to_ms]`
/// (when given). None when nothing was recorded in that window.
pub(crate) fn export(state: &AppState, from_ms: Option<i64>, to_ms: Option<i64>) -> Option<Value> {
    let mut session = state.recovery_search.inner.lock().unwrap().session.clone();
    session.session_id.as_ref()?;
    for s in session.searchers.values_mut() {
        s.points.retain(|_, p| {
            from_ms.is_none_or(|f| p.t_ms >= f) && to_ms.is_none_or(|t| p.t_ms <= t)
        });
        s.opt_in_id = None;
    }
    session.searchers.retain(|_, s| !s.points.is_empty());
    if session.searchers.is_empty() {
        return None;
    }
    let mut body = build_status(
        &session,
        session.stopped_ms.or(session.started_ms).unwrap_or(0),
    );
    body["accepting_uploads"] = false.into();
    body["late_upload_until_ms"] = Value::Null;
    body["window"] = json!({"from_ms": from_ms, "to_ms": to_ms});
    body["searched_area"] = build_searched_area(&session);
    Some(body)
}
// ---------------------------------------------------------------------------
// Persistence

pub(super) fn save(inner: &mut Inner) -> std::io::Result<()> {
    use std::io::Write;
    let Some(dir) = inner.data_dir.clone() else {
        return Ok(());
    };
    let path = dir.join(FILE);
    if inner.session.session_id.is_none() && inner.session.target.is_none() {
        let _ = std::fs::remove_file(&path);
        inner.saved_revision = inner.revision;
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;
    let tmp = path.with_extension("pending");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(&inner.session).unwrap_or_default())?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    inner.saved_revision = inner.revision;
    Ok(())
}
pub(super) fn save_now(state: &AppState) {
    let mut inner = state.recovery_search.inner.lock().unwrap();
    if let Err(error) = save(&mut inner) {
        log::warn!("Recovery search state was not saved: {error}");
    }
}
pub(super) fn read(dir: &Path) -> Session {
    match std::fs::read(dir.join(FILE)) {
        Ok(bytes) => serde_json::from_slice::<Session>(&bytes).unwrap_or_else(|_| {
            log::warn!("Ignoring unreadable {FILE}.");
            Session::default()
        }),
        Err(_) => Session::default(),
    }
}
pub(crate) fn load(state: &AppState, dir: PathBuf) {
    let mut session = read(&dir);
    // A file from before change numbers: number everything once.
    let mut rev = session.rev;
    for s in session.searchers.values_mut() {
        if s.meta_rev == 0 {
            rev += 1;
            s.meta_rev = rev;
        }
        for p in s.points.values_mut().filter(|p| p.rev == 0) {
            rev += 1;
            p.rev = rev;
        }
    }
    session.rev = rev;
    let mut inner = state.recovery_search.inner.lock().unwrap();
    inner.session = session;
    inner.data_dir = Some(dir);
    Store::bump(&mut inner);
    inner.saved_revision = inner.revision;
}
/// Pushes the searched area over `/ws` as soon as anything changes: a fix,
/// an opt-in, a clear made here, or what arrived from the paired station.
/// Coalesced to at most one sample per `PUSH_MIN_MS`; the hub sends a frame
/// only when the document differs.
pub(crate) fn spawn_push(state: Arc<AppState>) {
    const PUSH_MIN_MS: u64 = 100;
    let changed = state.recovery_search.changed();
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        loop {
            tokio::select! {
                _ = changed.notified() => {}
                _ = shutdown.recv() => break,
            }
            state
                .resource_push
                .publish_now(&state, SEARCHED_AREA_PATH)
                .await;
            tokio::time::sleep(Duration::from_millis(PUSH_MIN_MS)).await;
        }
    });
}
/// Saves uploaded fixes every few seconds (start, stop and settings save at once).
pub(crate) fn spawn_tick(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = shutdown.recv() => {
                    save_if_dirty(&state);
                    break;
                }
            }
            save_if_dirty(&state);
        }
    });
}
pub(super) fn save_if_dirty(state: &AppState) {
    let mut inner = state.recovery_search.inner.lock().unwrap();
    if inner.revision != inner.saved_revision
        && let Err(error) = save(&mut inner)
    {
        log::warn!("Recovery search state was not saved: {error}");
    }
}
// ---------------------------------------------------------------------------
// Routes

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/recovery_search", get(get_status))
        .route("/api/recovery_search/export", get(get_export))
        .route(SEARCHED_AREA_PATH, get(get_searched_area))
        .route("/api/recovery_search/start", post(post_start))
        .route("/api/recovery_search/stop", post(post_stop))
        .route("/api/recovery_search/settings", put(put_settings))
        .route("/api/recovery_search/opt_in", post(post_opt_in))
        .route("/api/recovery_search/track", post(post_track))
        .route("/api/recovery_search/tracks", delete(delete_tracks))
}
pub(super) fn no_store(body: Value) -> Response {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}
pub(super) fn error_response((status, code, text): Refusal) -> Response {
    (status, Json(json!({"error": text, "code": code}))).into_response()
}
#[derive(Debug, Default, Deserialize)]
pub(super) struct StatusQuery {
    pub(super) device_id: Option<String>,
}
#[derive(Debug, Default, Deserialize)]
pub(super) struct ExportQuery {
    pub(super) from_ms: Option<i64>,
    pub(super) to_ms: Option<i64>,
}
pub(super) async fn principal_of(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<AuthPrincipal, Response> {
    crate::web::authorize_headers(state, headers, Permission::ViewData).await
}
pub(super) async fn get_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<StatusQuery>,
) -> Response {
    let principal = match principal_of(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let task_state = state.clone();
    match tokio::task::spawn_blocking(move || {
        status(&task_state, &principal, query.device_id.as_deref())
    })
    .await
    {
        Ok(body) => no_store(body),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
pub(super) async fn get_export(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Response {
    if let Err(response) = principal_of(&state, &headers).await {
        return response;
    }
    match export(&state, query.from_ms, query.to_ms) {
        Some(body) => no_store(body),
        None => error_response(refusal(
            StatusCode::NOT_FOUND,
            "no_tracks",
            "No search tracks in that window.",
        )),
    }
}
/// Every mutating route answers with the fresh status document.
pub(super) async fn mutate(
    state: Arc<AppState>,
    headers: HeaderMap,
    op: impl FnOnce(&AppState, &AuthPrincipal) -> Result<Option<Value>, Refusal> + Send + 'static,
) -> Response {
    let principal = match principal_of(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    match op(&state, &principal) {
        Ok(Some(reply)) => no_store(reply),
        Ok(None) => {
            let task_state = state.clone();
            match tokio::task::spawn_blocking(move || status(&task_state, &principal, None)).await {
                Ok(body) => no_store(body),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
        Err(refused) => error_response(refused),
    }
}
pub(super) async fn post_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, move |s, p| {
        start(s, p, &body, now_ms()).map(|_| None)
    })
    .await
}
pub(super) async fn post_stop(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    mutate(state, headers, move |s, p| {
        stop(s, p, now_ms()).map(|_| None)
    })
    .await
}
pub(super) async fn put_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, move |s, p| {
        update_settings(s, p, &body, now_ms()).map(|_| None)
    })
    .await
}
pub(super) async fn post_opt_in(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, move |s, p| {
        opt_in(s, p, &body, now_ms()).map(Some)
    })
    .await
}
pub(super) async fn post_track(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mutate(state, headers, move |s, p| {
        upload(s, p, &body, Instant::now(), now_ms()).map(Some)
    })
    .await
}
pub(super) async fn delete_tracks(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<clear::ClearQuery>,
) -> Response {
    mutate(state, headers, move |s, p| {
        clear::clear_tracks(s, p, query.user.as_deref(), now_ms()).map(|_| None)
    })
    .await
}
