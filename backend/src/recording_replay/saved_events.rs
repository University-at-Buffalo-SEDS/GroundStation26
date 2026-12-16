//! Read displayable event rows from one saved capture, using only its own database.
use super::*;
use crate::recording_store::RecordingId;

const DEFAULT_LIMIT: usize = 128;
const MAX_LIMIT: usize = 512;

#[derive(Default, Deserialize)]
pub struct EventQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    after_ms: Option<i64>,
    after_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Alert,
    Message,
}

impl Source {
    fn kind(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Message => "message",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Alert => "alerts",
            Self::Message => "messages",
        }
    }
}

struct HistoryPage {
    start: i64,
    end: i64,
    after: Option<(i64, Source, i64)>,
    limit: usize,
}

impl EventQuery {
    fn page(self) -> Option<HistoryPage> {
        let start = self.start_ms.unwrap_or(0);
        let end = self.end_ms.unwrap_or(i64::MAX);
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT);
        if start < 0 || end < start || !(1..=MAX_LIMIT).contains(&limit) {
            return None;
        }
        let after = match (self.after_ms, self.after_id) {
            (None, None) => None,
            (Some(ms), Some(id)) if (start..=end).contains(&ms) => {
                let (kind, raw) = id.split_once(':')?;
                let source = match kind {
                    "alert" => Source::Alert,
                    "message" => Source::Message,
                    _ => return None,
                };
                let row: i64 = raw.parse().ok()?;
                if raw != row.to_string() {
                    return None;
                }
                Some((ms, source, row))
            }
            _ => return None,
        };
        Some(HistoryPage {
            start,
            end,
            after,
            limit,
        })
    }
}

struct Event {
    ms: i64,
    source: Source,
    row: i64,
    label: String,
}

impl Event {
    fn id(&self) -> String {
        format!("{}:{}", self.source.kind(), self.row)
    }
}

async fn read_page(
    db: &SqlitePool,
    recording: &str,
    page: HistoryPage,
) -> Result<serde_json::Value, sqlx::Error> {
    let mut tx = db.begin().await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name IN ('alerts','messages')",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut events = Vec::new();
    for source in [Source::Alert, Source::Message] {
        if !tables.iter().any(|name| name == source.table()) {
            continue;
        }
        // Only these two fixed tables contribute text. Never select action fields or payloads.
        let sql = format!(
            "SELECT id,timestamp_ms,substr(message,1,512) AS label FROM {}
            WHERE timestamp_ms BETWEEN ?1 AND ?2 AND typeof(timestamp_ms)='integer'
            AND typeof(id)='integer' AND typeof(message)='text' AND trim(substr(message,1,512))!=''
            AND (?3 IS NULL OR (timestamp_ms,?4,id) > (?3,?5,?6))
            ORDER BY timestamp_ms,id LIMIT ?7",
            source.table()
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(page.start)
            .bind(page.end)
            .bind(page.after.map(|cursor| cursor.0))
            .bind(source.kind())
            .bind(page.after.map(|cursor| cursor.1.kind()))
            .bind(page.after.map(|cursor| cursor.2))
            .bind((page.limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await?;
        for row in rows {
            events.push(Event {
                ms: row.try_get("timestamp_ms")?,
                source,
                row: row.try_get("id")?,
                label: row.try_get("label")?,
            });
        }
    }
    tx.commit().await?;
    events.sort_unstable_by_key(|e| (e.ms, e.source, e.row));
    let has_more = events.len() > page.limit;
    events.truncate(page.limit);
    let next = events
        .last()
        .filter(|_| has_more)
        .map(|e| serde_json::json!({"after_ms":e.ms,"after_id":e.id()}));
    let events: Vec<_> = events
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "id":e.id(),"timestamp_ms":e.ms,"kind":e.source.kind(),
                "label":e.label,"provenance":e.source.table()
            })
        })
        .collect();
    Ok(serde_json::json!({"recording":recording,"events":events,"next":next}))
}

pub async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<EventQuery>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    if !matches!(
        RecordingId::parse(&id),
        Some(RecordingId::Event { file: None, .. })
    ) {
        return (StatusCode::NOT_FOUND, "Saved capture unavailable").into_response();
    }
    let Some(page) = query.page() else {
        return (
            StatusCode::BAD_REQUEST,
            "Invalid recorded event range or cursor",
        )
            .into_response();
    };
    let root = crate::recording_export::directory(&state);
    let db = match sources::open_recorded_file(&root, &id).await {
        Ok(db) => db,
        Err(status) => return (status, "Saved capture unavailable").into_response(),
    };
    match read_page(&db, &id, page).await {
        Ok(value) => super::json(value),
        Err(_) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Recorded events unreadable",
        )
            .into_response(),
    }
}
