//! Recent telemetry history: bounded display history and NDJSON streaming.

use super::*;

/// Extracts the numeric telemetry payload from either the newer JSON column or the legacy blob.
pub(super) fn values_from_row(row: &sqlx::sqlite::SqliteRow) -> Vec<Option<f32>> {
    let values_from_json = row
        .try_get::<Option<String>, _>("values_json")
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Option<f64>>>(&raw).ok());
    if let Some(values) = values_from_json
        && !values.is_empty()
    {
        return values.into_iter().map(|v| v.map(|n| n as f32)).collect();
    }

    if let Ok(raw) = row.try_get::<Option<String>, _>("payload_json")
        && let Some(raw) = raw
        && let Ok(bytes) = serde_json::from_str::<Vec<u8>>(&raw)
        && bytes.len().is_multiple_of(4)
        && !bytes.is_empty()
    {
        let mut out = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.as_chunks::<4>().0.iter() {
            let arr = [chunk[0], chunk[1], chunk[2], chunk[3]];
            out.push(Some(f32::from_le_bytes(arr)));
        }
        return out;
    }

    Vec::new()
}
/// Recorded values with load-cell rows written before `volts_from_id` (the
/// DAQ legacy raw scale) converted to ADC-pin volts.
/// The row's over-range masks (over_range column; (0, 0) when absent).
pub(super) fn over_range_from_row(row: &sqlx::sqlite::SqliteRow) -> (u32, u32) {
    crate::over_range::unpack(row.try_get::<Option<i64>, _>("over_range").ok().flatten())
}
pub(super) fn recorded_values_from_row(
    row: &sqlx::sqlite::SqliteRow,
    volts_from_id: i64,
) -> Vec<Option<f32>> {
    let mut values = values_from_row(row);
    if row
        .try_get::<i64, _>("id")
        .is_ok_and(|id| id < volts_from_id)
    {
        let data_type = row.try_get::<String, _>("data_type").unwrap_or_default();
        let payload = row
            .try_get::<Option<String>, _>("payload_json")
            .ok()
            .flatten();
        loadcell::legacy_loadcell_row_to_volts(&data_type, payload.as_deref(), &mut values);
    }
    values
}
/// Returns the flattened channel value at `idx` when present.
pub(super) fn value_at(values: &[Option<f32>], idx: usize) -> Option<f32> {
    values.get(idx).copied().flatten()
}
/// Buckets recent telemetry so the reseed endpoint returns a bounded UI-friendly payload.
pub(super) fn compact_recent_rows(rows: Vec<TelemetryRow>, cutoff: i64) -> Vec<TelemetryRow> {
    let mut by_bucket: HashMap<(String, String, i64), TelemetryRow> = HashMap::new();
    for row in rows {
        if row.timestamp_ms < cutoff {
            continue;
        }
        // Keep the newest row for each sender/data-type bucket so reconnect reseeds stay compact.
        let bucket = row.timestamp_ms.div_euclid(RECENT_BUCKET_MS);
        by_bucket.insert((row.data_type.clone(), row.sender_id.clone(), bucket), row);
    }

    let mut rows: Vec<TelemetryRow> = by_bucket.into_values().collect();
    rows.sort_by(|a, b| {
        a.timestamp_ms
            .cmp(&b.timestamp_ms)
            .then_with(|| a.sender_id.cmp(&b.sender_id))
            .then_with(|| a.data_type.cmp(&b.data_type))
    });
    rows
}
#[derive(Default, Deserialize)]
pub(super) struct RecentDisplayParams {
    #[serde(default)]
    pub(super) display: bool,
    pub(super) max_rows: Option<usize>,
}
/// Display-only envelope: balanced history keeps every active stream's newest
/// sample and each bucket's extrema. Recording/export rows are never changed.
pub(super) fn bounded_display_history(
    rows: Vec<TelemetryRow>,
    max_rows: usize,
) -> Vec<TelemetryRow> {
    let mut streams: HashMap<(String, String), Vec<TelemetryRow>> = HashMap::new();
    for row in rows {
        streams
            .entry((row.sender_id.clone(), row.data_type.clone()))
            .or_default()
            .push(row);
    }
    let mut streams: Vec<_> = streams.into_values().collect();
    // If an adversarial runtime schema alone exceeds the entire envelope,
    // retain its newest streams. Normal applications preserve all streams.
    streams.sort_by_key(|rows| std::cmp::Reverse(rows.last().map(|row| row.timestamp_ms)));
    streams.truncate(max_rows);
    let per_stream = (max_rows / streams.len().max(1)).max(1);
    let mut output = Vec::with_capacity(max_rows);
    for mut stream in streams {
        stream.sort_by_key(|row| row.timestamp_ms);
        if stream.len() <= per_stream {
            output.extend(stream);
            continue;
        }
        if per_stream == 1 {
            output.push(stream.pop().unwrap());
            continue;
        }
        let count = stream.len();
        let mut selected = std::collections::BTreeSet::from([0, count - 1]);
        let buckets = (per_stream.saturating_sub(2) / 2).max(1);
        if per_stream > 2 {
            for bucket in 0..buckets {
                let start = 1 + bucket * (count - 2) / buckets;
                let end = 1 + (bucket + 1) * (count - 2) / buckets;
                let value = |row: &TelemetryRow| {
                    row.values
                        .iter()
                        .flatten()
                        .copied()
                        .find(|v| v.is_finite())
                        .unwrap_or(0.0)
                };
                if let Some((index, _)) = stream[start..end]
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| value(a).total_cmp(&value(b)))
                {
                    selected.insert(start + index);
                }
                if selected.len() < per_stream
                    && let Some((index, _)) = stream[start..end]
                        .iter()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| value(a).total_cmp(&value(b)))
                {
                    selected.insert(start + index);
                }
            }
        }
        output.extend(
            stream
                .into_iter()
                .enumerate()
                .filter_map(|(index, row)| selected.contains(&index).then_some(row)),
        );
    }
    output.sort_by_key(|row| row.timestamp_ms);
    output
}
pub(super) fn recent_rows_for_request(
    rows: Vec<TelemetryRow>,
    cutoff: i64,
    params: &RecentDisplayParams,
) -> Vec<TelemetryRow> {
    let rows = compact_recent_rows(rows, cutoff);
    if params.display {
        bounded_display_history(rows, params.max_rows.unwrap_or(12_000).clamp(512, 20_000))
    } else {
        rows
    }
}
/// Returns the recent telemetry window, preferring the in-memory cache to cover DB write lag.
pub(super) async fn get_recent(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<RecentDisplayParams>,
) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    if wants_ndjson(&headers) && !params.display {
        return stream_recent_rows_response(state).await;
    }

    let cache_snapshot = state.recent_telemetry_snapshot();
    let latest_cache_ts = cache_snapshot.last().map(|r| r.timestamp_ms);
    let oldest_cache_ts = cache_snapshot.first().map(|r| r.timestamp_ms);

    if let Some(now_ms) = latest_cache_ts {
        let cutoff = now_ms.saturating_sub(RECENT_HISTORY_MS);
        let cache_covers_window =
            oldest_cache_ts.is_some_and(|oldest| oldest <= cutoff + RECENT_BUCKET_MS);
        if cache_covers_window {
            let rows = recalibrate_recent_rows(&state, cache_snapshot);
            return Json(recent_rows_for_request(rows, cutoff, &params)).into_response();
        }

        let db_end_ms = oldest_cache_ts.unwrap_or(now_ms).saturating_sub(1);
        // Merge the persisted prefix with the live cache so reconnects can see just-written data.
        let mut merged_rows = if db_end_ms >= cutoff {
            load_recent_rows_from_db(&state, cutoff, db_end_ms).await
        } else {
            Vec::new()
        };
        merged_rows.extend(
            cache_snapshot
                .into_iter()
                .filter(|row| row.timestamp_ms >= cutoff && row.timestamp_ms <= now_ms),
        );
        let rows = recalibrate_recent_rows(&state, merged_rows);
        return Json(recent_rows_for_request(rows, cutoff, &params)).into_response();
    }

    let db = state.telemetry_read_pool();
    let Some(now_ms) =
        sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(timestamp_ms) FROM telemetry")
            .fetch_one(&db)
            .await
            .ok()
            .flatten()
    else {
        return Json(Vec::<TelemetryRow>::new()).into_response();
    };
    let cutoff = now_ms.saturating_sub(RECENT_HISTORY_MS);
    let rows = load_recent_rows_from_db(&state, cutoff, now_ms).await;
    Json(recent_rows_for_request(
        recalibrate_recent_rows(&state, rows),
        cutoff,
        &params,
    ))
    .into_response()
}
pub(super) fn history_calibration(state: &AppState) -> loadcell::HistoryCalibration {
    let cfg = state.loadcell_calibration.lock().unwrap().clone();
    let targets = state.fill_targets_snapshot();
    let flight = *state.state.lock().unwrap();
    loadcell::HistoryCalibration::new(cfg, &targets, flight)
}
pub(super) fn recalibrate_recent_rows(
    state: &AppState,
    mut rows: Vec<TelemetryRow>,
) -> Vec<TelemetryRow> {
    rows.sort_by_key(|row| row.timestamp_ms);
    let mut replay = history_calibration(state);
    rows.into_iter()
        .flat_map(|row| replay.project(row))
        .collect()
}
pub(super) async fn stream_recent_rows_response(state: Arc<AppState>) -> Response {
    let cache_snapshot = state.recent_telemetry_snapshot();
    let latest_cache_ts = cache_snapshot.last().map(|r| r.timestamp_ms);
    let oldest_cache_ts = cache_snapshot.first().map(|r| r.timestamp_ms);

    let now_ms = if let Some(now_ms) = latest_cache_ts {
        now_ms
    } else {
        let db = state.telemetry_read_pool();
        if let Some(now_ms) =
            sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(timestamp_ms) FROM telemetry")
                .fetch_one(&db)
                .await
                .ok()
                .flatten()
        {
            now_ms
        } else {
            return (
                [(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
                Body::empty(),
            )
                .into_response();
        }
    };

    let cutoff = now_ms.saturating_sub(RECENT_HISTORY_MS);
    let cache_covers_window = latest_cache_ts.is_some()
        && oldest_cache_ts.is_some_and(|oldest| oldest <= cutoff + RECENT_BUCKET_MS);
    let db_end_ms = if cache_covers_window {
        None
    } else {
        oldest_cache_ts
            .and_then(|ts| ts.checked_sub(1))
            .or(Some(now_ms))
            .filter(|end_ms| *end_ms >= cutoff)
    };

    let state_for_task = Arc::clone(&state);
    let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
    let mut replay = history_calibration(&state);
    tokio::spawn(async move {
        if let Some(end_ms) = db_end_ms {
            let db = state_for_task.telemetry_read_pool();
            let volts_from_id = crate::telemetry_db::loadcell_volts_from_id(&db).await;
            // Page by page: the connection goes back to the pool before a
            // page is sent, so a slow client holds no database connection
            // (and no read snapshot that keeps the WAL from checkpointing).
            let mut after = (cutoff, i64::MIN);
            loop {
                let page = sqlx::query(
                    r#"
                    SELECT
                        id,
                        timestamp_ms,
                        source_timestamp_ms,
                        data_type,
                        sender_id,
                        values_json,
                        payload_json,
                        over_range
                    FROM telemetry
                    WHERE timestamp_ms >= ? AND timestamp_ms <= ?
                      AND (timestamp_ms > ? OR id > ?)
                    ORDER BY timestamp_ms ASC, id ASC
                    LIMIT ?
                    "#,
                )
                .bind(after.0)
                .bind(end_ms)
                .bind(after.0)
                .bind(after.1)
                .bind(RECENT_STREAM_PAGE_ROWS)
                .fetch_all(&db)
                .await
                .unwrap_or_default();
                let full = page.len() as i64 == RECENT_STREAM_PAGE_ROWS;
                for row in page {
                    after = (row.get::<i64, _>("timestamp_ms"), row.get::<i64, _>("id"));
                    let telemetry_row = TelemetryRow {
                        timestamp_ms: row.get::<i64, _>("timestamp_ms"),
                        data_type: crate::telemetry_schema::canonical_type_name(
                            &row.get::<String, _>("data_type"),
                        )
                        .to_string(),
                        sender_id: row.get::<String, _>("sender_id"),
                        values: recorded_values_from_row(&row, volts_from_id),
                        over_range: over_range_from_row(&row).0,
                        over_range_low: over_range_from_row(&row).1,
                    };
                    crate::telemetry_provenance::note(
                        &telemetry_row,
                        row.get::<Option<i64>, _>("source_timestamp_ms")
                            .and_then(|source| {
                                crate::telemetry_provenance::canonical_source(
                                    source,
                                    crate::telemetry_task::procedure_clock::timestamp_ms(),
                                )
                            }),
                    );
                    for row in replay.project(telemetry_row) {
                        if send_ndjson_row(&tx, &row).await.is_err() {
                            return;
                        }
                    }
                }
                if !full {
                    break;
                }
            }
        }

        for row in cache_snapshot {
            if row.timestamp_ms < cutoff || row.timestamp_ms > now_ms {
                continue;
            }
            for row in replay.project(row) {
                if send_ndjson_row(&tx, &row).await.is_err() {
                    return;
                }
            }
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<Vec<u8>, Infallible>(chunk), rx))
    });

    (
        [(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")],
        Body::from_stream(body_stream),
    )
        .into_response()
}
/// Rows per database page of a streamed reseed.
pub(super) const RECENT_STREAM_PAGE_ROWS: i64 = 2_000;
pub(super) async fn send_ndjson_row(
    tx: &mpsc::Sender<Vec<u8>>,
    row: &TelemetryRow,
) -> Result<(), ()> {
    let Ok(mut bytes) = serde_json::to_vec(row) else {
        return Ok(());
    };
    bytes.push(b'\n');
    tx.send(bytes).await.map_err(|_| ())
}
/// Loads telemetry rows for a bounded time range directly from SQLite.
pub(super) async fn load_recent_rows_from_db(
    state: &Arc<AppState>,
    start_ms: i64,
    end_ms: i64,
) -> Vec<TelemetryRow> {
    if end_ms < start_ms {
        return Vec::new();
    }

    let db = state.telemetry_read_pool();
    let volts_from_id = crate::telemetry_db::loadcell_volts_from_id(&db).await;
    let rows_db = sqlx::query(
        r#"
        SELECT
            id,
            timestamp_ms,
            source_timestamp_ms,
            data_type,
            sender_id,
            values_json,
            payload_json,
            over_range
        FROM telemetry
        WHERE timestamp_ms BETWEEN ? AND ?
        ORDER BY timestamp_ms ASC
        "#,
    )
    .bind(start_ms)
    .bind(end_ms)
    .fetch_all(&db)
    .await
    .unwrap_or_default();

    let mut out = Vec::with_capacity(rows_db.len());
    for row in rows_db {
        let telemetry_row = TelemetryRow {
            timestamp_ms: row.get::<i64, _>("timestamp_ms"),
            data_type: crate::telemetry_schema::canonical_type_name(
                &row.get::<String, _>("data_type"),
            )
            .to_string(),
            sender_id: row.get::<String, _>("sender_id"),
            values: recorded_values_from_row(&row, volts_from_id),
            over_range: over_range_from_row(&row).0,
            over_range_low: over_range_from_row(&row).1,
        };
        crate::telemetry_provenance::note(
            &telemetry_row,
            row.get::<Option<i64>, _>("source_timestamp_ms")
                .and_then(|source| {
                    crate::telemetry_provenance::canonical_source(
                        source,
                        crate::telemetry_task::procedure_clock::timestamp_ms(),
                    )
                }),
        );
        out.push(telemetry_row);
    }
    out
}
