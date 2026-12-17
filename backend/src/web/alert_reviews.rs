//! Shared reviews of individual alert occurrences: who acknowledged or
//! dismissed which occurrence, and when. A review is an audit row and a hint to
//! every viewer. It sends no command and changes no condition, protection or
//! board state: an acknowledged active condition stays active and visible.
//!
//! A review names the version it acknowledged: the record's `change` counter
//! the viewer was shown. A request for an older version is refused, and a
//! review covers its record only while that counter is unchanged, so an
//! escalation nobody has seen is never covered (no wall-clock comparison).
//! Each review also keeps the station run (snapshot authority) it was made in.
//! Only reviews from the current run count: after a restart a restored Unknown
//! row needs a fresh acknowledgement, while the earlier rows stay as history.
use super::*;
use crate::alert_conditions::{ConditionState, Record};
use serde_json::json;
use sqlx::SqlitePool;

/// The two reviews a viewer can share. Acknowledge applies to a condition that
/// is active or not confirmed since a restart (Unknown); Dismiss removes a
/// resolved condition from every viewer's list.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    Acknowledge,
    Dismiss,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Self::Acknowledge => "acknowledge",
            Self::Dismiss => "dismiss",
        }
    }
}

/// The permission a signed-in account needs to acknowledge or dismiss: the
/// Actions permission (`send_commands`), as for `POST /api/alerts/ack`. Board
/// outages also need an administrator. Reading the reviews needs only
/// [`READ_PERMISSION`]. Change it here only.
pub(super) const REVIEW_PERMISSION: Permission = Permission::SendCommands;
/// Reading the shared reviews: any viewer.
const READ_PERMISSION: Permission = Permission::ViewData;
const ACTIONS_REQUIRED: &str =
    "Only accounts with the Actions permission can acknowledge or dismiss alerts for every viewer.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    authority: String,
    occurrence_id: String,
    action: Action,
    /// The record's `change` the viewer was shown. Required: a request
    /// without it (an older client) is refused.
    change: Option<u64>,
}

const CHANGED: &str = "This alert changed. Check it again before acknowledging.";

#[derive(Serialize, sqlx::FromRow, PartialEq, Debug)]
struct Review {
    run_authority: String,
    authority: String,
    occurrence_id: String,
    source: String,
    action: String,
    change: i64,
    reviewed_by: String,
    reviewed_at_ms: i64,
}

fn refuse(status: StatusCode, code: &str, reason: &str) -> Response {
    (status, Json(json!({"code":code, "reason":reason}))).into_response()
}

fn storage_failure(_: sqlx::Error) -> Response {
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "audit_unavailable",
        "The review record is unavailable.",
    )
}

/// One review row per occurrence version (`change`), so the first reviewer of
/// each version is kept. Rows of the earlier table without a version stay as
/// history only (reviews count only in their own station run anyway).
pub(crate) async fn initialize(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS alert_occurrence_change_reviews (
        run_authority TEXT NOT NULL, authority TEXT NOT NULL,
        occurrence_id TEXT NOT NULL, action TEXT NOT NULL, change INTEGER NOT NULL,
        source TEXT NOT NULL, condition_key TEXT NOT NULL,
        reviewed_at_ms INTEGER NOT NULL, reviewed_by TEXT NOT NULL,
        PRIMARY KEY (run_authority, authority, occurrence_id, action, change))",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// A board outage row (its own `board_offline:` key, or an error the station
/// names as that outage) keeps the administrator rule of the disconnection note.
fn board_outage(record: &Record) -> bool {
    record.key.starts_with("board_offline:")
        || record
            .cause_id
            .as_deref()
            .is_some_and(|cause| cause.starts_with("board_offline:"))
}

/// Who may share a review: a signed-in account under [`REVIEW_PERMISSION`].
/// Anonymous access has no name to record.
fn reviewer(user: &crate::auth::AuthPrincipal) -> Option<&str> {
    user.username
        .as_deref()
        .filter(|name| !name.is_empty() && !user.anonymous)
}

fn may_review(user: &crate::auth::AuthPrincipal) -> bool {
    reviewer(user).is_some() && (user.is_admin() || user.permissions.allows(REVIEW_PERMISSION))
}

async fn reviews_for(
    pool: &SqlitePool,
    run: &str,
    records: &[Record],
) -> Result<Vec<Review>, sqlx::Error> {
    let mut found = Vec::new();
    for record in records {
        let rows: Vec<Review> = sqlx::query_as(
            "SELECT run_authority, authority, occurrence_id, source, action, change, reviewed_by,
            reviewed_at_ms FROM alert_occurrence_change_reviews
            WHERE run_authority = ? AND authority = ? AND occurrence_id = ?
            ORDER BY action, change",
        )
        .bind(run)
        .bind(&record.authority)
        .bind(&record.occurrence_id)
        .fetch_all(pool)
        .await?;
        found.extend(rows);
    }
    Ok(found)
}

/// `GET /api/alerts/reviews`: the shared reviews of the occurrences in the
/// current condition snapshot made in the current station run, and whether this
/// caller may add one.
pub(super) async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let user = match authorize_headers(&state, &headers, READ_PERMISSION).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let snapshot = state.alert_conditions.snapshot();
    let reviews = match reviews_for(&state.auth_db, &snapshot.authority, &snapshot.records).await {
        Ok(reviews) => reviews,
        Err(error) => return storage_failure(error),
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "version":1,
            "can_review":may_review(&user),
            "can_review_outages":may_review(&user) && user.is_admin(),
            "reviews":reviews,
        })),
    )
        .into_response()
}

/// `POST /api/alerts/reviews`: record one review of one current occurrence.
/// Repeating it for the same version keeps the first reviewer and station
/// time; a request for an older version is refused (409 `occurrence_changed`).
pub(super) async fn review(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Selection>,
) -> Response {
    let user = match authorize_headers(&state, &headers, READ_PERMISSION).await {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(name) = reviewer(&user) else {
        return refuse(
            StatusCode::FORBIDDEN,
            "sign_in_required",
            "Sign in to acknowledge or dismiss for every viewer.",
        );
    };
    if !may_review(&user) {
        return refuse(StatusCode::FORBIDDEN, "actions_required", ACTIONS_REQUIRED);
    }
    let snapshot = state.alert_conditions.snapshot();
    let run = snapshot.authority;
    let Some(record) = snapshot
        .records
        .into_iter()
        .find(|r| r.authority == body.authority && r.occurrence_id == body.occurrence_id)
    else {
        return refuse(
            StatusCode::CONFLICT,
            "occurrence_changed",
            "This alert is no longer listed by the station.",
        );
    };
    // The version the viewer saw must be the current one (fail closed: an
    // older client sends none). Otherwise nothing is stored.
    if body.change != Some(record.change) {
        return refuse(StatusCode::CONFLICT, "occurrence_changed", CHANGED);
    }
    match (body.action, record.state) {
        (Action::Acknowledge, ConditionState::Resolved) => {
            return refuse(
                StatusCode::CONFLICT,
                "already_resolved",
                "This condition has resolved. Dismiss it instead.",
            );
        }
        (Action::Dismiss, ConditionState::Active | ConditionState::Unknown) => {
            return refuse(
                StatusCode::CONFLICT,
                "still_active",
                "Only a resolved condition can be dismissed. Acknowledge it instead.",
            );
        }
        _ => {}
    }
    if body.action == Action::Acknowledge && board_outage(&record) && !user.is_admin() {
        return refuse(
            StatusCode::FORBIDDEN,
            "admin_required",
            "Administrator access is required to acknowledge a board outage.",
        );
    }
    let insert = sqlx::query(
        "INSERT INTO alert_occurrence_change_reviews
        (run_authority, authority, occurrence_id, action, change, source, condition_key,
        reviewed_at_ms, reviewed_by) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(run_authority, authority, occurrence_id, action, change) DO NOTHING",
    )
    .bind(&run)
    .bind(&record.authority)
    .bind(&record.occurrence_id)
    .bind(body.action.wire())
    .bind(record.change as i64)
    .bind(&record.source)
    .bind(&record.key)
    .bind(super::alerts::now_ms_i64())
    .bind(name)
    .execute(&state.auth_db)
    .await;
    match insert {
        Ok(result) if result.rows_affected() > 0 => {
            let _ = state.alert_reviews_tx.send(());
        }
        Ok(_) => {}
        Err(error) => return storage_failure(error),
    }
    let saved: Option<Review> = match sqlx::query_as(
        "SELECT run_authority, authority, occurrence_id, source, action, change, reviewed_by,
        reviewed_at_ms FROM alert_occurrence_change_reviews
        WHERE run_authority = ? AND authority = ? AND occurrence_id = ? AND action = ?
        AND change = ?",
    )
    .bind(&run)
    .bind(&record.authority)
    .bind(&record.occurrence_id)
    .bind(body.action.wire())
    .bind(record.change as i64)
    .fetch_optional(&state.auth_db)
    .await
    {
        Ok(saved) => saved,
        Err(error) => return storage_failure(error),
    };
    match saved {
        Some(review) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"review":review})),
        )
            .into_response(),
        None => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "audit_unavailable",
            "The review record is unavailable.",
        ),
    }
}
