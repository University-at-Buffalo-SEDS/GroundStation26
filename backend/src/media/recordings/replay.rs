//! Intersect already closed archive segments with one saved capture's own window.
use super::*;
use crate::recording_store::{EventKind, Manifest, RecordingId};
use serde_json::json;

pub(super) async fn list(
    State(state): State<Arc<MediaState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    contract::authorize_preview(&state, &headers).await?;
    let root = crate::recording_export::directory(&state.app);
    let Some(RecordingId::Event {
        kind, file: None, ..
    }) = RecordingId::parse(&id)
    else {
        return Err(error(
            StatusCode::NOT_FOUND,
            "No local video capture for this recording",
        ));
    };
    let db = crate::recording_export::recording_path(&root, &id)
        .await
        .map_err(|status| error(status, "Saved capture not found"))?;
    let manifest_path = db.with_file_name(crate::recording_store::MANIFEST_FILE);
    let meta = tokio::fs::symlink_metadata(&manifest_path)
        .await
        .map_err(io_error)?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return Err(error(StatusCode::NOT_FOUND, "Capture metadata unavailable"));
    }
    let manifest: Manifest = serde_json::from_slice(
        &tokio::fs::read(&manifest_path).await.map_err(io_error)?,
    )
    .map_err(|_| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Capture metadata unreadable",
        )
    })?;
    if manifest.id != id
        || kind != manifest.event_type
        || kind == EventKind::Imported
        || manifest.window_start_ms < 0
        || manifest.window_end_ms < manifest.window_start_ms
    {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Local capture times unavailable",
        ));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let candidates = crate::recording_bundle_media::scan(&state.recordings, "video", now).await;
    let clips:Vec<_> = candidates.iter().filter(|c| c.bytes > 0 && c.end_ms > c.start_ms &&
        c.start_ms <= manifest.window_end_ms && c.end_ms > manifest.window_start_ms).map(|c|{
        let role = if manifest.details.get("recorded_program_files").and_then(|v|v.as_array())
            .is_some_and(|files|files.iter().any(|entry|entry["stream"]==c.stream && entry["file"]==c.file)) {
            "program"
        } else {"camera"};
        json!({"stream":c.stream, "file":c.file, "role":role, "start_ms":c.start_ms,"end_ms":c.end_ms,
               "timing":c.timing,"bytes":c.bytes})
    }).collect();
    Ok(([(header::CACHE_CONTROL,"private, no-store")], axum::Json(json!({
           "recording":id,"start_ms":manifest.window_start_ms,"end_ms":manifest.window_end_ms,"clips":clips
    }))).into_response())
}
