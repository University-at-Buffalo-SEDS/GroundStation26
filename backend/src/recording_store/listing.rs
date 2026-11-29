//! Copying capture windows, ring maintenance and listing recordings.

use super::*;

/// Segments that can hold rows in `[start, end]`, oldest first.
pub(crate) fn segments_for_window(
    segments: &[SegmentFile],
    start: i64,
    end: i64,
) -> Vec<SegmentFile> {
    segments
        .iter()
        .enumerate()
        .filter(|(i, s)| {
            let next = segments.get(i + 1).map(|n| n.start_ms).unwrap_or(i64::MAX);
            s.start_ms.saturating_sub(SEGMENT_SLACK_MS) <= end
                && next.saturating_add(SEGMENT_SLACK_MS) >= start
        })
        .map(|(_, s)| s.clone())
        .collect()
}
pub(super) async fn attach(db: &sqlx::SqlitePool, path: &Path) -> Result<(), sqlx::Error> {
    sqlx::query("ATTACH DATABASE ? AS src")
        .bind(path.to_string_lossy().into_owned())
        .execute(db)
        .await
        .map(|_| ())
}
pub(super) async fn detach(db: &sqlx::SqlitePool) {
    let _ = sqlx::query("DETACH DATABASE src").execute(db).await;
}
/// Copy one window of every recording table from the ring into `db`.
/// Context first (the station mode / IGT status and flight state in force at
/// the window start, and every calibration epoch up to its end) so the
/// capture exports and replays exactly like a recording started there.
pub(crate) async fn copy_window(
    db: &sqlx::SqlitePool,
    rolling: &Path,
    start: i64,
    end: i64,
) -> anyhow::Result<(BTreeMap<String, i64>, Option<i64>, Option<i64>, Vec<String>)> {
    let segments = segments_for_window(&scan_segments(rolling), start, end);
    let mut context: BTreeMap<&str, TelemetryRow> = BTreeMap::new();
    let mut state_before: Option<(i64, i64)> = None;
    for segment in &segments {
        attach(db, &segment.path).await?;
        for ty in CONTEXT_TYPES {
            let row: Option<TelemetryRow> = sqlx::query_as(
                "SELECT timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json FROM src.telemetry WHERE data_type=? AND timestamp_ms<? ORDER BY timestamp_ms DESC,id DESC LIMIT 1",
            )
            .bind(ty)
            .bind(start)
            .fetch_optional(db)
            .await?;
            if let Some(row) = row
                && context.get(ty).is_none_or(|old| old.0 <= row.0)
            {
                context.insert(ty, row);
            }
        }
        let fs: Option<(i64, i64)> = sqlx::query_as(
            "SELECT timestamp_ms,f_state FROM src.flight_state WHERE timestamp_ms<? ORDER BY timestamp_ms DESC,id DESC LIMIT 1",
        )
        .bind(start)
        .fetch_optional(db)
        .await?;
        if let Some(fs) = fs
            && state_before.is_none_or(|old| old.0 <= fs.0)
        {
            state_before = Some(fs);
        }
        detach(db).await;
    }
    for row in context.values() {
        sqlx::query("INSERT INTO telemetry (timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES (?,?,?,?,?,?)")
            .bind(row.0).bind(row.1).bind(&row.2).bind(&row.3).bind(&row.4).bind(&row.5)
            .execute(db).await?;
    }
    if let Some((ts, code)) = state_before {
        sqlx::query("INSERT INTO flight_state (timestamp_ms,f_state) VALUES (?,?)")
            .bind(ts)
            .bind(code)
            .execute(db)
            .await?;
    }
    let mut sources = Vec::new();
    for segment in &segments {
        attach(db, &segment.path).await?;
        let (into, from) = crate::over_range::copy_columns(db, "src").await;
        let result: Result<(), sqlx::Error> = async {
            sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO telemetry (timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json{into}) SELECT timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json{from} FROM src.telemetry WHERE timestamp_ms>=? AND timestamp_ms<=? ORDER BY id")))
                .bind(start).bind(end).execute(db).await?;
            sqlx::query("INSERT INTO alerts (timestamp_ms,severity,message,condition_json) SELECT timestamp_ms,severity,message,condition_json FROM src.alerts WHERE timestamp_ms>=? AND timestamp_ms<=? ORDER BY id")
                .bind(start).bind(end).execute(db).await?;
            sqlx::query("INSERT INTO flight_state (timestamp_ms,f_state) SELECT timestamp_ms,f_state FROM src.flight_state WHERE timestamp_ms>=? AND timestamp_ms<=? ORDER BY id")
                .bind(start).bind(end).execute(db).await?;
            sqlx::query("INSERT OR IGNORE INTO messages (id,timestamp_ms,message,action_label,action_cmd) SELECT id,timestamp_ms,message,action_label,action_cmd FROM src.messages WHERE timestamp_ms>=? AND timestamp_ms<=?")
                .bind(start).bind(end).execute(db).await?;
            if table_exists(db, "src", "calibration_history").await {
                sqlx::query("CREATE TABLE IF NOT EXISTS calibration_history (timestamp_ms INTEGER NOT NULL, sender_id TEXT NOT NULL, sensor_id TEXT NOT NULL, config_json TEXT NOT NULL, PRIMARY KEY(timestamp_ms,sender_id,sensor_id))")
                    .execute(db).await?;
                sqlx::query("INSERT OR REPLACE INTO calibration_history SELECT timestamp_ms,sender_id,sensor_id,config_json FROM src.calibration_history WHERE timestamp_ms<=?")
                    .bind(end).execute(db).await?;
            }
            Ok(())
        }
        .await;
        detach(db).await;
        result?;
        sources.push(segment.name.clone());
    }
    let mut rows = BTreeMap::new();
    for table in ["telemetry", "alerts", "flight_state", "messages"] {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(db)
            .await?;
        rows.insert(table.to_owned(), n);
    }
    let span: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT MIN(timestamp_ms),MAX(timestamp_ms) FROM telemetry WHERE timestamp_ms>=?",
    )
    .bind(start)
    .fetch_one(db)
    .await?;
    Ok((rows, span.0, span.1, sources))
}
// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ListedKind {
    Legacy,
    Rolling,
    Capture,
    Attachment,
}
#[derive(Clone, Debug, Serialize)]
pub struct Listed {
    pub id: String,
    pub bytes: u64,
    pub active: bool,
    pub kind: ListedKind,
    pub event_type: Option<EventKind>,
    pub label: Option<String>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    #[serde(skip)]
    pub path: PathBuf,
}
pub(super) fn plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}
pub(crate) fn read_manifest(folder: &Path) -> Option<Manifest> {
    serde_json::from_slice(&std::fs::read(folder.join(MANIFEST_FILE)).ok()?).ok()
}
/// Legacy session files in the data directory (and SD-resolved derivatives).
pub(crate) fn list_legacy(root: &Path) -> Vec<Listed> {
    let mut out: Vec<Listed> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().to_string_lossy().into_owned();
            matches!(RecordingId::parse(&id), Some(RecordingId::Legacy(_))).then_some(())?;
            plain_file(&entry.path()).then_some(())?;
            Some(Listed {
                bytes: file_len(&entry.path()),
                active: false,
                kind: ListedKind::Legacy,
                event_type: None,
                label: None,
                start_ms: None,
                end_ms: None,
                path: entry.path(),
                id,
            })
        })
        .collect();
    out.sort_by(|a, b| b.id.cmp(&a.id));
    out
}
pub(crate) fn list_segments(root: &Path, active: Option<&Path>) -> Vec<Listed> {
    let segments = scan_segments(&rolling_dir(root));
    let mut out: Vec<Listed> = segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let stem = s.name.trim_end_matches(".db");
            Listed {
                id: RecordingId::segment_id(stem),
                bytes: s.bytes,
                active: active.is_some_and(|a| a.file_name() == s.path.file_name()),
                kind: ListedKind::Rolling,
                event_type: None,
                label: None,
                start_ms: Some(s.start_ms),
                end_ms: segments.get(i + 1).map(|n| n.start_ms),
                path: s.path.clone(),
            }
        })
        .collect();
    out.reverse();
    out
}
/// Complete captures (with a manifest) and the attachments in their folders.
pub(crate) fn list_captures(root: &Path) -> Vec<Listed> {
    let mut out = Vec::new();
    for kind in EventKind::ALL {
        let kind_dir = events_dir(root).join(kind.id());
        for entry in std::fs::read_dir(&kind_dir).into_iter().flatten().flatten() {
            let folder_name = entry.file_name().to_string_lossy().into_owned();
            if !name_chars(&folder_name, 120) || !entry.path().is_dir() {
                continue;
            }
            let folder = entry.path();
            let capture = folder.join(CAPTURE_FILE);
            let Some(manifest) = read_manifest(&folder) else {
                continue;
            };
            if !plain_file(&capture) {
                continue;
            }
            out.push(Listed {
                id: RecordingId::event_id(kind, &folder_name),
                bytes: file_len(&capture),
                active: false,
                kind: ListedKind::Capture,
                event_type: Some(kind),
                label: Some(manifest.label.clone()),
                start_ms: Some(manifest.window_start_ms),
                end_ms: Some(manifest.window_end_ms),
                path: capture,
            });
            for file in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if name == CAPTURE_FILE || !name.ends_with(".db") || !plain_file(&file.path()) {
                    continue;
                }
                let base = RecordingId::Event {
                    kind,
                    folder: folder_name.clone(),
                    file: None,
                };
                let Some(id) = base.sibling(&name) else {
                    continue;
                };
                if RecordingId::parse(&id).is_none() {
                    continue;
                }
                out.push(Listed {
                    id,
                    bytes: file_len(&file.path()),
                    active: false,
                    kind: ListedKind::Attachment,
                    event_type: Some(kind),
                    label: Some(format!("{} (attachment)", manifest.label)),
                    start_ms: Some(manifest.window_start_ms),
                    end_ms: Some(manifest.window_end_ms),
                    path: file.path(),
                });
            }
        }
    }
    out.sort_by(|a, b| b.start_ms.cmp(&a.start_ms).then(b.id.cmp(&a.id)));
    out
}
/// Every readable recording: rolling segments, captures, then legacy files.
pub(crate) fn list_all(root: &Path, active: Option<&Path>) -> Vec<Listed> {
    let mut all = list_segments(root, active);
    all.extend(list_captures(root));
    all.extend(list_legacy(root));
    all
}
/// The non-duplicated sources for "all recordings" exports: the ring plus
/// legacy files (captures are copies of ring data).
pub(crate) fn primary_sources(root: &Path) -> Vec<Listed> {
    let mut all = list_legacy(root);
    all.extend(list_segments(root, None));
    all.sort_by(|a, b| a.id.cmp(&b.id));
    all
}
pub(crate) fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            total += dir_bytes(&entry.path());
        } else if meta.is_file() {
            total += meta.len();
        }
    }
    total
}
/// A copy interrupted by a crash leaves a folder with only a partial file and
/// no manifest. That data is a copy of ring data (still pinned by the pending
/// capture, which is retried), so the incomplete folder is removed.
pub(crate) fn remove_incomplete_captures(root: &Path) {
    for kind in EventKind::ALL {
        for entry in std::fs::read_dir(events_dir(root).join(kind.id()))
            .into_iter()
            .flatten()
            .flatten()
        {
            let folder = entry.path();
            if folder.is_dir()
                && !folder.join(MANIFEST_FILE).exists()
                && (folder.join(PARTIAL_FILE).exists() || folder.join(CAPTURE_FILE).exists())
            {
                log::warn!("removing incomplete capture copy {}", folder.display());
                let _ = std::fs::remove_dir_all(&folder);
            }
        }
    }
}
