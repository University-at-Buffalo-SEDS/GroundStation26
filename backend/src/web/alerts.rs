//! Alerts, alert history, boards and warning/error emission.

use super::*;

#[derive(Deserialize)]
pub(super) struct HistoryParams {
    // /api/history?minutes=20  (defaults to 20 if not provided)
    pub(super) minutes: Option<u64>,
}
/// NEW: /api/alerts – returns warnings + errors from `alerts` table
/// Query param: `minutes` (optional, defaults to 20)
pub(super) async fn get_alert_conditions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.alert_conditions.display_snapshot()).into_response()
}
pub(super) async fn get_alerts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HistoryParams>,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let minutes = params.minutes.unwrap_or(20);
    let db = state.telemetry_read_pool();
    let latest_db_ts: Option<i64> = sqlx::query_scalar("SELECT MAX(timestamp_ms) FROM alerts")
        .fetch_one(&db)
        .await
        .ok()
        .flatten();
    let cache_snapshot = state.recent_alerts_snapshot();
    let latest_cache_ts = cache_snapshot.iter().map(|a| a.timestamp_ms).max();

    let now_ms = match (latest_db_ts, latest_cache_ts) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return Json(Vec::<AlertDto>::new()).into_response(),
    };
    // Operator-cleared history stays hidden after reseeds and restarts.
    let cutoff = (now_ms - (minutes as i64) * 60_000).max(
        state
            .alert_ack_state_snapshot()
            .history_cleared_through_ms
            .saturating_add(1),
    );

    let cols = sqlx::query("PRAGMA table_info(alerts)")
        .fetch_all(&db)
        .await
        .unwrap_or_default();
    let query = if cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "condition_json")
    {
        "SELECT timestamp_ms,severity,message,condition_json FROM alerts WHERE timestamp_ms BETWEEN ? AND ? ORDER BY timestamp_ms DESC"
    } else {
        "SELECT timestamp_ms,severity,message,NULL AS condition_json FROM alerts WHERE timestamp_ms BETWEEN ? AND ? ORDER BY timestamp_ms DESC"
    };
    let alerts_db = sqlx::query(query)
        .bind(cutoff)
        .bind(now_ms)
        .fetch_all(&db)
        .await
        .unwrap_or_default();

    let mut alerts: Vec<AlertDto> = alerts_db
        .into_iter()
        .map(|row| AlertDto {
            timestamp_ms: row.get::<i64, _>("timestamp_ms"),
            severity: row.get::<String, _>("severity"),
            message: row.get::<String, _>("message"),
            condition: row
                .get::<Option<String>, _>("condition_json")
                .and_then(|json| serde_json::from_str(&json).ok()),
        })
        .collect();

    for alert in cache_snapshot {
        if alert.timestamp_ms < cutoff || alert.timestamp_ms > now_ms {
            continue;
        }
        alerts.push(alert);
    }

    alerts.sort_by_key(|alert| std::cmp::Reverse(alert.timestamp_ms));
    alerts.dedup_by(|a, b| {
        a.timestamp_ms == b.timestamp_ms
            && a.severity == b.severity
            && a.message == b.message
            && a.condition == b.condition
    });

    Json(alerts).into_response()
}
pub(super) async fn post_alert_ack(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<AlertAckRequest>,
) -> impl IntoResponse {
    // Acknowledging for every viewer needs the Actions permission, as a
    // shared review does (alert_reviews::REVIEW_PERMISSION).
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.is_admin()
        && !principal
            .permissions
            .allows(super::alert_reviews::REVIEW_PERMISSION)
    {
        return (
            StatusCode::FORBIDDEN,
            "Only accounts with the Actions permission can acknowledge alerts for every viewer.",
        )
            .into_response();
    }
    let ack = state.acknowledge_alerts_through(body.warning_timestamp_ms, body.error_timestamp_ms);
    crate::alert_history::save_acks(&state).await;
    Json(ack).into_response()
}
#[derive(Deserialize)]
pub(super) struct AlertHistoryClearRequest {
    #[serde(default)]
    pub(super) confirm: bool,
}
/// Clears resolved conditions and older warning/error events for every viewer.
/// Active conditions, board Abort latches and abort history are not touched.
pub(super) async fn post_alert_history_clear(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<AlertHistoryClearRequest>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    let user = match principal.username {
        Some(name) if !principal.anonymous && !name.is_empty() => name,
        _ => {
            return (StatusCode::FORBIDDEN, "Sign in to clear alert history").into_response();
        }
    };
    if !body.confirm {
        return (
            StatusCode::BAD_REQUEST,
            "Confirm before clearing alert history",
        )
            .into_response();
    }
    match crate::alert_history::clear(&state, user).await {
        Ok(entry) => Json(entry).into_response(),
        Err((status, message)) => (status, message).into_response(),
    }
}
pub(super) async fn get_alert_history_clears(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    match crate::alert_history::recent_entries(&state).await {
        Ok(entries) => Json(entries).into_response(),
        Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    }
}
pub(super) async fn get_boards(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let now_ms = now_ms_i64().max(0) as u64;
    let msg = state.board_status_snapshot(now_ms);
    Json(msg).into_response()
}
/// Helper: current timestamp in ms (i64) for warnings/errors/etc.
pub(super) fn now_ms_i64() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}
pub(super) fn spawn_alert_insert(
    state: &AppState,
    timestamp_ms: i64,
    severity: &'static str,
    message: String,
    condition: Option<crate::alert_conditions::ConditionLink>,
) {
    state.cache_recent_alert(AlertDto {
        timestamp_ms,
        severity: severity.to_string(),
        message: message.clone(),
        condition: condition.clone(),
    });
    if let Err(err) = state
        .db_queue_tx
        .try_send(DbQueueItem::Write(DbWrite::Alert {
            timestamp_ms,
            severity: severity.to_string(),
            message,
            condition,
        }))
    {
        log::warn!("failed to queue {severity} alert DB write: {err}");
    }
}
/// PUBLIC HELPERS — can be called from *any thread* that has &AppState
///
/// Example usage from anywhere:
///     emit_warning(&app_state, "GPS fix lost");
///     emit_error(&app_state, "Main valve stuck closed");
///
/// If you only have Arc<AppState>, just pass `&*arc` or `arc.as_ref()`.
pub fn emit_warning<S: Into<String>>(state: &AppState, message: S) {
    emit_warning_linked(state, message, None);
}
pub fn emit_warning_linked<S: Into<String>>(
    state: &AppState,
    message: S,
    condition: Option<crate::alert_conditions::ConditionLink>,
) {
    let msg_string = message.into();
    let timestamp = now_ms_i64();

    // 1) Broadcast to frontend immediately
    let ws_msg = WarningMsg {
        timestamp_ms: timestamp,
        message: msg_string.clone(),
        condition: condition.clone(),
    };
    let _ = state.warnings_tx.send(ws_msg);

    // 2) Insert into DB asynchronously (tracked for graceful shutdown)
    spawn_alert_insert(state, timestamp, "warning", msg_string, condition);
}
/// Log a warning to the DB without sending it to the frontend.
#[allow(dead_code)]
pub fn emit_warning_db_only<S: Into<String>>(state: &AppState, message: S) {
    let msg_string = message.into();
    let timestamp = now_ms_i64();

    // Insert into DB asynchronously (tracked for graceful shutdown)
    spawn_alert_insert(state, timestamp, "warning", msg_string, None);
}
pub(crate) fn persist_message_db_only(state: &AppState, message: String) {
    let timestamp_ms = now_ms_i64();
    let id = state.next_message_id.fetch_add(1, Ordering::Relaxed) + 1;
    if let Err(err) = state
        .db_queue_tx
        .try_send(DbQueueItem::Write(DbWrite::Message {
            id,
            timestamp_ms,
            message,
            action_label: None,
            action_cmd: None,
        }))
    {
        log::warn!("failed to queue notification DB write: {err}");
    }
}
/// Like `persist_message_db_only`, for audit rows that must not be lost:
/// waits (up to 30 s) for room in the database queue instead of dropping
/// the row when the queue is busy.
pub(crate) async fn persist_message_db_waiting(state: &AppState, message: String) {
    let timestamp_ms = now_ms_i64();
    let id = state.next_message_id.fetch_add(1, Ordering::Relaxed) + 1;
    let item = DbQueueItem::Write(DbWrite::Message {
        id,
        timestamp_ms,
        message,
        action_label: None,
        action_cmd: None,
    });
    if let Err(err) = state
        .db_queue_tx
        .send_timeout(item, std::time::Duration::from_secs(30))
        .await
    {
        log::error!("audit row not stored: the database queue stayed full or closed: {err}");
    }
}
/// Sends a frontend notification while persisting the event in the DB without creating a warning alert.
pub fn emit_notification_warning<S: Into<String>>(state: &AppState, message: S) {
    let msg_string = message.into();
    state.add_temporary_notification(msg_string.clone());
    persist_message_db_only(state, msg_string);
}
pub fn emit_error<S: Into<String>>(state: &AppState, message: S) {
    emit_error_linked(state, message, None);
}
pub fn emit_error_linked<S: Into<String>>(
    state: &AppState,
    message: S,
    condition: Option<crate::alert_conditions::ConditionLink>,
) {
    emit_error_linked_at(state, now_ms_i64(), message, condition);
}
/// A deferred typed receipt keeps its original event time when restore finishes.
pub fn emit_error_linked_at<S: Into<String>>(
    state: &AppState,
    timestamp: i64,
    message: S,
    condition: Option<crate::alert_conditions::ConditionLink>,
) {
    let msg_string = message.into();

    // 1) Broadcast to frontend immediately
    let ws_msg = ErrorMsg {
        timestamp_ms: timestamp,
        message: msg_string.clone(),
        condition: condition.clone(),
    };
    let _ = state.errors_tx.send(ws_msg);

    // 2) Insert into DB asynchronously (tracked for graceful shutdown)
    spawn_alert_insert(state, timestamp, "error", msg_string, condition);
}
