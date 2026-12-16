use crate::recording_export::tests::{TestDirectory, export_state};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tower::ServiceExt;

const ID: &str = "event.manual.gallery.db";

async fn read(app: &axum::Router, id: &str, query: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(format!("/api/recordings/{id}/replay/events{query}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    if status != StatusCode::OK {
        return (status, Value::Null);
    }
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = to_bytes(response.into_body(), 32768).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn archive(root: &TestDirectory, name: &str) -> sqlx::SqlitePool {
    let folder = root.0.join("recordings/events/manual").join(name);
    std::fs::create_dir_all(&folder).unwrap();
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(folder.join("recording.db"))
                .create_if_missing(true),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn saved_event_pages_keep_coincident_rows_and_only_recorded_display_fields() {
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    let app = crate::recording_export::routes().with_state(state);
    let db = archive(&root, "gallery").await;
    sqlx::raw_sql("CREATE TABLE alerts(id INTEGER PRIMARY KEY,timestamp_ms INTEGER,message TEXT);
        CREATE TABLE messages(id INTEGER PRIMARY KEY,timestamp_ms INTEGER,message TEXT,extra TEXT);
        INSERT INTO alerts VALUES(2,100,'Gallery opened'),(10,100,'Caption repeated'),(11,101,'');
        INSERT INTO messages VALUES(2,100,'Caption repeated','not a display field'),(7,102,'Closing note',NULL),
        (8,NULL,'No clock',NULL),(9,103,NULL,NULL);")
        .execute(&db).await.unwrap();
    db.close().await;
    let other = archive(&root, "other").await;
    sqlx::raw_sql(
        "CREATE TABLE messages(id INTEGER PRIMARY KEY,timestamp_ms INTEGER,message TEXT);
        INSERT INTO messages VALUES(1,100,'Different recording');",
    )
    .execute(&other)
    .await
    .unwrap();
    other.close().await;

    let saved_db = root.0.join("recordings/events/manual/gallery/recording.db");
    let original = std::fs::read(&saved_db).unwrap();
    let (status, first) = read(&app, ID, "?start_ms=100&end_ms=102&limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        first,
        json!({"recording":ID,"events":[{"id":"alert:2","timestamp_ms":100,"kind":"alert","label":"Gallery opened","provenance":"alerts"}],"next":{"after_ms":100,"after_id":"alert:2"}})
    );
    let (_, next) = read(
        &app,
        ID,
        "?start_ms=100&end_ms=102&after_ms=100&after_id=alert:2&limit=2",
    )
    .await;
    assert_eq!(next["events"][0]["id"], "alert:10");
    assert_eq!(
        next["events"][1],
        json!({"id":"message:2","timestamp_ms":100,"kind":"message","label":"Caption repeated","provenance":"messages"})
    );
    assert_eq!(next["next"], json!({"after_ms":100,"after_id":"message:2"}));
    let (_, last) = read(
        &app,
        ID,
        "?start_ms=100&end_ms=102&after_ms=100&after_id=message:2",
    )
    .await;
    assert_eq!(last["events"].as_array().unwrap().len(), 1);
    assert_eq!(last["events"][0]["id"], "message:7");
    assert!(last["next"].is_null());
    let (_, empty) = read(&app, ID, "?start_ms=103&end_ms=104").await;
    assert_eq!(empty, json!({"recording":ID,"events":[],"next":null}));
    let (_, whole) = read(&app, ID, "").await;
    assert_eq!(whole["events"].as_array().unwrap().len(), 4);
    let (_, other) = read(&app, "event.manual.other.db", "").await;
    assert_eq!(other["events"].as_array().unwrap().len(), 1);
    assert_eq!(other["events"][0]["label"], "Different recording");
    assert_eq!(std::fs::read(saved_db).unwrap(), original);
}

#[tokio::test]
async fn saved_events_distinguish_absent_history_and_refuse_invalid_reads() {
    let root = TestDirectory::new();
    let db = archive(&root, "gallery").await;
    sqlx::query("CREATE TABLE unrelated(id INTEGER)")
        .execute(&db)
        .await
        .unwrap();
    let denied = crate::recording_export::routes().with_state(export_state(&root.0, false).await);
    assert!(matches!(
        read(&denied, ID, "").await.0,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    let app = crate::recording_export::routes().with_state(export_state(&root.0, true).await);
    assert_eq!(
        read(&app, ID, "").await.1,
        json!({"recording":ID,"events":[],"next":null})
    );
    assert_eq!(
        read(&app, "event.manual.unknown.db", "").await.0,
        StatusCode::NOT_FOUND
    );
    for id in [
        "rolling.segment_100.db",
        "event.manual.gallery.extra.db",
        "range.100.200",
    ] {
        assert_eq!(read(&app, id, "").await.0, StatusCode::NOT_FOUND);
    }
    for query in [
        "?start_ms=9&end_ms=8",
        "?limit=0",
        "?after_ms=100",
        "?after_id=alert:2",
        "?after_ms=100&after_id=alert:x",
        "?start_ms=600&after_ms=100&after_id=alert:2",
    ] {
        assert_eq!(read(&app, ID, query).await.0, StatusCode::BAD_REQUEST);
    }
    sqlx::query("CREATE TABLE alerts(id INTEGER PRIMARY KEY)")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(read(&app, ID, "").await.0, StatusCode::UNPROCESSABLE_ENTITY);
}
