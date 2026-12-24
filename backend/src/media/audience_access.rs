//! Read-only Programme credentials, kept separate from station login and private preview tickets.
use super::*;
use crate::media::obs_keys;

pub(super) const CHILD_PREFIX: &str = "obsc1.";

pub(in crate::media) enum AudienceAccess {
    Session(HeaderMap),
    Obs { parent_id: String },
}

impl AudienceAccess {
    /// Request headers to pass on to a file server (ranges and validators).
    pub(in crate::media) fn forwarded_headers(&self, mut request: HeaderMap) -> HeaderMap {
        match self {
            Self::Session(headers) => headers.clone(),
            Self::Obs { .. } => {
                request.remove(header::AUTHORIZATION);
                request.remove(header::COOKIE);
                request
            }
        }
    }

    pub(super) async fn authorize_preview(&self, state: &MediaState) -> ApiResult<()> {
        match self {
            Self::Session(headers) => super::authorize_preview(state, headers).await,
            Self::Obs { .. } => Err(obs_keys::refusal(
                StatusCode::FORBIDDEN,
                "obs_programme_only",
                "The OBS source shows only the current programme.",
            )),
        }
    }

    pub(in crate::media) async fn asset_ticket(
        &self,
        state: &MediaState,
        resource: &str,
        obs_resource: &str,
    ) -> ApiResult<String> {
        match self {
            Self::Session(headers) => ticket(state, headers, resource).await,
            Self::Obs { parent_id } => {
                if !obs_resource.starts_with("hls:")
                    && !obs_resource.starts_with("replay:")
                    && !obs_resource.starts_with("recorded-model:")
                {
                    return Err(obs_keys::invalid());
                }
                issue_ticket(state, None, obs_resource, Some(parent_id)).await
            }
        }
    }
}

pub(in crate::media) async fn audience_access(
    state: &MediaState,
    headers: &HeaderMap,
    query: &MediaQuery,
    resource: &str,
    obs_resource: &str,
) -> ApiResult<AudienceAccess> {
    let token = query.ticket.as_deref().unwrap_or_default();
    if token.starts_with(obs_keys::PREFIX) {
        if obs_resource != "program" {
            return Err(obs_keys::invalid());
        }
        let parent_id = obs_keys::verify(state, token).await?;
        let access = AudienceAccess::Obs { parent_id };
        if query.scene.is_some() || query.source.is_some() {
            access.authorize_preview(state).await?;
        }
        return Ok(access);
    }
    if token.starts_with(CHILD_PREFIX) {
        let parent_id = state
            .tickets
            .lock()
            .await
            .iter()
            .find(|ticket| {
                ticket.id == token
                    && ticket.resource == obs_resource
                    && ticket.expires > Instant::now()
            })
            .and_then(|t| t.obs_parent.clone())
            .ok_or_else(obs_keys::invalid)?;
        obs_keys::check_parent(state, &parent_id).await?;
        return Ok(AudienceAccess::Obs { parent_id });
    }
    let headers = ticket_headers(state, headers, query, resource).await?;
    authorize(state, &headers, Permission::ViewData).await?;
    Ok(AudienceAccess::Session(headers))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The programme hands an OBS source child tickets for its cameras; the
    /// camera and replay routes accept exactly those and nothing else.
    #[tokio::test]
    async fn obs_program_keys_open_programme_media_only_through_their_child_tickets() {
        use crate::contract_fixtures::{call, station};
        use crate::recording_export::tests::TestDirectory;
        use serde_json::json;

        let root = TestDirectory::new();
        let state = Arc::new(crate::media::media_state(
            station(&root.0).await,
            String::new(),
            Default::default(),
        ));
        let routes = Router::new()
            .merge(super::super::routes())
            .merge(obs_keys::routes())
            .with_state(state.clone());
        let (status, issued) = call(
            routes.clone(),
            "POST",
            "/api/studio/obs-key",
            Some("administrator"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let url = issued["program_url"].as_str().unwrap();
        let (_, token) = url.split_once("ticket=").unwrap();
        let status_of = |path: String| {
            let routes = routes.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())
                    .unwrap();
                tower::ServiceExt::oneshot(routes, request)
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(
            status_of(format!(
                "/api/media-assets/program/vehicle-geometry?ticket={token}"
            ))
            .await,
            StatusCode::OK
        );
        // The key itself is no camera or replay ticket.
        for path in [
            "/api/media-assets/hls/pad/index.m3u8",
            "/api/media-assets/replay/clip/pad/index.m3u8",
        ] {
            assert_eq!(
                status_of(format!("{path}?ticket={token}")).await,
                StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
        let access = AudienceAccess::Obs {
            parent_id: issued["key_id"].as_str().unwrap().into(),
        };
        let camera = access
            .asset_ticket(&state, "stream:pad", "hls:pad")
            .await
            .unwrap();
        let replay = access
            .asset_ticket(&state, "stream:pad", "replay:clip:pad")
            .await
            .unwrap();
        // Authorized: the relay (absent here) or the expired clip answers instead.
        let live = status_of(format!(
            "/api/media-assets/hls/pad/index.m3u8?ticket={camera}"
        ))
        .await;
        assert!(
            live != StatusCode::UNAUTHORIZED && live != StatusCode::FORBIDDEN,
            "{live}"
        );
        assert_eq!(
            status_of(format!(
                "/api/media-assets/replay/clip/pad/index.m3u8?ticket={replay}"
            ))
            .await,
            StatusCode::NOT_FOUND
        );
        // Each child opens only its own camera, clip and route.
        for path in [
            format!("/api/media-assets/hls/other/index.m3u8?ticket={camera}"),
            format!("/api/media-assets/replay/clip/pad/index.m3u8?ticket={camera}"),
            format!("/api/media-assets/hls/pad/index.m3u8?ticket={replay}"),
            format!("/api/media-assets/replay/other/pad/index.m3u8?ticket={replay}"),
            format!("/api/media-assets/program?ticket={camera}"),
        ] {
            assert_eq!(
                status_of(path.clone()).await,
                StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
        // Revoking the key ends its children at once.
        let id = issued["key_id"].as_str().unwrap();
        let (status, _) = call(
            routes.clone(),
            "DELETE",
            &format!("/api/studio/obs-key/{id}"),
            Some("administrator"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            status_of(format!(
                "/api/media-assets/replay/clip/pad/index.m3u8?ticket={replay}"
            ))
            .await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(format!(
                "/api/media-assets/hls/pad/index.m3u8?ticket={camera}"
            ))
            .await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn obs_program_keys_child_access_is_bound_to_its_parent_and_exact_resource() {
        let root = crate::recording_export::tests::TestDirectory::new();
        let app = crate::recording_export::tests::export_state(&root.0, false).await;
        let state = crate::media::media_state(app, String::new(), Default::default());
        sqlx::query(
            "INSERT INTO media_obs_key(slot,key_id,digest) VALUES(1,'fixture',zeroblob(32))",
        )
        .execute(&state.app.auth_db)
        .await
        .unwrap();
        let parent = AudienceAccess::Obs {
            parent_id: "fixture".into(),
        };
        let token = parent
            .asset_ticket(&state, "hls:camera-a", "hls:camera-a")
            .await
            .unwrap();
        let query = MediaQuery {
            ticket: Some(token.clone()),
            ..Default::default()
        };
        let headers = HeaderMap::new();
        assert!(matches!(
            audience_access(&state, &headers, &query, "hls:camera-a", "hls:camera-a")
                .await
                .unwrap(),
            AudienceAccess::Obs { .. }
        ));
        assert!(
            audience_access(&state, &headers, &query, "hls:camera-b", "hls:camera-b")
                .await
                .is_err()
        );
        assert!(
            audience_access(&state, &headers, &query, "program", "program")
                .await
                .is_err()
        );
        assert!(
            ticket_headers(&state, &headers, &query, "hls:camera-a")
                .await
                .is_err()
        );
        assert!(
            parent
                .asset_ticket(&state, "preview:camera-a", "preview:camera-a")
                .await
                .is_err()
        );
        sqlx::query("DELETE FROM media_obs_key")
            .execute(&state.app.auth_db)
            .await
            .unwrap();
        assert!(
            audience_access(&state, &headers, &query, "hls:camera-a", "hls:camera-a")
                .await
                .is_err()
        );
    }
}
