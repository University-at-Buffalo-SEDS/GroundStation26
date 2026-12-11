//! Versions of the definitions the dashboard draws from (docs/live-diagrams.md,
//! "Changes on the station"). `GET /api/definitions/version` (ViewData)
//! answers `{"layout": "<hex>", "diagrams": "<hex>"}`: a hash of what
//! `GET /api/layout` and `GET /api/diagrams` would serve now. The dashboard
//! polls it and fetches a definition again only when its version changed, so
//! an edited diagram file, a changed regulator set pressure (Settings) or a
//! new layout reaches an open dashboard without a reload, while an unchanged
//! station costs one small request.
use crate::auth::Permission;
use crate::state::AppState;
use crate::web::authorize_headers;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use std::sync::Arc;

pub const PATH: &str = "/api/definitions/version";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, get(get_version))
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Versions {
    pub layout: String,
    pub diagrams: String,
}

/// FNV-1a 64 of the bytes as 16 hex digits: stable across processes and builds.
pub fn version_of(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn version_of_json<T: Serialize>(value: &T) -> String {
    version_of(&serde_json::to_vec(value).unwrap_or_default())
}

/// The versions of the layout and diagrams the station serves now. The
/// layout is hashed before the per-account action filter: an edit changes it
/// for everyone; an account's own view changes only with its sign-in.
pub fn current() -> Versions {
    let layout = match crate::layout::load_layout() {
        Ok(layout) => version_of_json(&layout),
        Err(err) => version_of(format!("error:{err}").as_bytes()),
    };
    let diagrams = version_of_json(&crate::diagrams::load(&crate::diagrams::diagrams_dir()));
    Versions { layout, diagrams }
}

async fn get_version(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    match tokio::task::spawn_blocking(current).await {
        Ok(versions) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(versions),
        )
            .into_response(),
        Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_a_stable_content_hash() {
        assert_eq!(version_of(b""), "cbf29ce484222325");
        assert_eq!(version_of(b"a"), "af63dc4c8601ec8c");
        assert_eq!(version_of(b"diagram"), version_of(b"diagram"));
        assert_ne!(version_of(b"diagram A"), version_of(b"diagram B"));
    }

    #[test]
    fn an_edited_diagram_file_changes_the_diagrams_version() {
        let dir = std::env::temp_dir().join(format!("gs26-definitions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |title: &str| {
            serde_json::json!({
                "schema": 1, "id": "flight", "title": title, "view_box": [0, 0, 100, 100],
                "nodes": [], "edges": []
            })
            .to_string()
        };
        std::fs::write(dir.join("flight.json"), file("Layout A")).unwrap();
        let a = version_of_json(&crate::diagrams::load(&dir));
        let unchanged = version_of_json(&crate::diagrams::load(&dir));
        std::fs::write(dir.join("flight.json"), file("Layout B")).unwrap();
        let b = version_of_json(&crate::diagrams::load(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(a, unchanged, "unchanged");
        assert_ne!(a, b, "edited");
    }
}
