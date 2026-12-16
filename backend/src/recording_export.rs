//! Read-only, bounded-memory CSV downloads in every operating mode.
use crate::{auth::Permission, state::AppState};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures::stream;
use sqlx::{
    Row, SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::{
    path::{Path as FsPath, PathBuf},
    sync::Arc,
};

const HEADER: &str =
    "id,received_timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json\r\n";
const RESOLVED_HEADER: &str = "id,received_timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json,canonical_utc_ms,provenance_json\r\n";
const PAGE_SIZE: i64 = 512;
/// Appended to an integrated ground test recording's header (other modes keep
/// the header above byte for byte).
const PROVENANCE_COLUMN: &str = "data_provenance";

/// Where an integrated ground test row came from: `simulated` (SIM_SAMPLE
/// rows, and FC FLIGHT_STATE rows received while the FC reported ground test
/// Sim), `ground_station` (GS rows) or `real` (board data). Rows are read in
/// id order, so the latest `GS_IGT` row gives the FC mode at each row.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Provenance {
    fc_sim: bool,
}
impl Provenance {
    pub(crate) fn classify(
        &mut self,
        sender: &str,
        data_type: &str,
        payload: Option<&str>,
    ) -> &'static str {
        let sender = crate::types::canonical_sender_id(sender.trim());
        if data_type == "GS_IGT"
            && let Some(mode) = payload
                .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
                .and_then(|v| v["fc_mode"].as_str().map(str::to_owned))
        {
            self.fc_sim = mode == "sim";
        }
        if data_type.starts_with("SIM_") {
            "simulated"
        } else if data_type == "FLIGHT_STATE" && sender == "FC" && self.fc_sim {
            "simulated"
        } else if sender == "GS" || data_type.starts_with("GS_") {
            "ground_station"
        } else {
            "real"
        }
    }
}

/// The recording was made in an integrated ground test, or in HITL with the
/// ground-test replay (its GS_STATION_MODE row: `igt_active`).
async fn integrated_ground_test(db: &SqlitePool) -> bool {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT payload_json FROM telemetry WHERE data_type='GS_STATION_MODE' ORDER BY id LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
    .flatten()
    .and_then(|payload| serde_json::from_str::<serde_json::Value>(&payload).ok())
    .is_some_and(|value| value["mode"] == "integrated_ground_test" || value["igt_active"] == true)
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .merge(crate::recording_store::api::routes())
        .route(
            "/api/recordings/{id}/sd/imports",
            axum::routing::post(crate::recording_sd::init)
                .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route(
            "/api/recordings/{id}/sd/imports/{token}",
            axum::routing::put(crate::recording_sd::upload)
                .delete(crate::recording_sd::cancel)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route(
            "/api/recordings/{id}/sd/sources",
            get(crate::recording_sd::sources),
        )
        .route(
            "/api/recordings/{id}/sd/sources/{sha}",
            get(crate::recording_sd::raw_source),
        )
        .route("/api/recordings", get(list))
        .route(
            "/api/recordings/flights",
            get(crate::recording_replay::data_source::list),
        )
        .route(
            "/api/recordings/{id}/replay/export",
            get(crate::recording_replay::export),
        )
        .route(
            "/api/recordings/{id}/replay",
            get(crate::recording_replay::snapshot),
        )
        .route(
            "/api/recordings/{id}/replay/flight",
            get(crate::recording_replay::flight_snapshot),
        )
        .route(
            "/api/recordings/{id}/replay/window",
            get(crate::recording_replay::window),
        )
        .route(
            "/api/recordings/{id}/replay/context",
            get(crate::recording_replay::context::context),
        )
        .route(
            "/api/recordings/{id}/replay/layout",
            get(crate::recording_replay::context::layout),
        )
        .route(
            "/api/recordings/{id}/replay/overlays",
            get(crate::recording_replay::context::overlays),
        )
        .route(
            "/api/recordings/{id}/replay/events",
            get(crate::recording_replay::saved_events::list),
        )
        .route(
            "/api/recordings/{id}/replay/alerts",
            get(crate::recording_replay::context::alerts),
        )
        .route(
            "/api/recordings/{id}/replay/trajectory",
            get(crate::recording_replay::trajectory),
        )
        .route(
            "/api/recordings/report",
            get(crate::recording_report::report),
        )
        .route("/api/recordings/csv", get(crate::recording_range::download))
        .route(
            "/api/system/time",
            get(crate::system_clock::status).post(crate::system_clock::sync),
        )
        .route("/api/recordings/{id}/csv", get(download))
}

pub(crate) fn directory(state: &AppState) -> PathBuf {
    FsPath::new(&state.placeholder_db_path)
        .parent()
        .unwrap_or(FsPath::new("."))
        .to_path_buf()
}

/// Legacy session files, rolling segments and event captures (see
/// `recording_store::RecordingId`); never a path.
pub(crate) fn valid_id(id: &str) -> bool {
    crate::recording_store::RecordingId::parse(id).is_some()
}

pub(crate) async fn recording_path(root: &FsPath, id: &str) -> Result<PathBuf, StatusCode> {
    let Some(parsed) = crate::recording_store::RecordingId::parse(id) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let expected_dir = tokio::fs::canonicalize(root.join(parsed.relative_dir()))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    // Every directory level must be the real one under the data root.
    if expected_dir != root.join(parsed.relative_dir()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let candidate = root.join(parsed.relative_path());
    let meta = tokio::fs::symlink_metadata(&candidate)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(StatusCode::NOT_FOUND);
    }
    let resolved = tokio::fs::canonicalize(candidate)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if resolved.parent() != Some(expected_dir.as_path()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(resolved)
}

async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let root = directory(&state);
    let active = state.recording_status_snapshot().db_path.map(PathBuf::from);
    let recordings = tokio::task::spawn_blocking(move || {
        crate::recording_store::list_all(&root, active.as_deref())
    })
    .await
    .unwrap_or_default();
    recording_list_response(recordings)
}

fn recording_list_response(recordings: Vec<crate::recording_store::Listed>) -> Response {
    let mut response = Json(recordings).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

async fn download(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let path = match recording_path(&directory(&state), &id).await {
        Ok(path) => path,
        Err(status) => {
            return (
                status,
                "Recording not found or invalid recording name. Refresh the recording list.",
            )
                .into_response();
        }
    };
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let db = match SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
    {
        Ok(db) => db,
        Err(e) => {
            log::error!("opening CSV recording: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not open this recording for export.",
            )
                .into_response();
        }
    };
    if crate::recording_sd::activate_resolved(&db).await.is_err() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let upper = match sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(id), 0) FROM telemetry")
        .fetch_one(&db)
        .await
    {
        Ok(upper) => upper,
        Err(e) => {
            log::error!("reading CSV recording: {e}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "This recording has no readable telemetry table.",
            )
                .into_response();
        }
    };
    let resolved = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM main.sqlite_master WHERE name='sd_replay_telemetry'",
    )
    .fetch_one(&db)
    .await
    .unwrap_or(0)
        > 0;
    let csv_header = if resolved { RESOLVED_HEADER } else { HEADER };
    let provenance = integrated_ground_test(&db).await.then(Provenance::default);
    let csv_header = match provenance {
        Some(_) => format!(
            "{},{PROVENANCE_COLUMN}\r\n",
            csv_header.trim_end_matches("\r\n")
        ),
        None => csv_header.to_owned(),
    };
    let body = stream::try_unfold(
        (db, 0i64, false, provenance),
        move |(db, last, started, mut provenance)| {
            let csv_header = csv_header.clone();
            async move {
                if !started {
                    return Ok::<_, std::io::Error>(Some((
                        csv_header,
                        (db, last, true, provenance),
                    )));
                }
                let (chunk, next) = csv_page(&db, last, upper, provenance.as_mut())
                    .await
                    .map_err(std::io::Error::other)?;
                if next == last {
                    Ok(None)
                } else {
                    Ok(Some((chunk, (db, next, true, provenance))))
                }
            }
        },
    );
    let filename = id.trim_end_matches(".db");
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}.csv\""),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

pub(crate) fn text_cell(value: &str) -> String {
    // Quote CSV syntax and neutralize spreadsheet formulas in textual metadata.
    let formula = value.trim_start().starts_with(['=', '+', '-', '@']);
    format!(
        "\"{}{}\"",
        if formula { "'" } else { "" },
        value.replace('"', "\"\"")
    )
}

#[cfg(test)]
pub(crate) async fn test_csv_page(db: &SqlitePool, upper: i64) -> String {
    csv_page(db, 0, upper, None).await.unwrap().0
}

async fn csv_page(
    db: &SqlitePool,
    last: i64,
    upper: i64,
    provenance: Option<&mut Provenance>,
) -> Result<(String, i64), sqlx::Error> {
    csv_page_of(db, last, upper, provenance, false).await
}

/// The recording's receipt rows (`main.telemetry`) as the CSV of a recording
/// that was never SD-resolved: for an SD-resolved recording, the rows its
/// time-range CSV reads (`recording_range`), which its own CSV does not
/// carry. `None` once the CSV would exceed `max_bytes`.
pub(crate) async fn receipt_csv(
    path: &FsPath,
    max_bytes: usize,
) -> anyhow::Result<Option<(Vec<u8>, i64)>> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let (upper, rows): (i64, i64) =
        sqlx::query_as("SELECT COALESCE(MAX(id), 0), COUNT(*) FROM main.telemetry")
            .fetch_one(&db)
            .await?;
    let mut provenance = integrated_ground_test(&db).await.then(Provenance::default);
    let mut csv = match provenance {
        Some(_) => format!(
            "{},{PROVENANCE_COLUMN}\r\n",
            HEADER.trim_end_matches("\r\n")
        ),
        None => HEADER.to_owned(),
    };
    let mut last = 0i64;
    loop {
        let (chunk, next) = csv_page_of(&db, last, upper, provenance.as_mut(), true).await?;
        if next == last {
            break;
        }
        csv.push_str(&chunk);
        if csv.len() > max_bytes {
            db.close().await;
            return Ok(None);
        }
        last = next;
    }
    db.close().await;
    Ok(Some((csv.into_bytes(), rows)))
}

async fn csv_page_of(
    db: &SqlitePool,
    last: i64,
    upper: i64,
    mut provenance: Option<&mut Provenance>,
    receipt: bool,
) -> Result<(String, i64), sqlx::Error> {
    let resolved = !receipt
        && sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM main.sqlite_master WHERE name='sd_replay_telemetry'",
        )
        .fetch_one(db)
        .await?
            > 0;
    // Over-range values are exported as "OVR"/"-OVR" in values_json.
    let over_range = |table: &'static str| async move {
        if crate::over_range::table_has_column(db, table).await {
            "over_range"
        } else {
            "NULL AS over_range"
        }
    };
    if resolved {
        let over = over_range("sd_replay_telemetry").await;
        let rows=sqlx::query(sqlx::AssertSqlSafe(format!("SELECT id,timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json,provenance_json,{over} FROM main.sd_replay_telemetry WHERE id>? AND id<=? ORDER BY id LIMIT ?"))).bind(last).bind(upper).bind(PAGE_SIZE).fetch_all(db).await?;
        let mut csv = String::new();
        let mut next = last;
        for row in rows {
            next = row.try_get("id")?;
            let provenance_json: String = row.try_get("provenance_json")?;
            let parsed: serde_json::Value =
                serde_json::from_str(&provenance_json).unwrap_or_default();
            let sender = row
                .try_get::<Option<String>, _>("sender_id")?
                .unwrap_or_default();
            let ty = crate::telemetry_schema::canonical_type_name(
                &row.try_get::<String, _>("data_type")?,
            )
            .to_string();
            let payload = row
                .try_get::<Option<String>, _>("payload_json")?
                .unwrap_or_default();
            let mut cells = vec![
                next.to_string(),
                parsed["received_timestamp_ms"]
                    .as_i64()
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                row.try_get::<Option<i64>, _>("source_timestamp_ms")?
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                text_cell(&sender),
                text_cell(&ty),
                text_cell(&crate::over_range::export_values_json(
                    &row.try_get::<Option<String>, _>("values_json")?
                        .unwrap_or_default(),
                    row.try_get::<Option<i64>, _>("over_range").ok().flatten(),
                )),
                text_cell(&payload),
                row.try_get::<i64, _>("timestamp_ms")?.to_string(),
                text_cell(&provenance_json),
            ];
            if let Some(state) = provenance_state(&mut provenance) {
                cells.push(state.classify(&sender, &ty, Some(&payload)).to_owned());
            }
            csv.push_str(&cells.join(","));
            csv.push_str("\r\n");
        }
        return Ok((csv, next));
    }
    let over = over_range("telemetry").await;
    let table = if receipt {
        "main.telemetry"
    } else {
        "telemetry"
    };
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT id, timestamp_ms, source_timestamp_ms, sender_id, data_type, values_json, payload_json, {over} FROM {table} WHERE id > ? AND id <= ? ORDER BY id LIMIT ?")))
        .bind(last).bind(upper).bind(PAGE_SIZE).fetch_all(db).await?;
    let mut chunk = String::new();
    let mut next = last;
    for row in rows {
        next = row.try_get("id")?;
        let received: i64 = row.try_get("timestamp_ms")?;
        let source: Option<i64> = row.try_get("source_timestamp_ms")?;
        let sender: Option<String> = row.try_get("sender_id")?;
        let ty: String = row.try_get("data_type")?;
        // Pre-rename recordings export under the canonical type name.
        let ty = crate::telemetry_schema::canonical_type_name(&ty).to_string();
        let values: Option<String> = row.try_get::<Option<String>, _>("values_json")?.map(|v| {
            crate::over_range::export_values_json(
                &v,
                row.try_get::<Option<i64>, _>("over_range").ok().flatten(),
            )
        });
        let payload: Option<String> = row.try_get("payload_json")?;
        chunk.push_str(&format!(
            "{next},{received},{},{},{},{},{}",
            source.map(|s| s.to_string()).unwrap_or_default(),
            text_cell(sender.as_deref().unwrap_or("")),
            text_cell(&ty),
            text_cell(values.as_deref().unwrap_or("")),
            text_cell(payload.as_deref().unwrap_or(""))
        ));
        if let Some(state) = provenance_state(&mut provenance) {
            chunk.push(',');
            chunk.push_str(state.classify(
                sender.as_deref().unwrap_or(""),
                &ty,
                payload.as_deref(),
            ));
        }
        chunk.push_str("\r\n");
    }
    Ok((chunk, next))
}

fn provenance_state<'a>(provenance: &'a mut Option<&mut Provenance>) -> Option<&'a mut Provenance> {
    provenance.as_mut().map(|state| &mut **state)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct TestDirectory(pub PathBuf);
    impl TestDirectory {
        pub(crate) fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "gs-csv-test-{}-{}",
                std::process::id(),
                rand::random::<u128>()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) async fn export_state(root: &FsPath, allow: bool) -> Arc<AppState> {
        let mut state = crate::state::tests::test_app_state().await;
        crate::ensure_auth_sessions_table(&state.auth_db)
            .await
            .unwrap();
        let auth_path = root.join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::json!({
                "version":1, "anonymous":{"view_data":allow,"send_commands":false}, "users":[]
            })
            .to_string(),
        )
        .unwrap();
        let inner = Arc::get_mut(&mut state).unwrap();
        inner.placeholder_db_path = root.join("placeholder.db").to_string_lossy().into_owned();
        inner.auth = Arc::new(crate::auth::AuthManager::new(auth_path));
        state
    }

    #[tokio::test]
    async fn downloads_require_view_permission_without_exposing_files() {
        let root = TestDirectory::new();
        let state = export_state(&root.0, false).await;
        for response in [
            list(State(state.clone()), HeaderMap::new()).await,
            download(
                State(state),
                HeaderMap::new(),
                Path("groundstation_recording_1.db".into()),
            )
            .await,
        ] {
            assert!(matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ));
        }
        assert!(!root.0.join("groundstation_recording_1.db").exists());
    }

    #[tokio::test]
    async fn lists_sessions_and_downloads_a_finite_csv_snapshot() {
        let root = TestDirectory::new();
        let id = "groundstation_recording_2026-09-16_12-00-00_000.db";
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
            .await
            .unwrap();
        sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(10,'RAW')")
            .execute(&db)
            .await
            .unwrap();
        let state = export_state(&root.0, true).await;
        let response = list(State(state.clone()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let entries: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["id"], id);
        let response = download(State(state.clone()), HeaderMap::new(), Path(id.into())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/csv; charset=utf-8"
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(
            response.headers()[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .contains(".csv")
        );
        // A live recording can keep writing, but the download must terminate.
        sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(20,'LATER')")
            .execute(&db)
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let csv = std::str::from_utf8(&body).unwrap();
        assert!(csv.starts_with(HEADER));
        assert!(csv.contains("RAW"));
        assert!(!csv.contains("LATER"));
        assert_eq!(
            download(State(state), HeaderMap::new(), Path("../auth.json".into()))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        db.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_and_missing_recordings_are_rejected() {
        let root = TestDirectory::new();
        let id = "groundstation_recording_1.db";
        std::os::unix::fs::symlink(root.0.join("auth.json"), root.0.join(id)).unwrap();
        assert_eq!(
            recording_path(&root.0, id).await.unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            recording_path(&root.0, "groundstation_recording_2.db")
                .await
                .unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn filenames_cannot_escape_recordings_or_select_other_databases() {
        assert!(valid_id(
            "groundstation_recording_2026-09-16_12-34-56_789.db"
        ));
        for id in [
            "../auth.db",
            "groundstation.db",
            "groundstation_recording_../auth.db",
            "groundstation_recording_.db",
            "groundstation_recording_1.db-wal",
        ] {
            assert!(!valid_id(id), "{id}");
        }
    }
    #[test]
    fn csv_escapes_quotes_newlines_and_spreadsheet_formulas() {
        assert_eq!(text_cell("a,\"b\"\nc"), "\"a,\"\"b\"\"\nc\"");
        assert_eq!(text_cell("=SUM(A1)"), "\"\x27=SUM(A1)\"");
        assert_eq!(text_cell("[0.001,-570,null]"), "\"[0.001,-570,null]\"");
    }
    #[tokio::test]
    async fn chamber_pressure_export_preserves_units_channels_and_both_clocks() {
        let db = crate::telemetry_db::open_in_memory_telemetry_db()
            .await
            .unwrap();
        for (kind, value) in [
            ("COMBUSTION_CHAMBER_PRESSURE", "[1000.0]"),
            ("COMBUSTION_CHAMBER_VOLTAGE", "[5.0]"),
        ] {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(123456,98765,'DAQ',?,?,'[0,1,2,3]')")
                .bind(kind).bind(value).execute(&db).await.unwrap();
        }
        let (csv, _) = csv_page(&db, 0, 2, None).await.unwrap();
        assert!(csv.contains("123456,98765"));
        assert!(csv.contains("DAQ"));
        assert!(csv.contains("COMBUSTION_CHAMBER_PRESSURE"));
        assert!(csv.contains("COMBUSTION_CHAMBER_VOLTAGE"));
        assert!(csv.contains("[1000.0]"));
        assert!(csv.contains("[5.0]"));
        db.close().await;
    }

    #[tokio::test]
    async fn nullable_metadata_and_empty_recordings_export_cleanly() {
        let db = crate::telemetry_db::open_in_memory_telemetry_db()
            .await
            .unwrap();
        assert_eq!(csv_page(&db, 0, 0, None).await.unwrap(), (String::new(), 0));
        sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(42,'RAW')")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            csv_page(&db, 0, 1, None).await.unwrap().0,
            "1,42,,\"\",\"RAW\",\"\",\"\"\r\n"
        );
    }
    #[tokio::test]
    async fn exports_all_senders_and_types_without_decimation_or_calibration() {
        let db = crate::telemetry_db::open_in_memory_telemetry_db()
            .await
            .unwrap();
        for i in 1..=515i64 {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(?,?,?,?,?,?)")
                .bind(i).bind(if i == 1 { None } else { Some(i*10) }).bind(if i%2 == 0 { "DAQ" } else { "FC" })
                .bind(if i%2 == 0 { "KG1000" } else { "BAROMETER" }).bind("[0.001,-570,null]").bind("[1,2,3]").execute(&db).await.unwrap();
        }
        let (first, id) = csv_page(&db, 0, 514, None).await.unwrap();
        assert_eq!(id, 512);
        assert_eq!(first.lines().count(), 512);
        assert!(first.starts_with("1,1,,\"FC\",\"BAROMETER\",\"[0.001,-570,null]\""));
        let (last, id) = csv_page(&db, id, 514, None).await.unwrap();
        assert_eq!(id, 514);
        assert_eq!(last.lines().count(), 2);
        assert!(csv_page(&db, id, 514, None).await.unwrap().0.is_empty());
    }

    async fn download_csv(root: &FsPath, id: &str, rows: &[(&str, &str, Option<&str>)]) -> String {
        let (db, _) = crate::telemetry_db::open_telemetry_db(&root.join(id))
            .await
            .unwrap();
        for (sender, kind, payload) in rows {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(10,?,?,'[1.0]',?)")
                .bind(sender).bind(kind).bind(payload).execute(&db).await.unwrap();
        }
        db.close().await;
        let state = export_state(root, true).await;
        let response = download(State(state), HeaderMap::new(), Path(id.into())).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn integrated_ground_test_export_adds_a_trailing_provenance_column() {
        let root = TestDirectory::new();
        let csv = download_csv(
            &root.0,
            "groundstation_recording_2026-11-19_12-00-00_000.db",
            &[
                (
                    "GS",
                    "GS_STATION_MODE",
                    Some(r#"{"mode":"integrated_ground_test"}"#),
                ),
                ("GS", "GS_IGT", Some(r#"{"fc_mode":"ready"}"#)),
                ("FC", "FLIGHT_STATE", None),
                ("FC", "IMU_DATA", None),
                ("GS", "GS_IGT", Some(r#"{"fc_mode":"sim"}"#)),
                ("FC", "SIM_SAMPLE", None),
                ("FC", "FLIGHT_STATE", None),
                ("VB", "FLIGHT_STATE", None),
                ("FC", "IMU_DATA", None),
                ("GS", "GS_IGT", Some(r#"{"fc_mode":"done"}"#)),
                ("FC", "FLIGHT_STATE", None),
            ],
        )
        .await;
        let lines: Vec<&str> = csv.split("\r\n").filter(|l| !l.is_empty()).collect();
        assert_eq!(lines[0], format!("{},data_provenance", HEADER.trim_end()));
        let provenance: Vec<&str> = lines[1..]
            .iter()
            .map(|l| l.rsplit(',').next().unwrap())
            .collect();
        assert_eq!(
            provenance,
            [
                "ground_station",
                "ground_station",
                "real",
                "real",
                "ground_station",
                "simulated",
                "simulated",
                "real",
                "real",
                "ground_station",
                "real",
            ]
        );
    }

    #[tokio::test]
    async fn other_recordings_keep_the_old_header_byte_for_byte() {
        let root = TestDirectory::new();
        for (index, mode) in ["normal", "test_fire"].into_iter().enumerate() {
            let payload = format!(r#"{{"mode":"{mode}"}}"#);
            let csv = download_csv(
                &root.0,
                &format!("groundstation_recording_2026-11-19_12-00-0{index}_000.db"),
                &[
                    ("GS", "GS_STATION_MODE", Some(&payload)),
                    ("FC", "SIM_SAMPLE", None),
                ],
            )
            .await;
            assert!(csv.starts_with(HEADER), "{mode}");
            assert!(!csv.contains("data_provenance"));
            assert!(
                csv.lines().nth(2).unwrap().ends_with("\"\""),
                "no trailing column: {csv}"
            );
        }
        // A recording from before the GS_STATION_MODE row: old header too.
        let csv = download_csv(
            &root.0,
            "groundstation_recording_2026-11-19_12-00-09_000.db",
            &[("FC", "IMU_DATA", None)],
        )
        .await;
        assert!(csv.starts_with(HEADER));
        assert!(!csv.contains("data_provenance"));
    }
}
