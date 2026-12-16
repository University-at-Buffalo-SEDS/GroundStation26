//! Administrator notes about one observed disconnection. The alert registry is read-only here.
//! A note quiets its outage only in the station run (snapshot authority) it was
//! made in: after a restart the restored row alerts until a fresh note, and the
//! earlier note is listed as history only.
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
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('board_disconnection_notes')")
            .fetch_all(pool)
            .await?;
    let mut tx = pool.begin().await?;
    if !columns.is_empty() && !columns.iter().any(|c| c == "run_authority") {
        // Notes saved before runs were kept: each counts for the run that raised
        // its occurrence, so a restored row still needs a fresh note.
        sqlx::query("ALTER TABLE board_disconnection_notes RENAME TO board_disconnection_notes_v1")
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS board_disconnection_notes (
        run_authority TEXT NOT NULL, authority TEXT NOT NULL, occurrence_id TEXT NOT NULL,
        source TEXT NOT NULL, acknowledged_at_ms INTEGER NOT NULL, acknowledged_by TEXT NOT NULL,
        PRIMARY KEY (run_authority, authority, occurrence_id))",
    )
    .execute(&mut *tx)
    .await?;
    if !columns.is_empty() && !columns.iter().any(|c| c == "run_authority") {
        sqlx::query(
            "INSERT INTO board_disconnection_notes
            (run_authority, authority, occurrence_id, source, acknowledged_at_ms, acknowledged_by)
            SELECT authority, authority, occurrence_id, source, acknowledged_at_ms, acknowledged_by
            FROM board_disconnection_notes_v1",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("DROP TABLE board_disconnection_notes_v1")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

/// Each board outage an administrator may review now: an active board_offline
/// row, or (with no such row) the tank pressure readout error that the station
/// links to its absent Valve Board. Both are self-linked targets in the snapshot.
fn active_disconnections(state: &AppState) -> Vec<Record> {
    // The served view: a row that only says a board is not connected while
    // nothing needs it is no outage to review (alert_conditions::presence).
    let snapshot = state.alert_conditions.display_snapshot();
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

/// The note made in station run `run`; `earlier` instead gives the latest note
/// from an earlier run (history only).
async fn existing(
    pool: &SqlitePool,
    run: &str,
    row: &Record,
    earlier: bool,
) -> Result<Option<Acknowledgement>, sqlx::Error> {
    let query = if earlier {
        "SELECT acknowledged_at_ms, acknowledged_by FROM board_disconnection_notes
        WHERE run_authority <> ? AND authority = ? AND occurrence_id = ? AND source = ?
        ORDER BY acknowledged_at_ms DESC LIMIT 1"
    } else {
        "SELECT acknowledged_at_ms, acknowledged_by FROM board_disconnection_notes
        WHERE run_authority = ? AND authority = ? AND occurrence_id = ? AND source = ?"
    };
    sqlx::query_as(query)
        .bind(run)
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
    let run = state.alert_conditions.snapshot().authority;
    for row in active_disconnections(&state) {
        let note = match existing(&state.auth_db, &run, &row, false).await {
            Ok(note) => note,
            Err(err) => return storage_failure(err),
        };
        let earlier = match existing(&state.auth_db, &run, &row, true).await {
            Ok(note) => note,
            Err(err) => return storage_failure(err),
        };
        let label = Board::from_sender_id(&row.source)
            .map(|board| board.as_str())
            .unwrap_or(&row.source);
        boards.push(
            json!({"source":row.source,"label":label,"authority":row.authority,
            "occurrence_id":row.occurrence_id,"raised_at_ms":row.raised_at_ms,
            "connected":false,"message":row.message,"acknowledgement":note,
            "earlier_acknowledgement":earlier}),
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
    let run = state.alert_conditions.snapshot().authority;
    let update = sqlx::query(
        "INSERT INTO board_disconnection_notes
        (run_authority, authority, occurrence_id, source, acknowledged_at_ms, acknowledged_by)
        VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(run_authority, authority, occurrence_id) DO NOTHING",
    )
    .bind(&run)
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
    let note = match existing(&state.auth_db, &run, &row, false).await {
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
