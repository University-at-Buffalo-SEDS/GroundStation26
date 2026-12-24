use super::*;

const KEYS: &str = "/api/studio/obs-key";

#[tokio::test]
async fn obs_program_keys_are_issued_explicitly_and_only_to_stream_managers() {
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state, String::new());
    let (status, before) = call(app.clone(), "GET", KEYS, Some("administrator"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before, json!({"key_id": null}));
    let (status, _) = call(app.clone(), "POST", KEYS, Some("viewer"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, issued) = call(
        app.clone(),
        "POST",
        KEYS,
        Some("administrator"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let url = issued["program_url"].as_str().expect("clean OBS URL");
    assert!(url.starts_with("/api/media-assets/program?clean=1&ticket="));
    let (status, after) = call(app.clone(), "GET", KEYS, Some("administrator"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after, json!({"key_id": issued["key_id"]}));
    let (status, _) = call(app, "POST", KEYS, Some("administrator"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

async fn page_status(app: &axum::Router, url: &str) -> StatusCode {
    let request = Request::builder().uri(url).body(Body::empty()).unwrap();
    app.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn obs_program_keys_survive_restart_and_revoke_every_old_copy_on_rotation() {
    let root = TestDirectory::new();
    let mut state = station(&root.0).await;
    let db_path = root.0.join("obs-auth.db");
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true);
    let disk = sqlx::SqlitePool::connect_with(options.clone())
        .await
        .unwrap();
    crate::ensure_auth_sessions_table(&disk).await.unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) SELECT ?,?,?,1,0,'[]',0,9999999999999")
        .bind("administrator-token").bind("administrator").bind("session").execute(&disk).await.unwrap();
    Arc::get_mut(&mut state).unwrap().auth_db = disk;
    let app = crate::web::router(state.clone(), String::new());
    let (_, first) = call(
        app.clone(),
        "POST",
        KEYS,
        Some("administrator"),
        Some(json!({})),
    )
    .await;
    let url = first["program_url"].as_str().unwrap();
    assert_eq!(page_status(&app, url).await, StatusCode::OK);
    drop(app);
    state.auth_db.close().await;
    let mut restarted = station(&root.0).await;
    Arc::get_mut(&mut restarted).unwrap().auth_db =
        sqlx::SqlitePool::connect_with(options).await.unwrap();
    let app = crate::web::router(restarted.clone(), String::new());
    assert_eq!(page_status(&app, url).await, StatusCode::OK);
    let (status, next) = call(
        app.clone(),
        "POST",
        KEYS,
        Some("administrator"),
        Some(json!({"replace_key_id":first["key_id"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(page_status(&app, url).await, StatusCode::UNAUTHORIZED);
    let active = next["program_url"].as_str().unwrap();
    assert_eq!(page_status(&app, active).await, StatusCode::OK);
    let old_id = first["key_id"].as_str().unwrap();
    let (status, refusal) = call(
        app.clone(),
        "DELETE",
        &format!("{KEYS}/{old_id}"),
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refusal["code"], "obs_key_changed");
    let id = next["key_id"].as_str().unwrap();
    let (status, _) = call(
        app.clone(),
        "DELETE",
        &format!("{KEYS}/{id}"),
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page_status(&app, active).await, StatusCode::UNAUTHORIZED);
    let (status, after) = call(app, "GET", KEYS, Some("administrator"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after, json!({"key_id":null}));
}

#[tokio::test]
async fn obs_program_keys_cannot_open_private_preview_or_station_endpoints() {
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state, String::new());
    let (_, first) = call(
        app.clone(),
        "POST",
        KEYS,
        Some("administrator"),
        Some(json!({})),
    )
    .await;
    let url = first["program_url"].as_str().unwrap();
    let (_, token) = url.split_once("ticket=").unwrap();
    assert_eq!(
        page_status(&app, &format!("{url}&scene=preview")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        page_status(&app, &format!("{url}&source=private")).await,
        StatusCode::FORBIDDEN
    );
    for protected in ["/api/network_topology", KEYS, "/api/live_streams"] {
        let request = Request::builder()
            .uri(protected)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        page_status(
            &app,
            &format!("/api/media-assets/hls/arbitrary/index.m3u8?ticket={token}")
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
}
