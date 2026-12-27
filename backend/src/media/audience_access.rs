//! Read-only Programme credentials, kept separate from station login and private preview tickets.
use super::*;
use crate::media::obs_keys;

pub(super) const CHILD_PREFIX: &str = "obsc1.";

pub(in crate::media) enum AudienceAccess {
    /// A signed-in (or anonymous) viewer: its headers and who it is (the
    /// stream audio follows its account's voice moderation).
    Session(HeaderMap, Box<crate::auth::AuthPrincipal>),
    /// The OBS key itself (`child: None`, programme routes only) or one of
    /// the child tickets the programme state handed out for its media.
    Obs {
        parent_id: String,
        child: Option<String>,
    },
}

impl AudienceAccess {
    /// Request headers to pass on to a file server (ranges and validators).
    pub(in crate::media) fn forwarded_headers(&self, mut request: HeaderMap) -> HeaderMap {
        match self {
            Self::Session(headers, _) => headers.clone(),
            Self::Obs { .. } => {
                request.remove(header::AUTHORIZATION);
                request.remove(header::COOKIE);
                request
            }
        }
    }

    pub(super) async fn authorize_preview(&self, state: &MediaState) -> ApiResult<()> {
        match self {
            Self::Session(headers, _) => super::authorize_preview(state, headers).await,
            Self::Obs { .. } => Err(obs_keys::refusal(
                StatusCode::FORBIDDEN,
                "obs_programme_only",
                "The OBS source shows only the current programme.",
            )),
        }
    }

    /// A media ticket for the programme state to hand out. Only the state
    /// mints (or keeps alive) OBS children, and only for its chosen media.
    pub(in crate::media) async fn asset_ticket(
        &self,
        state: &MediaState,
        resource: &str,
        obs_resource: &str,
    ) -> ApiResult<String> {
        match self {
            Self::Session(headers, _) => ticket(state, headers, resource).await,
            Self::Obs { parent_id, .. } => {
                if !obs_resource.starts_with("hls:") && !obs_resource.starts_with("replay:") {
                    return Err(obs_keys::invalid());
                }
                issue_ticket(state, None, obs_resource, Some(parent_id)).await
            }
        }
    }

    /// The ticket a rewritten playlist carries. An OBS child echoes the
    /// presented child unchanged: a playlist never mints or renews one.
    pub(in crate::media) async fn playlist_ticket(
        &self,
        state: &MediaState,
        resource: &str,
    ) -> ApiResult<String> {
        match self {
            Self::Session(headers, _) => ticket(state, headers, resource).await,
            Self::Obs { child, .. } => child.clone().ok_or_else(obs_keys::invalid),
        }
    }

    /// Ends this key's children for media the programme no longer shows
    /// (`keep` lists the OBS resources the state hands out now).
    pub(in crate::media) async fn retire_other_children(
        &self,
        state: &MediaState,
        keep: &[String],
    ) {
        if let Self::Obs { parent_id, .. } = self {
            state.tickets.lock().await.retain(|ticket| {
                ticket.obs_parent.as_deref() != Some(parent_id.as_str())
                    || keep.contains(&ticket.resource)
            });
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
        let access = AudienceAccess::Obs {
            parent_id,
            child: None,
        };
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
                crate::secret_compare::ticket_id_matches(&ticket.id, token)
                    && ticket.resource == obs_resource
                    && ticket.expires > Instant::now()
            })
            .and_then(|t| t.obs_parent.clone())
            .ok_or_else(obs_keys::invalid)?;
        obs_keys::check_parent(state, &parent_id).await?;
        return Ok(AudienceAccess::Obs {
            parent_id,
            child: Some(token.to_owned()),
        });
    }
    let headers = ticket_headers(state, headers, query, resource).await?;
    let principal =
        crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await?;
    Ok(AudienceAccess::Session(headers, Box::new(principal)))
}

#[cfg(test)]
#[path = "audience_access_tests.rs"]
mod tests;
