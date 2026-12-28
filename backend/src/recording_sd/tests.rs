use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use axum::{body::Body, http::Request};
use tower::ServiceExt;
async fn json_body(response: Response) -> serde_json::Value {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}
#[tokio::test]
async fn import_http_preserves_originals_and_replay_export_resolve_actual_firmware_csv() {
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    std::fs::write(root.0.join("auth.json"),serde_json::json!({"anonymous":{"view_data":true},"users":[{"username":"sd-admin","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true}}]}).to_string()).unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms)VALUES(?,'sd-admin','session',1,0,0,9999999999999)").bind(crate::auth::session_row_key("sd-token")).execute(&state.auth_db).await.unwrap();
    let source = "groundstation_recording_123.db";
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(source))
        .await
        .unwrap();
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(1700000005000,1700000000000,'LOADCELL_50_WEIGHT_KG','DAQ','[9]','[1,2]')").execute(&db).await.unwrap();
    db.close().await;
    let before = std::fs::read(root.0.join(source)).unwrap();
    let app = crate::recording_export::routes().with_state(state.clone());
    let csv = include_str!("../test-fixtures/sd-recovery-current-firmware.csv");
    let body = serde_json::json!({"filename":"golden.csv","manifest":serde_json::from_str::<serde_json::Value>(include_str!("../test-fixtures/sd-recovery-manifest.json")).unwrap()});
    let forbidden = app
        .clone()
        .oneshot(
            Request::post(format!("/api/recordings/{source}/sd/imports"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    let initialized = json_body(
        app.clone()
            .oneshot(
                Request::post(format!("/api/recordings/{source}/sd/imports"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer sd-token")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let token = initialized["upload_id"].as_str().unwrap();
    let chunks = futures::stream::iter(vec![
        Ok::<_, std::io::Error>(csv[..40].to_owned()),
        Ok(csv[40..].to_owned()),
    ]);
    let imported = json_body(
        app.clone()
            .oneshot(
                Request::put(format!("/api/recordings/{source}/sd/imports/{token}"))
                    .header("authorization", "Bearer sd-token")
                    .body(Body::from_stream(chunks))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let recovered = imported["recording"].as_str().unwrap();
    assert_eq!(
        imported["summary"]["network_suppressed_in_resolved_view"],
        1
    );
    assert_eq!(std::fs::read(root.0.join(source)).unwrap(), before);
    let read = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(root.0.join(recovered))
                .read_only(true),
        )
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT values_json FROM main.telemetry")
            .fetch_one(&read)
            .await
            .unwrap(),
        "[9]"
    );
    assert!(
        bundle_provenance(&read, 1).await.is_err(),
        "Provenance respects remaining portable bundle budget before accumulating source arrays"
    );
    read.close().await;
    let snapshot = json_body(
        app.clone()
            .oneshot(
                Request::get(format!("/api/recordings/{recovered}/replay"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(snapshot["start_ms"], 1700000000000i64);
    assert_eq!(snapshot["upper_id"], 1);
    let window=json_body(app.clone().oneshot(Request::get(format!("/api/recordings/{recovered}/replay/window?upper_id=1&after_id=0&start_ms=1700000000000&end_ms=1700000000010&types=%5B%22LOADCELL_50_WEIGHT_KG%22%5D")).body(Body::empty()).unwrap()).await.unwrap()).await;
    assert_eq!(window["rows"][0]["values"][0], -2.5);
    assert_eq!(window["rows"][0]["sender_id"], "DAQ");
    assert_eq!(window["rows"][0]["valid_until_ms"], 1700000000000i64);
    let bundle = json_body(
        app.clone()
            .oneshot(
                Request::get(format!("/api/recordings/{recovered}/replay/export"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(bundle["samples"][0]["values"][0], -2.5);
    assert_eq!(
        bundle["sd_provenance"]["imports"][0]["manifest"]["boot_id"],
        "verified-golden-boot"
    );
    assert_eq!(
        bundle["sd_provenance"]["raw_unresolved_samples"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        bundle["sd_provenance"]["sample_provenance"][0]["provenance"]["received_timestamp_ms"]
            .is_null()
    );
    let catalog = json_body(
        app.clone()
            .oneshot(
                Request::get(format!("/api/recordings/{recovered}/sd/sources"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(catalog["sources"][0]["filename"], "golden.csv");
    let sha = imported["summary"]["import"]["file_sha256"]
        .as_str()
        .unwrap();
    let raw = app
        .clone()
        .oneshot(
            Request::get(format!("/api/recordings/{recovered}/sd/sources/{sha}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(raw.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(raw.into_body(), 100000)
            .await
            .unwrap()
            .as_ref(),
        csv.as_bytes()
    );
    assert!(!root.0.join(format!(".sd-import-{token}")).exists());
    for failure in ["oversize", "interrupted", "corrupt", "cancel"] {
        let prepared = json_body(
            app.clone()
                .oneshot(
                    Request::post(format!("/api/recordings/{source}/sd/imports"))
                        .header("content-type", "application/json")
                        .header("authorization", "Bearer sd-token")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let upload = prepared["upload_id"].as_str().unwrap();
        let url = format!("/api/recordings/{source}/sd/imports/{upload}");
        let request = match failure {
            "oversize" => Request::put(url)
                .header("content-length", "999999999999")
                .body(Body::empty()),
            "interrupted" => {
                Request::put(url).body(Body::from_stream(futures::stream::iter(vec![Err::<
                    String,
                    _,
                >(
                    std::io::Error::other("client disconnected"),
                )])))
            }
            "corrupt" => Request::put(url).body(Body::from("PK-not-a-CSV")),
            _ => Request::delete(url).body(Body::empty()),
        }
        .unwrap();
        let (mut parts, body) = request.into_parts();
        parts
            .headers
            .insert("authorization", "Bearer sd-token".parse().unwrap());
        let response = app
            .clone()
            .oneshot(Request::from_parts(parts, body))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            match failure {
                "oversize" => StatusCode::PAYLOAD_TOO_LARGE,
                "interrupted" => StatusCode::BAD_REQUEST,
                "corrupt" => StatusCode::UNPROCESSABLE_ENTITY,
                _ => StatusCode::NO_CONTENT,
            }
        );
        assert!(!root.0.join(format!(".sd-import-{upload}")).exists());
        assert_eq!(std::fs::read(root.0.join(source)).unwrap(), before);
    }
    let prepared = json_body(
        app.clone()
            .oneshot(
                Request::post(format!("/api/recordings/{source}/sd/imports"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer sd-token")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap(),
    )
    .await;
    let pending_token = prepared["upload_id"].as_str().unwrap().to_owned();
    let pending_path = format!("/api/recordings/{source}/sd/imports/{pending_token}");
    let blocked = tokio::spawn(
        app.clone().oneshot(
            Request::put(pending_path.clone())
                .header("authorization", "Bearer sd-token")
                .body(Body::from_stream(futures::stream::pending::<
                    Result<String, std::io::Error>,
                >()))
                .unwrap(),
        ),
    );
    let mut registered = false;
    for _ in 0..200 {
        if cancellations().lock().unwrap().contains_key(&pending_token) {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        registered,
        "Streaming request must register cancellation before waiting for CSV bytes"
    );
    let canceled = app
        .clone()
        .oneshot(
            Request::delete(pending_path)
                .header("authorization", "Bearer sd-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(canceled.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), blocked)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert!(!root.0.join(format!(".sd-import-{pending_token}")).exists());
    assert_eq!(std::fs::read(root.0.join(source)).unwrap(), before);
    let csv = app
        .oneshot(
            Request::get(format!("/api/recordings/{recovered}/csv"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(csv.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(csv.into_body(), 100000).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("-2.5"));
}
#[tokio::test]
async fn unauthorized_import_rejected_before_path_or_worker() {
    let root = TestDirectory::new();
    let state = export_state(&root.0, false).await;
    let response = init(
        State(state),
        HeaderMap::new(),
        Path("../../escape".into()),
        Json(ManifestRequest {
            filename: "x.csv".into(),
            manifest: serde_json::json!({}),
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
#[tokio::test]
async fn streaming_limits_and_enospc_cleanup_are_bounded() {
    struct FullWriter;
    impl tokio::io::AsyncWrite for FullWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::from_raw_os_error(libc::ENOSPC)))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }
    let root = TestDirectory::new();
    let directory = root.0.join("stage");
    std::fs::create_dir(&directory).unwrap();
    {
        let _guard = StageGuard(directory.clone());
        std::fs::write(directory.join("partial.csv"), "partial").unwrap();
        let error = copy_stream(Body::from("bytes"), &mut FullWriter, 100, None)
            .await
            .unwrap_err();
        assert_eq!(error.status(), StatusCode::INSUFFICIENT_STORAGE);
    }
    assert!(!directory.exists());
    let error = copy_stream(
        Body::from_stream(futures::stream::iter(vec![
            Ok::<_, std::io::Error>("123"),
            Ok("456"),
        ])),
        &mut tokio::io::sink(),
        4,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.status(), StatusCode::PAYLOAD_TOO_LARGE);
}
