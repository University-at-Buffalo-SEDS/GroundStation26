//! `GET /api/station/site`: where this station is, for clients that place a
//! launch there (FlightForge's "use the ground station's location").
//!
//! The station's own live GPS fix while it is fresh, else the configured FC
//! launch site (an administrator's setting, docs/integrated-ground-test.md
//! section 7.4; never the FC's compiled default). With neither, 404 with the
//! reason. Read-only: viewing permission; it changes nothing and sends
//! nothing.
use crate::antenna::{AltitudeReference, Fix};
use crate::auth::Permission;
use crate::launch_site::Site;
use crate::state::AppState;
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::Arc;

pub const PATH: &str = "/api/station/site";
pub const NONE_REASON: &str =
    "The station has no GPS fix and no launch site is configured (Settings › Positions).";

/// The answer from the station's own fix and the configured launch site, at
/// station network time `now_ms`: `Ok(site)` or `Err(reason)`.
pub(crate) fn site(
    local: Option<&Fix>,
    configured: Option<Site>,
    now_ms: i64,
) -> Result<Value, &'static str> {
    if let Some(f) = local.filter(|f| !f.stale && !f.manual) {
        // Only an altitude above mean sea level is a ground altitude.
        let altitude = matches!(f.altitude_reference, AltitudeReference::MeanSeaLevel)
            .then_some(f.altitude_m)
            .flatten();
        return Ok(json!({
            "lat": f.latitude,
            "lon": f.longitude,
            "altitude_m": altitude,
            "source": "gps",
            "time_ms": now_ms - f.age_ms.min(i64::MAX as u64) as i64,
        }));
    }
    match configured {
        Some(s) => Ok(json!({
            "lat": s.lat_deg,
            "lon": s.lon_deg,
            "altitude_m": s.alt_msl_m,
            "source": "configured",
            // A setting has no fix time: the time it was read.
            "time_ms": now_ms,
        })),
        None => Err(NONE_REASON),
    }
}

pub(crate) async fn get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let local = crate::antenna::local_fix();
    let answer = site(local.as_ref(), crate::launch_site::configured(&state), now);
    let no_store = [(axum::http::header::CACHE_CONTROL, "no-store")];
    match answer {
        Ok(site) => (no_store, Json(site)).into_response(),
        Err(reason) => (
            StatusCode::NOT_FOUND,
            no_store,
            Json(json!({"site": null, "reason": reason})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const NOW: i64 = 1_797_638_400_000;

    pub(crate) fn fix(stale: bool, manual: bool, reference: AltitudeReference) -> Fix {
        Fix {
            latitude: 31.7549,
            longitude: -102.0418,
            altitude_m: Some(887.4),
            altitude_reference: reference,
            accuracy_m: Some(2.5),
            geoid_separation_m: None,
            age_ms: 900,
            stale,
            source: "GroundStation GPS".into(),
            manual,
        }
    }

    const CONFIGURED: Site = Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    };

    #[test]
    fn a_fresh_gps_fix_wins_with_its_time() {
        let f = fix(false, false, AltitudeReference::MeanSeaLevel);
        let s = site(Some(&f), Some(CONFIGURED), NOW).unwrap();
        assert_eq!(
            s,
            json!({"lat": 31.7549, "lon": -102.0418, "altitude_m": 887.4, "source": "gps", "time_ms": NOW - 900})
        );
        // An altitude above the ellipsoid is no ground altitude.
        let f = fix(false, false, AltitudeReference::Ellipsoid);
        assert!(site(Some(&f), None, NOW).unwrap()["altitude_m"].is_null());
    }

    #[test]
    fn a_stale_or_saved_fix_gives_way_to_the_configured_site() {
        for f in [
            fix(true, false, AltitudeReference::MeanSeaLevel),
            fix(false, true, AltitudeReference::MeanSeaLevel),
        ] {
            let s = site(Some(&f), Some(CONFIGURED), NOW).unwrap();
            assert_eq!(
                s,
                json!({"lat": 31.758, "lon": -102.046, "altitude_m": 890.0, "source": "configured", "time_ms": NOW})
            );
        }
        assert_eq!(
            site(None, Some(CONFIGURED), NOW).unwrap()["source"],
            "configured"
        );
    }

    #[test]
    fn with_neither_there_is_a_reason() {
        let f = fix(true, false, AltitudeReference::MeanSeaLevel);
        assert_eq!(site(Some(&f), None, NOW), Err(NONE_REASON));
        assert_eq!(site(None, None, NOW), Err(NONE_REASON));
    }

    async fn station() -> (crate::recording_export::tests::TestDirectory, Arc<AppState>) {
        let root = crate::recording_export::tests::TestDirectory::new();
        let state = crate::recording_export::tests::export_state(&root.0, false).await;
        std::fs::write(
            root.0.join("auth.json"),
            json!({"version":1,"anonymous":{"view_data":false},"users":[
                {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
                 "permissions":{"view_data":true}},
                {"username":"nobody","roles":[],"password":{"salt_b64":"","hash_b64":""},
                 "permissions":{}}
            ]})
            .to_string(),
        )
        .unwrap();
        for (token, name, view) in [("viewer-token", "viewer", 1), ("nobody-token", "nobody", 0)] {
            sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',?,0,0,9999999999999)")
                .bind(crate::auth::session_row_key(&token)).bind(name).bind(view).execute(&state.auth_db).await.unwrap();
        }
        (root, state)
    }

    async fn call(state: &Arc<AppState>, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::builder().uri(PATH);
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let app = crate::web::router(state.clone(), String::new());
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_signed_in_viewer_reads_it_and_others_cannot() {
        let (_root, state) = station().await;
        let (status, _) = call(&state, None).await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "{status}"
        );
        let (status, _) = call(&state, Some("nobody-token")).await;
        assert!(
            matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
            "{status}"
        );
        // The GPS cache is process-wide; this test station has no live fix of
        // its own unless another test gave one, so check what it answers.
        let live = crate::antenna::local_fix().filter(|f| !f.stale);
        crate::launch_site::set_configured_for_test(&state, None);
        let (status, v) = call(&state, Some("viewer-token")).await;
        if live.is_none() {
            assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
            assert_eq!(v["reason"], NONE_REASON);
        }
        crate::launch_site::set_configured_for_test(&state, Some(CONFIGURED));
        let (status, v) = call(&state, Some("viewer-token")).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        if live.is_none() {
            assert_eq!(v["source"], "configured");
            assert_eq!(
                (v["lat"].as_f64(), v["altitude_m"].as_f64()),
                (Some(31.758), Some(890.0))
            );
        }
    }
}
