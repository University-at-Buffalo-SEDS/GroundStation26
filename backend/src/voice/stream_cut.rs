//! "Deafen the stream": an administrator cuts crew and radio audio out of
//! the public programme for a private conversation (docs/backend/crew-voice.md
//! "Deafen the stream"). It applies to every programme audio listener
//! (signed in, anonymous, the OBS key), to recorded voice chat in replay
//! bundles, and to what enters the programme's delay buffer; commentary is
//! not crew audio and stays. The crew's own call is not affected.
//!
//! It is kept in the auth database (`voice_stream_cut`) with the voice
//! moderation, loaded with it (`VoiceState::ready`), and so survives a
//! station restart: a private conversation never goes public because the
//! station restarted. While the stored state cannot be read, crew audio is
//! cut (fails closed).
use super::*;
use axum::{Json, response::Response};

/// Sent with programme audio while the stream is deafened.
pub(crate) const CUT_TEXT: &str = "Crew audio is off in the stream: an admin deafened the stream";
/// The refusal of recorded voice chat in a bundle while it is.
pub(crate) const CUT_BUNDLE_TEXT: &str = "Crew audio is off in the stream (deafened by an admin): recorded voice chat is not available now";

/// Who deafened the stream, and since when (station UTC ms).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cut {
    pub by: String,
    pub since_ms: i64,
}

impl VoiceHub {
    /// Whether crew and radio audio are cut from the stream now. A hub with
    /// no voice relay carries no crew audio anyway; once it has one, a relay
    /// gone or stored state that cannot be read cuts it (fails closed).
    pub(crate) async fn crew_cut(&self) -> bool {
        let Some(relay) = self.relay.get() else {
            return false;
        };
        let Some(state) = relay.upgrade() else {
            return true;
        };
        if !state.ready().await {
            return true;
        }
        state
            .stream_cut
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
    /// Forgets the crew and radio audio waiting in the delay buffer
    /// (commentary stays): what was said just before the cut never airs.
    async fn drop_crew_frames(&self) {
        self.history.lock().await.frames.retain(|f| f.commentary);
    }
    /// One line in the station's messages and the log (`moderation::audit`).
    pub(crate) fn audit(&self, summary: String) {
        match self.relay.get().and_then(std::sync::Weak::upgrade) {
            Some(state) => moderation::audit(&state, summary),
            None => log::info!("{summary}"),
        }
    }
}

/// Reads the stored state (part of `moderation_store::load`). Only reads.
pub(super) async fn load(state: &VoiceState) -> Result<(), sqlx::Error> {
    let db = &state.app.auth_db;
    let present: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM sqlite_master WHERE type IN ('table','view') AND name='voice_stream_cut'",
    )
    .fetch_one(db)
    .await?;
    let row: Option<(String, i64)> = if present.0 == 0 {
        None
    } else {
        sqlx::query_as("SELECT by_user, since_ms FROM voice_stream_cut WHERE id=1")
            .fetch_optional(db)
            .await?
    };
    *state.stream_cut.lock().unwrap_or_else(|e| e.into_inner()) =
        row.map(|(by, since_ms)| Cut { by, since_ms });
    Ok(())
}

/// Stores the state; `false` (logged) when the database refused it.
async fn save(state: &VoiceState, cut: Option<&Cut>) -> bool {
    let db = &state.app.auth_db;
    let result = async {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS voice_stream_cut (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                by_user TEXT NOT NULL, since_ms INTEGER NOT NULL)",
        )
        .execute(db)
        .await?;
        match cut {
            Some(cut) => sqlx::query(
                "INSERT INTO voice_stream_cut(id,by_user,since_ms) VALUES(1,?,?)
                 ON CONFLICT(id) DO UPDATE SET by_user=excluded.by_user, since_ms=excluded.since_ms",
            )
            .bind(&cut.by)
            .bind(cut.since_ms)
            .execute(db)
            .await
            .map(|_| ()),
            None => sqlx::query("DELETE FROM voice_stream_cut")
                .execute(db)
                .await
                .map(|_| ()),
        }
    }
    .await;
    if let Err(error) = &result {
        log::warn!("stream deafen state not stored: {error}");
    }
    result.is_ok()
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// `GET /api/voice/stream-deafen`: stream managers and administrators.
pub(super) async fn get(
    State(state): State<Arc<VoiceState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    if principal.anonymous || !(principal.can_manage_stream() || principal.is_admin()) {
        return moderation::refuse(
            axum::http::StatusCode::FORBIDDEN,
            "Stream-management permission required",
        );
    }
    let readable = state.ready().await;
    let cut = state
        .stream_cut
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let deafened = !readable || cut.is_some();
    let mut body = serde_json::json!({"deafened":deafened,"readable":readable,"can_change":principal.is_admin()});
    if let Some(cut) = &cut {
        body["by"] = cut.by.clone().into();
        body["since_ms"] = cut.since_ms.into();
    }
    if deafened {
        body["message"] = CUT_TEXT.into();
    }
    no_store(Json(body).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    deafened: bool,
}

/// `POST /api/voice/stream-deafen` `{"deafened": bool}`: administrators,
/// under the moderation request budget; audited like a moderation action.
pub(super) async fn post(
    State(state): State<Arc<VoiceState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    use axum::http::StatusCode;
    let principal =
        match crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    let Some(caller) = principal.username.clone().filter(|_| !principal.anonymous) else {
        return moderation::refuse(StatusCode::UNAUTHORIZED, "Sign in to deafen the stream");
    };
    if !state.guard.allow(&caller, std::time::Instant::now()) {
        return moderation::refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many moderation requests; wait a moment",
        );
    }
    if !principal.is_admin() {
        moderation::refused(
            &state,
            &caller,
            format!(
                "Voice moderation refused: {caller} is not an administrator (deafen the stream)"
            ),
        );
        return moderation::refuse(
            StatusCode::FORBIDDEN,
            "Only an administrator can deafen the stream",
        );
    }
    let Ok(request) = serde_json::from_slice::<Request>(&body) else {
        return moderation::refuse(StatusCode::BAD_REQUEST, "Send {deafened: true|false}");
    };
    if !state.ready().await {
        return moderation::refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "The stored voice moderation cannot be read now; try again",
        );
    }
    // Ordered with the moderation writes: the last write is the state.
    let _order = state.persist.lock().await;
    let (changed, cut) = {
        let mut current = state.stream_cut.lock().unwrap_or_else(|e| e.into_inner());
        let changed = if request.deafened {
            current.is_none()
        } else {
            current.is_some()
        };
        if changed {
            *current = request.deafened.then(|| Cut {
                by: caller.clone(),
                since_ms: moderation_store::station_utc_ms()
                    .unwrap_or_else(moderation_store::now_ms),
            });
        }
        (changed, current.clone())
    };
    if request.deafened {
        state.hub.drop_crew_frames().await;
    }
    if !changed {
        let summary = format!(
            "Voice moderation: the stream is already {}",
            if request.deafened {
                "deafened"
            } else {
                "hearing crew audio"
            }
        );
        log::info!("{summary}");
        return no_store(
            Json(serde_json::json!({"ok":true,"deafened":request.deafened,"changed":false,"summary":summary}))
                .into_response(),
        );
    }
    let saved = save(&state, cut.as_ref()).await;
    let mut summary = if request.deafened {
        format!(
            "Voice moderation: {caller} deafened the stream (crew and radio audio off in the programme)"
        )
    } else {
        format!("Voice moderation: {caller} restored crew audio to the stream")
    };
    if !saved {
        summary.push_str(moderation::NOT_SAVED);
    }
    moderation::audit(&state, summary.clone());
    no_store(
        Json(serde_json::json!({"ok":true,"deafened":request.deafened,"changed":true,"saved":saved,"summary":summary}))
            .into_response(),
    )
}
