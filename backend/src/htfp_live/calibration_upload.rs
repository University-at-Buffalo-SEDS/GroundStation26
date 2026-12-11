//! `POST /api/ingest/live/HTFP/calibration` (feature
//! `htfp_calibration_upload`): the HTFP ran its own calibration routine and
//! sends the result. The station adopts the sent channels into its HTFP
//! store as a new revision (it stays the single owner, and both sides then
//! compute with the same fits), recording the source as `htfp` with the time
//! and the revision the HTFP based it on. Conflicts: last writer wins, the
//! source and `base_revision` are kept with each channel.
use super::calibration::{CHANNELS, ChannelSource, Store, check_channel_pub, commit, wall_ms};
use crate::auth::Permission;
use crate::loadcell::GenericCalibrationChannel;
use crate::state::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The upload body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    /// Only the channels being sent.
    pub channels: BTreeMap<String, serde_json::Value>,
    /// The station revision the HTFP last fetched (null: none).
    #[serde(default)]
    pub base_revision: Option<u64>,
}

fn bad(message: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"status": "error", "code": "invalid_calibration", "message": message})),
    )
        .into_response()
}

/// The upload's channels, checked: known names, each a channel with finite
/// values. `Err` is the reason for the 400.
pub fn parse(upload: &Upload) -> Result<BTreeMap<String, GenericCalibrationChannel>, String> {
    if upload.channels.is_empty() {
        return Err(
            "channels is empty: send at least one of htfp_kg1000, htfp_kg50, htfp_pt".into(),
        );
    }
    let mut out = BTreeMap::new();
    for (name, value) in &upload.channels {
        if !CHANNELS.contains(&name.as_str()) {
            return Err(format!(
                "unknown channel \"{name}\" (expected htfp_kg1000, htfp_kg50 or htfp_pt)"
            ));
        }
        let mut channel: GenericCalibrationChannel = serde_json::from_value(value.clone())
            .map_err(|e| format!("channel \"{name}\" is not a calibration channel: {e}"))?;
        check_channel_pub(&channel).map_err(|e| format!("channel \"{name}\": {e}"))?;
        channel.fitted_mcp_vref_v = None;
        out.insert(name.clone(), channel);
    }
    Ok(out)
}

/// Adopts the channels as the next revision (last writer wins).
pub fn adopt(
    channels: BTreeMap<String, GenericCalibrationChannel>,
    base_revision: Option<u64>,
) -> Result<Store, (StatusCode, String)> {
    commit(|current| {
        if base_revision.is_some_and(|base| base != current.revision) {
            log::warn!(
                "HTFP calibration upload based on revision {base_revision:?} replaces revision {} (last writer wins)",
                current.revision
            );
        }
        let mut next = current.clone();
        let at_ms = wall_ms();
        for (name, channel) in channels {
            next.sources.insert(
                name.clone(),
                ChannelSource {
                    origin: "htfp".into(),
                    at_ms,
                    by: None,
                    base_revision,
                },
            );
            next.channels.insert(name, channel);
        }
        Ok(next)
    })
}

pub(super) async fn post_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData).await
    {
        return response;
    }
    let upload: Upload = match serde_json::from_slice(&body) {
        Ok(upload) => upload,
        Err(e) => return bad(format!("malformed body: {e}")),
    };
    let channels = match parse(&upload) {
        Ok(channels) => channels,
        Err(message) => return bad(message),
    };
    let names: Vec<String> = channels.keys().cloned().collect();
    match adopt(channels, upload.base_revision) {
        Ok(store) => {
            log::info!(
                "HTFP calibration {names:?} uploaded by the HTFP (revision {})",
                store.revision
            );
            Json(serde_json::json!({"revision": store.revision})).into_response()
        }
        Err((status, message)) => (status, message).into_response(),
    }
}
