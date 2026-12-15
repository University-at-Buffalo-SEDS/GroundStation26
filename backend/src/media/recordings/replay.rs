//! Intersect already closed archive segments with one saved capture's own window.
use super::*;
use crate::recording_store::{EventKind, Manifest, RecordingId};
use serde_json::{Value, json};

fn archive_error(e: std::io::Error) -> Response {
    if e.kind() == std::io::ErrorKind::NotFound {
        error(StatusCode::NOT_FOUND, "Capture metadata unavailable")
    } else {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Recorded video storage unavailable",
        )
    }
}

fn describe(clip: Recording, manifest: &Manifest) -> Option<Value> {
    // Only timestamped MediaMTX filenames can locate footage on a UTC timeline.
    let (date, _) = clip.file.split_once('_')?;
    if date.len() != 10
        || date.as_bytes().get(4) != Some(&b'-')
        || clip.recently_updated
        || clip.size_bytes == 0
    {
        return None;
    }
    let named = crate::recording_bundle_media::segment_name_ms(&clip.file)?;
    let (start, end, timing) =
        crate::recording_bundle_media::segment_span(named, i64::try_from(clip.modified_ms).ok()?);
    if end <= start || start > manifest.window_end_ms || end <= manifest.window_start_ms {
        return None;
    }
    let is_program = manifest.details["recorded_program_files"]
        .as_array()
        .is_some_and(|files| {
            files
                .iter()
                .any(|entry| entry["stream"] == clip.stream && entry["file"] == clip.file)
        });
    let role = if is_program { "program" } else { "camera" };
    Some(
        json!({"stream":clip.stream, "file":clip.file, "role":role, "start_ms":start, "end_ms":end,
        "timing":timing, "bytes":clip.size_bytes}),
    )
}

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
        .map_err(archive_error)?;
    if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
        return Err(error(StatusCode::NOT_FOUND, "Capture metadata unavailable"));
    }
    let manifest: Manifest = serde_json::from_slice(
        &tokio::fs::read(&manifest_path)
            .await
            .map_err(archive_error)?,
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
    let candidates = super::scan(&state.recordings)
        .await
        .map_err(archive_error)?;
    let clips: Vec<_> = candidates
        .into_iter()
        .filter_map(|clip| describe(clip, &manifest))
        .collect();
    let result = json!({"recording":id,"start_ms":manifest.window_start_ms,"end_ms":manifest.window_end_ms,"clips":clips});
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        axum::Json(result),
    )
        .into_response())
}
