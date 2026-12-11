//! Cache policy for the web dashboard the station serves
//! (`frontend/dist/public`; docs/frontend/api.md "Web bundle caching").
//!
//! The app document (`index.html` on `/`, `/dashboard` and every SPA route)
//! is `no-cache`: the browser checks it on every load, so a new frontend
//! build is picked up on the next load or Reload instead of an old document
//! that names the previous build's scripts. The build's own files under
//! `/assets/` carry their content hash in the name (`-dxh<hash>`), never
//! change, and are `immutable` for a year. Anything that already sets
//! `Cache-Control` (tiles, reports, the API) keeps its own.
use axum::{
    extract::Request,
    http::{HeaderValue, header},
    middleware::Next,
    response::Response,
};

pub const DOCUMENT: &str = "no-cache";
pub const HASHED_ASSET: &str = "public, max-age=31536000, immutable";

/// The policy for a response to `path` of type `content_type`, if any.
pub fn policy(path: &str, content_type: &str) -> Option<&'static str> {
    if path.starts_with("/api/") {
        return None;
    }
    if content_type.starts_with("text/html") {
        return Some(DOCUMENT);
    }
    let name = path.strip_prefix("/assets/")?.rsplit('/').next()?;
    name.contains("-dxh").then_some(HASHED_ASSET)
}

pub async fn headers(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    if response.headers().contains_key(header::CACHE_CONTROL) {
        return response;
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Some(value) = policy(&path, content_type) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_document_is_revalidated_and_hashed_build_files_are_immutable() {
        for path in [
            "/",
            "/dashboard",
            "/connect",
            "/version",
            "/unknown-spa-route",
        ] {
            assert_eq!(policy(path, "text/html"), Some(DOCUMENT), "{path}");
        }
        assert_eq!(
            policy(
                "/assets/groundstation_frontend_bg-dxh46d828dc73adb36.wasm",
                "application/wasm"
            ),
            Some(HASHED_ASSET)
        );
        assert_eq!(
            policy(
                "/assets/groundstation_frontend-dxhc81291e265d0add9.js",
                "text/javascript"
            ),
            Some(HASHED_ASSET)
        );
        assert_eq!(
            policy("/assets/three/buildings.js", "text/javascript"),
            None,
            "unhashed"
        );
        assert_eq!(
            policy("/api/layout", "text/html"),
            None,
            "the API sets its own"
        );
        assert_eq!(policy("/favicon.ico", "image/x-icon"), None);
    }
}
