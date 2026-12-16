//! Administrator notes about one observed disconnection. The alert registry is read-only here.
use super::*;
use crate::alert_conditions::{ConditionState, Key, Record};
use serde_json::json;
use sqlx::SqlitePool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    authority: String,
    occurrence_id: String,
    confirm: bool,
}

#[derive(Serialize, sqlx::FromRow)]
struct Acknowledgement {
    acknowledged_at_ms: i64,
    acknowledged_by: String,
}

fn refuse(status: StatusCode, code: &str, reason: &str) -> Response {
    (status, Json(json!({"code":code, "reason":reason}))).into_response()
}

fn storage_failure(_: sqlx::Error) -> Response {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "audit_unavailable",
        "The acknowledgement record is unavailable.",
    )
}

pub(crate) async fn initialize(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS board_disconnection_notes (
        authority TEXT NOT NULL, occurrence_id TEXT NOT NULL, source TEXT NOT NULL,
        acknowledged_at_ms INTEGER NOT NULL, acknowledged_by TEXT NOT NULL,
        PRIMARY KEY (authority, occurrence_id))",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Each board outage an administrator may review now: an active board_offline
/// row, or (with no such row) the tank pressure readout error that the station
/// links to its absent Valve Board. Both are self-linked targets in the snapshot.
fn active_disconnections(state: &AppState) -> Vec<Record> {
    let snapshot = state.alert_conditions.snapshot();
    snapshot
        .records
        .into_iter()
        .filter(|r| {
            let reviewable = match Key::from_wire(&r.key) {
                Some(Key::BoardOffline(_)) => r.state == ConditionState::Active,
                Some(Key::TankOverpressureProtectionDegraded) => {
                    matches!(r.state, ConditionState::Active | ConditionState::Unknown)
                }
                _ => false,
            };
            reviewable
                && snapshot.outage_ack_targets.iter().any(|target| {
                    target.condition_occurrence_id == r.occurrence_id
                        && target.outage_occurrence_id == r.occurrence_id
                        && target.outage_authority == r.authority
                })
        })
        .collect()
}

async fn existing(pool: &SqlitePool, row: &Record) -> Result<Option<Acknowledgement>, sqlx::Error> {
    sqlx::query_as(
        "SELECT acknowledged_at_ms, acknowledged_by FROM board_disconnection_notes
        WHERE authority = ? AND occurrence_id = ? AND source = ?",
    )
    .bind(&row.authority)
    .bind(&row.occurrence_id)
    .bind(&row.source)
    .fetch_optional(pool)
    .await
}

pub(super) async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let mut boards = Vec::new();
    for row in active_disconnections(&state) {
        let note = match existing(&state.auth_db, &row).await {
            Ok(note) => note,
            Err(err) => return storage_failure(err),
        };
        let label = Board::from_sender_id(&row.source)
            .map(|board| board.as_str())
            .unwrap_or(&row.source);
        boards.push(
            json!({"source":row.source,"label":label,"authority":row.authority,
            "occurrence_id":row.occurrence_id,"raised_at_ms":row.raised_at_ms,
            "connected":false,"message":row.message,"acknowledgement":note}),
        );
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"can_acknowledge":user.is_admin(),"boards":boards})),
    )
        .into_response()
}

pub(super) async fn acknowledge(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Selection>,
) -> Response {
    let user = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(name) = user
        .username
        .as_deref()
        .filter(|name| !name.is_empty() && user.is_admin())
    else {
        return refuse(
            StatusCode::FORBIDDEN,
            "admin_required",
            "Administrator access is required.",
        );
    };
    if !body.confirm {
        return refuse(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            "Confirm the board disconnection.",
        );
    }
    let Some(row) = active_disconnections(&state)
        .into_iter()
        .find(|r| r.authority == body.authority && r.occurrence_id == body.occurrence_id)
    else {
        return refuse(
            StatusCode::CONFLICT,
            "disconnection_changed",
            "This disconnection is no longer active.",
        );
    };
    // Idempotent requests preserve the original administrator and station time.
    let update = sqlx::query(
        "INSERT INTO board_disconnection_notes
        (authority, occurrence_id, source, acknowledged_at_ms, acknowledged_by)
        VALUES (?, ?, ?, ?, ?) ON CONFLICT(authority, occurrence_id) DO NOTHING",
    )
    .bind(&row.authority)
    .bind(&row.occurrence_id)
    .bind(&row.source)
    .bind(super::alerts::now_ms_i64())
    .bind(name)
    .execute(&state.auth_db)
    .await;
    match update {
        Ok(result) if result.rows_affected() > 0 => {
            let _ = state.disconnection_notes_tx.send(());
        }
        Ok(_) => {}
        Err(error) => return storage_failure(error),
    }
    let note = match existing(&state.auth_db, &row).await {
        Ok(Some(note)) => note,
        Ok(None) => {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "audit_unavailable",
                "The acknowledgement record is unavailable.",
            );
        }
        Err(err) => return storage_failure(err),
    };
    let is_current = active_disconnections(&state).iter().any(|current| {
        current.authority == row.authority && current.occurrence_id == row.occurrence_id
    });
    if !is_current {
        return refuse(
            StatusCode::CONFLICT,
            "disconnection_changed",
            "This disconnection is no longer active.",
        );
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "authority":row.authority, "occurrence_id":row.occurrence_id,
            "connected":false, "acknowledgement":note
        })),
    )
        .into_response()
}
