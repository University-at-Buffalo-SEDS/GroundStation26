use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request as HttpRequest;
use serde_json::{Value, json};
use tower::ServiceExt;

#[tokio::test]
async fn only_a_stream_manager_can_list_the_selected_captures_closed_camera_segments() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let app = crate::recording_export::tests::export_state(&root.0, true).await;
    let access = json!({"anonymous":{"view_data":true},"users":[
        {"username":"editor","roles":["stream_master"],"permissions":{"view_data":true},
         "password":{"salt_b64":"","hash_b64":""}}]});
    std::fs::write(root.0.join("auth.json"), access.to_string()).unwrap();
    let session = format!("test-{}", rand::random::<u64>());
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,'editor','session',1,0,0,9999999999999)")
        .bind(crate::auth::session_row_key(&&session)).execute(&app.auth_db).await.unwrap();
    let id = "event.manual.desk.db";
    let folder = root.0.join("recordings/events/manual/desk");
    let file = "2024-01-01_09-00-00-000000.mp4";
    let start = crate::recording_bundle_media::segment_name_ms(file).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("recording.db"), []).unwrap();
    let manifest = json!({"format":"gs-event-capture","version":1,"id":id,"event_type":"manual",
        "title":"Desk","label":"Desk","event_start_ms":start,"event_end_ms":start+30000,
        "window_start_ms":start,"window_end_ms":start+30000,"pre_roll_s":0,"post_roll_s":0,
        "station_mode":"normal","versions":{},"rows":{},"pre_roll_truncated":false,
        "source_segments":[],"saved_at_ms":start+45000});
    std::fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
    let media = crate::media::studio::test_state(app, &root.0);
    for (camera, name, time) in [
        ("desk", file, start + 15000),
        ("program", file, start + 20000),
        ("other", "2024-01-01_08-00-00-000000.mp4", start - 3590000),
        ("unfinished", file, 0),
        ("unknown-time", file, start + 7 * 86400000),
    ] {
        let dir = media.recordings.join(camera);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, b"invented closed clip").unwrap();
        if time > 0 {
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(time as u64))
                .unwrap();
        }
    }
    let router = routes().with_state(media);
    let get = |user: bool, recording: &str, query: &str| {
        let mut request =
            HttpRequest::builder().uri(format!("/api/recordings/{recording}/replay/video{query}"));
        if user {
            request = request.header("authorization", format!("Bearer {session}"));
        }
        router.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    assert_eq!(
        get(false, id, "").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let reply = get(true, id, "").await.unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    let index: Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), 64000).await.unwrap()).unwrap();
    assert_eq!(index["recording"], id);
    let clips = index["clips"].as_array().unwrap();
    assert_eq!(clips.len(), 2);
    assert!(
        clips
            .iter()
            .all(|c| c["role"] == "camera" && c["start_ms"] == start)
    );
    assert_eq!(clips[0]["end_ms"], start + 15000);
    assert!(clips.iter().all(|c| c.get("url").is_none()));
    let at_boundary = format!("?start_ms={}&end_ms={}", start + 15000, start + 15000);
    let response = get(true, id, &at_boundary).await.unwrap();
    let narrowed: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 64000).await.unwrap()).unwrap();
    assert_eq!(narrowed["clips"].as_array().unwrap().len(), 1);
    assert_eq!(narrowed["clips"][0]["stream"], "program");
    assert_eq!(narrowed["clips"][0]["start_ms"], start);
    let response = get(true, id, "?start_ms=10&end_ms=9").await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let empty = get(true, id, "?start_ms=1&end_ms=2").await.unwrap();
    let empty: Value =
        serde_json::from_slice(&to_bytes(empty.into_body(), 64000).await.unwrap()).unwrap();
    assert_eq!(empty["clips"], json!([]));
    let mut declared = manifest.clone();
    declared["details"] = json!({"recorded_program_files":[{"stream":"program","file":file},{"stream":"missing","file":file}]});
    std::fs::write(folder.join("manifest.json"), declared.to_string()).unwrap();
    let reply = get(true, id, "").await.unwrap();
    let marked: Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), 64000).await.unwrap()).unwrap();
    assert_eq!(marked["clips"].as_array().unwrap().len(), 2);
    assert_eq!(marked["clips"][0]["role"], "camera");
    assert_eq!(marked["clips"][1]["role"], "program");
    assert_eq!(
        get(true, "event.manual.missing.db", "")
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}
