//! Telemetry database batches, recording rotation and test-fire CSV export.

use super::*;

pub(super) async fn insert_db_batch_once(
    db: &sqlx::SqlitePool,
    writes: &[DbWrite],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    if writes
        .iter()
        .any(|w| matches!(w, DbWrite::Calibration { .. }))
    {
        sqlx::query("CREATE TABLE IF NOT EXISTS calibration_history (timestamp_ms INTEGER NOT NULL, sender_id TEXT NOT NULL, sensor_id TEXT NOT NULL, config_json TEXT NOT NULL, PRIMARY KEY(timestamp_ms,sender_id,sensor_id))").execute(&mut *tx).await?;
    }
    for write in writes {
        match write {
            DbWrite::Calibration {
                timestamp_ms,
                sender_id,
                sensor_id,
                config_json,
            } => {
                sqlx::query("INSERT OR REPLACE INTO calibration_history VALUES (?,?,?,?)")
                    .bind(timestamp_ms)
                    .bind(sender_id)
                    .bind(sensor_id)
                    .bind(config_json)
                    .execute(&mut *tx)
                    .await?;
            }
            DbWrite::FlightState {
                timestamp_ms,
                state_code,
            } => {
                sqlx::query("INSERT INTO flight_state (timestamp_ms, f_state) VALUES (?, ?)")
                    .bind(*timestamp_ms)
                    .bind(*state_code)
                    .execute(&mut *tx)
                    .await?;
            }
            DbWrite::FcPhase {
                timestamp_ms,
                f_state,
                mono_ms,
                boot_id,
                kind,
            } => {
                sqlx::query(crate::telemetry_db::FC_PHASE_REPORT_SCHEMA)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "INSERT INTO fc_phase_report (timestamp_ms, f_state, mono_ms, boot_id, kind) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(*timestamp_ms)
                .bind(*f_state)
                .bind(*mono_ms)
                .bind(boot_id.as_deref())
                .bind(*kind)
                .execute(&mut *tx)
                .await?;
            }
            DbWrite::Message {
                id,
                timestamp_ms,
                message,
                action_label,
                action_cmd,
            } => {
                sqlx::query(
                    "INSERT OR REPLACE INTO messages (id, timestamp_ms, message, action_label, action_cmd) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(*id as i64)
                .bind(*timestamp_ms)
                .bind(message.as_str())
                .bind(action_label.as_deref())
                .bind(action_cmd.as_deref())
                .execute(&mut *tx)
                .await?;
            }
            DbWrite::Telemetry {
                timestamp_ms,
                source_timestamp_ms,
                data_type,
                sender_id,
                values_json,
                payload_json,
            } => {
                // Over-range markers in the in-flight values_json become null
                // plus the packed `over_range` column (crate::over_range).
                let (values_json, over_range) =
                    crate::over_range::split_values_json(values_json.as_deref());
                if over_range.is_some() {
                    sqlx::query(
                        "INSERT INTO telemetry (timestamp_ms, source_timestamp_ms, data_type, sender_id, values_json, payload_json, over_range) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(*timestamp_ms)
                    .bind(*source_timestamp_ms)
                    .bind(data_type.as_str())
                    .bind(sender_id.as_str())
                    .bind(values_json.as_deref())
                    .bind(payload_json.as_str())
                    .bind(over_range)
                    .execute(&mut *tx)
                    .await?;
                    continue;
                }
                sqlx::query(
                    "INSERT INTO telemetry (timestamp_ms, source_timestamp_ms, data_type, sender_id, values_json, payload_json) VALUES (?, ?, ?, ?, ?, ?)",
                )
                    .bind(*timestamp_ms)
                    .bind(*source_timestamp_ms)
                    .bind(data_type.as_str())
                    .bind(sender_id.as_str())
                    .bind(values_json.as_deref())
                    .bind(payload_json.as_str())
                    .execute(&mut *tx)
                    .await?;
            }
            DbWrite::Alert {
                timestamp_ms,
                severity,
                message,
                condition,
            } => {
                sqlx::query(
                    "INSERT INTO alerts (timestamp_ms, severity, message, condition_json) VALUES (?, ?, ?, ?)",
                )
                .bind(*timestamp_ms)
                .bind(severity.as_str())
                .bind(message.as_str())
                .bind(condition.as_ref().map(|link|serde_json::to_string(link).expect("finite condition link")))
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await
}
pub(super) async fn insert_db_batch_with_retry(
    db: &sqlx::SqlitePool,
    writes: &[DbWrite],
) -> Result<(), sqlx::Error> {
    let mut delay = DB_RETRY_DELAY_MS;
    let mut last_err: Option<sqlx::Error> = None;

    for _ in 0..=DB_RETRIES {
        let result = insert_db_batch_once(db, writes).await;
        match result {
            Ok(_) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                delay = (delay * 2).min(1000);
            }
        }
    }

    Err(last_err.unwrap())
}
pub(super) async fn flush_recording_batch(
    active: Option<&sqlx::SqlitePool>,
    batch: &mut Vec<DbWrite>,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    if let Some(active) = active
        && let Err(e) = insert_db_batch_with_retry(active, batch).await
    {
        eprintln!("DB insert failed after retry; preserving batch for retry: {e}");
        return false;
    }
    batch.clear();
    true
}
pub(super) async fn rotate_placeholder_db(state: &Arc<AppState>, mode: RecordingMode) {
    let old_pool = state.telemetry_db_pool();
    let old_path = state.telemetry_db_path();
    if old_path != "sqlite::memory:" {
        close_and_finalize_sqlite(old_pool, &old_path).await;
        delete_empty_recording_if_needed(&old_path).await;
    } else {
        old_pool.close().await;
    }
    match open_in_memory_telemetry_db().await {
        Ok(db) => {
            state.replace_telemetry_db(db, "sqlite::memory:".to_string());
            state
                .set_recording_status(RecordingStatusMsg::new(RecordingModeWire::from(mode), None));
        }
        Err(err) => {
            emit_warning(
                state,
                format!("Failed to reopen in-memory telemetry DB: {err}"),
            );
        }
    }
}
pub(super) async fn delete_empty_recording_if_needed(db_path: &str) -> bool {
    match delete_sqlite_if_empty(db_path).await {
        Ok(true) => {
            log::info!("deleted empty recording db={db_path}");
            true
        }
        Ok(false) => false,
        Err(err) => {
            log::error!("failed checking empty recording db {db_path}: {err}");
            false
        }
    }
}
pub(super) async fn clear_telemetry_tables(db: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    for stmt in [
        "DELETE FROM telemetry",
        "DELETE FROM alerts",
        "DELETE FROM flight_state",
        "DELETE FROM messages",
    ] {
        sqlx::query(stmt).execute(db).await?;
    }
    Ok(())
}
pub(super) async fn export_test_fire_csv_if_enabled(state: &Arc<AppState>, db_path: &str) {
    // The integrated ground test fires the motor on the stand: its GSE CSV
    // is exported as in a test fire.
    if !crate::runtime_mode::is_test_fire_or_igt() {
        return;
    }
    let csv_path = test_fire_csv::csv_path_for_db_path(db_path);
    let calibration = state.loadcell_calibration.lock().unwrap().clone();
    match test_fire_csv::export_recording_csv(db_path, &csv_path, &calibration).await {
        Ok(()) => log::info!("exported test-fire csv {}", csv_path.display()),
        Err(err) => log::error!(
            "failed exporting test-fire csv for {}: {err}",
            csv_path.display()
        ),
    }
}
pub(super) async fn queue_db_write(
    state: &AppState,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    write: DbWrite,
) {
    let _ = db_overflow;
    match db_tx.try_send(DbQueueItem::Write(write)) {
        Ok(()) => {}
        Err(TrySendError::Full(DbQueueItem::Write(write))) => {
            if db_tx.send(DbQueueItem::Write(write)).await.is_err() {
                emit_warning(state, "Warning: telemetry DB worker stopped unexpectedly");
            }
        }
        Err(TrySendError::Full(
            DbQueueItem::Control(_) | DbQueueItem::EnsureRecording(_) | DbQueueItem::Condition(_),
        )) => {
            emit_warning(
                state,
                "Warning: telemetry DB worker control queue backpressured",
            );
        }
        Err(TrySendError::Closed(_)) => {
            emit_warning(state, "Warning: telemetry DB worker stopped unexpectedly");
        }
    }
}
