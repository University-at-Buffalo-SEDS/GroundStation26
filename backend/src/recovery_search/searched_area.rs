//! The shared searched-area layer (docs/backend/recovery-search.md,
//! "Searched area").
//!
//! Every searcher's track, buffered by that device's own sweep width, unioned
//! per user: one colour per user, so the map shows who searched where and
//! nobody searches the same ground twice. The document is the same for every
//! reader (`GET /api/recovery_search/searched_area`, also pushed over `/ws`),
//! is cached per change and names users, never device ids. Display only:
//! nothing on the station reads it to decide anything.
use super::*;

pub const AREA_FORMAT: &str = "gs26.searched_area";
/// The stable map overlay id (the map's "Searched area" layer).
pub const OVERLAY_ID: &str = "searched_area";
pub const SEARCHED_AREA_PATH: &str = "/api/recovery_search/searched_area";

/// The searched-area document of a session.
pub(super) fn build_searched_area(session: &Session) -> Value {
    // Group devices by user (case-insensitive), keeping a stable order.
    let mut users: BTreeMap<String, Vec<&Searcher>> = BTreeMap::new();
    for s in session.searchers.values() {
        users.entry(s.username.to_lowercase()).or_default().push(s);
    }
    let mut legend = Vec::new();
    let mut areas = Vec::new();
    for (lower, devices) in &users {
        let id = public_id(&format!("user:{lower}"));
        let username = devices[0].username.clone();
        let color = COLORS[devices[0].color % COLORS.len()];
        let mut tracks = Vec::new();
        let mut widths = Vec::new();
        let (mut first, mut last, mut points) = (None::<i64>, None::<i64>, 0usize);
        for s in devices {
            let pts = s.ordered();
            points += pts.len();
            if let (Some(a), Some(b)) = (pts.first(), pts.last()) {
                first = Some(first.map_or(a.t_ms, |f| f.min(a.t_ms)));
                last = Some(last.map_or(b.t_ms, |l| l.max(b.t_ms)));
            }
            tracks.push(
                pts.iter()
                    .map(|p| coverage::Fix {
                        lat: p.lat,
                        lon: p.lon,
                        t_ms: p.t_ms,
                    })
                    .collect::<Vec<_>>(),
            );
            widths.push(s.width(&session.settings));
        }
        let (polygons, area_m2) = coverage::swept(&tracks, &widths);
        let label = format!("Searched by {username}");
        for (i, polygon) in polygons.iter().enumerate() {
            // Only the largest piece carries the label (the map declutters
            // labels; one per user is enough).
            areas.push(json!({
                "id": format!("{OVERLAY_ID}:{id}:{i}"), "kind": OVERLAY_ID,
                "label": if i == 0 { label.as_str() } else { "" },
                "color": color, "user": id, "last_ms": last, "polygon": polygon,
            }));
        }
        let mut swaths: Vec<f64> = widths.clone();
        swaths.sort_by(f64::total_cmp);
        swaths.dedup();
        legend.push(json!({
            "id": id, "username": username, "label": label, "color": color,
            "devices": devices.len(),
            "sharing": session.active && devices.iter().any(|s| s.sharing),
            "points": points, "area_m2": area_m2, "swath_width_m": swaths,
            "first_ms": first, "last_ms": last,
        }));
    }
    json!({
        "format": AREA_FORMAT,
        "version": 1,
        "session_id": session.session_id,
        "active": session.active,
        "cleared_ms": session.cleared_ms,
        "cleared_by": session.cleared_by,
        "users": legend,
        "overlay": {
            "id": OVERLAY_ID,
            "kind": OVERLAY_ID,
            "label": "Searched area",
            "predicted": false,
            "tracks": [],
            "markers": [],
            "areas": areas,
        },
    })
}

impl Store {
    /// The searched-area document, cached per revision.
    pub(crate) fn searched_area(&self) -> Value {
        let (revision, session) = {
            let inner = self.inner.lock().unwrap();
            if let Some(cached) = self.area_cache.lock().unwrap().as_ref()
                && cached.revision == inner.revision
            {
                return cached.body.clone();
            }
            (inner.revision, inner.session.clone())
        };
        let body = build_searched_area(&session);
        let mut cache = self.area_cache.lock().unwrap();
        if cache.as_ref().is_none_or(|c| c.revision <= revision) {
            *cache = Some(Cached {
                revision,
                body: body.clone(),
            });
        }
        body
    }
}

/// `GET /api/recovery_search/searched_area` (view permission).
pub(super) async fn get_searched_area(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = principal_of(&state, &headers).await {
        return response;
    }
    let store = state.recovery_search.clone();
    match tokio::task::spawn_blocking(move || store.searched_area()).await {
        Ok(body) => no_store(body),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The pushed copy (`resource_push::registry`).
pub(crate) async fn pushed_searched_area(state: Arc<AppState>) -> Value {
    let store = state.recovery_search.clone();
    tokio::task::spawn_blocking(move || store.searched_area())
        .await
        .unwrap_or(Value::Null)
}
