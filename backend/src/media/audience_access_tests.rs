//! The clean OBS source key and its child tickets at the media routes.
use super::*;
use crate::contract_fixtures::{call, station};
use crate::recording_export::tests::TestDirectory;
use serde_json::json;

const KEYS: &str = "/api/studio/obs-key";

/// Media routes over a station whose HLS relay serves a one-line playlist.
async fn fixture(root: &std::path::Path) -> (Arc<MediaState>, Router) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let playlist = Router::new().route(
            "/{id}/{file}",
            get(|| async { "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n" }),
        );
        axum::serve(listener, playlist).await.unwrap();
    });
    let mut state =
        crate::media::media_state(station(root).await, String::new(), Default::default());
    state.hls_url = format!("http://{relay}");
    // No camera relay, and the presentation and models stay in the test's directory.
    state.api_url = "http://127.0.0.1:9".into();
    state.models = root.join("models");
    state.recordings = root.join("video");
    let state = Arc::new(state);
    let routes = Router::new()
        .merge(super::super::routes())
        .merge(obs_keys::routes())
        .merge(crate::media::recorded_vehicle::routes())
        .merge(crate::media::transcoding::routes())
        .with_state(state.clone());
    (state, routes)
}

async fn get_path(routes: &Router, path: &str) -> (StatusCode, String) {
    let request = axum::http::Request::builder()
        .uri(path)
        .body(axum::body::Body::empty())
        .unwrap();
    let response = tower::ServiceExt::oneshot(routes.clone(), request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn issue(routes: &Router, body: serde_json::Value) -> (String, String) {
    let (status, issued) = call(
        routes.clone(),
        "POST",
        KEYS,
        Some("administrator"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let url = issued["program_url"].as_str().unwrap();
    let (_, key) = url.split_once("ticket=").unwrap();
    (
        issued["key_id"].as_str().unwrap().to_owned(),
        key.to_owned(),
    )
}

fn obs(parent: &str) -> AudienceAccess {
    AudienceAccess::Obs {
        parent_id: parent.into(),
        child: None,
    }
}

async fn expiry(state: &MediaState, child: &str) -> Option<Instant> {
    let tickets = state.tickets.lock().await;
    tickets.iter().find(|t| t.id == child).map(|t| t.expires)
}

const HLS: &str = "/api/media-assets/hls/pad/index.m3u8";

/// The key opens only the programme; private, raw, saved-flight and model
/// routes, Preview and single sources are refused to the key and its children.
#[tokio::test]
async fn obs_program_keys_and_children_are_refused_off_the_programme() {
    let root = TestDirectory::new();
    let (state, routes) = fixture(&root.0).await;
    let (id, key) = issue(&routes, json!({})).await;
    for path in [
        "/api/media-assets/program",
        "/api/media-assets/program/vehicle-geometry",
    ] {
        assert_eq!(
            get_path(&routes, &format!("{path}?ticket={key}")).await.0,
            StatusCode::OK,
            "{path}"
        );
    }
    let camera = obs(&id)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    let refused = [
        HLS,
        "/api/media-assets/replay/clip/pad/index.m3u8",
        "/api/video/transcode/input/pad/index.m3u8",
        "/api/media-assets/recorded-vehicle",
        "/api/media-assets/recorded-vehicle/state",
        "/api/media-assets/models/stage-1/rocket",
    ];
    for path in refused {
        assert_eq!(
            get_path(&routes, &format!("{path}?ticket={key}")).await.0,
            StatusCode::UNAUTHORIZED,
            "key on {path}"
        );
        if path != HLS {
            assert_eq!(
                get_path(&routes, &format!("{path}?ticket={camera}"))
                    .await
                    .0,
                StatusCode::UNAUTHORIZED,
                "child on {path}"
            );
        }
    }
    for preview in ["scene=preview", "source=private"] {
        for path in [
            "/api/media-assets/program",
            "/api/media-assets/program/state",
        ] {
            let (status, body) = get_path(&routes, &format!("{path}?ticket={key}&{preview}")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}?{preview}");
            assert!(body.contains("obs_programme_only"), "{body}");
            assert_eq!(
                get_path(&routes, &format!("{path}?ticket={camera}&{preview}"))
                    .await
                    .0,
                StatusCode::UNAUTHORIZED,
                "child on {path}?{preview}"
            );
        }
    }
    for path in [
        "/api/media-assets/program",
        "/api/media-assets/program/state",
        "/api/media-assets/program/audio",
    ] {
        assert_eq!(
            get_path(&routes, &format!("{path}?ticket={camera}"))
                .await
                .0,
            StatusCode::UNAUTHORIZED,
            "child on {path}"
        );
    }
    // Each child opens only its own camera or clip.
    let replay = obs(&id)
        .asset_ticket(&state, "stream:pad", "replay:clip:pad")
        .await
        .unwrap();
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={camera}")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        get_path(
            &routes,
            &format!("/api/media-assets/replay/clip/pad/index.m3u8?ticket={replay}")
        )
        .await
        .0,
        StatusCode::NOT_FOUND,
        "authorized; the clip itself has expired"
    );
    for path in [
        format!("/api/media-assets/hls/other/index.m3u8?ticket={camera}"),
        format!("/api/media-assets/replay/clip/pad/index.m3u8?ticket={camera}"),
        format!("{HLS}?ticket={replay}"),
        format!("/api/media-assets/replay/other/pad/index.m3u8?ticket={replay}"),
    ] {
        assert_eq!(
            get_path(&routes, &path).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    // Only programme media gets children at all.
    for resource in [
        "preview:pad",
        "raw-stream:pad",
        "recorded-model:stage-1:rocket",
        "program",
    ] {
        assert!(
            obs(&id)
                .asset_ticket(&state, resource, resource)
                .await
                .is_err(),
            "{resource}"
        );
    }
}

/// A playlist echoes its child and never renews it; only the programme
/// state keeps a child alive, and only for media it still shows.
#[tokio::test]
async fn obs_program_children_live_only_while_the_programme_shows_their_media() {
    let root = TestDirectory::new();
    let (state, routes) = fixture(&root.0).await;
    let (id, key) = issue(&routes, json!({})).await;
    let camera = obs(&id)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    let issued_until = expiry(&state, &camera).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (status, playlist) = get_path(&routes, &format!("{HLS}?ticket={camera}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        playlist.contains(&format!("init.mp4?ticket={camera}")),
        "{playlist}"
    );
    assert_eq!(
        expiry(&state, &camera).await,
        Some(issued_until),
        "a playlist does not renew"
    );
    let children = |state: Arc<MediaState>| async move {
        state
            .tickets
            .lock()
            .await
            .iter()
            .filter(|t| t.obs_parent.is_some())
            .count()
    };
    assert_eq!(children(state.clone()).await, 1, "a playlist mints nothing");
    // The state hands the same child out again (a stable URL keeps the
    // player running) and extends it.
    let again = obs(&id)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    assert_eq!(again, camera);
    assert!(expiry(&state, &camera).await.unwrap() > issued_until);
    // A child nobody renews lapses.
    for ticket in state.tickets.lock().await.iter_mut() {
        if ticket.id == camera {
            ticket.expires = Instant::now();
        }
    }
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={camera}")).await.0,
        StatusCode::UNAUTHORIZED
    );
    // A state read ends the children of media that left the programme at
    // once (no relay here, so the programme shows no camera).
    let fresh = obs(&id)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    assert_ne!(fresh, camera);
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={fresh}")).await.0,
        StatusCode::OK
    );
    let (status, body) = get_path(
        &routes,
        &format!("/api/media-assets/program/state?ticket={key}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={fresh}")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(children(state.clone()).await, 0);
}

/// Rotation and revocation each end the old key and all of its children.
#[tokio::test]
async fn obs_program_key_rotation_and_revocation_end_every_child() {
    let root = TestDirectory::new();
    let (state, routes) = fixture(&root.0).await;
    let (first, old_key) = issue(&routes, json!({})).await;
    let camera = obs(&first)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    let replay = obs(&first)
        .asset_ticket(&state, "stream:pad", "replay:clip:pad")
        .await
        .unwrap();
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={camera}")).await.0,
        StatusCode::OK
    );
    let (second, key) = issue(&routes, json!({"replace_key_id": first})).await;
    assert_ne!(second, first);
    for path in [
        format!("{HLS}?ticket={camera}"),
        format!("/api/media-assets/replay/clip/pad/index.m3u8?ticket={replay}"),
        format!("/api/media-assets/program?ticket={old_key}"),
    ] {
        assert_eq!(
            get_path(&routes, &path).await.0,
            StatusCode::UNAUTHORIZED,
            "after rotation: {path}"
        );
    }
    let camera = obs(&second)
        .asset_ticket(&state, "stream:pad", "hls:pad")
        .await
        .unwrap();
    assert_eq!(
        get_path(&routes, &format!("{HLS}?ticket={camera}")).await.0,
        StatusCode::OK
    );
    let (status, _) = call(
        routes.clone(),
        "DELETE",
        &format!("{KEYS}/{second}"),
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for path in [
        format!("{HLS}?ticket={camera}"),
        format!("/api/media-assets/program?ticket={key}"),
    ] {
        assert_eq!(
            get_path(&routes, &path).await.0,
            StatusCode::UNAUTHORIZED,
            "after revocation: {path}"
        );
    }
}

#[tokio::test]
async fn obs_program_keys_child_access_is_bound_to_its_parent_and_exact_resource() {
    let root = TestDirectory::new();
    let app = crate::recording_export::tests::export_state(&root.0, false).await;
    let state = crate::media::media_state(app, String::new(), Default::default());
    sqlx::query("INSERT INTO media_obs_key(slot,key_id,digest) VALUES(1,'fixture',zeroblob(32))")
        .execute(&state.app.auth_db)
        .await
        .unwrap();
    let parent = obs("fixture");
    let token = parent
        .asset_ticket(&state, "hls:camera-a", "hls:camera-a")
        .await
        .unwrap();
    let query = MediaQuery {
        ticket: Some(token.clone()),
        ..Default::default()
    };
    let headers = HeaderMap::new();
    let access = audience_access(&state, &headers, &query, "hls:camera-a", "hls:camera-a")
        .await
        .unwrap();
    assert!(matches!(&access, AudienceAccess::Obs { child: Some(child), .. } if *child == token));
    assert_eq!(
        access
            .playlist_ticket(&state, "hls:camera-a")
            .await
            .unwrap(),
        token
    );
    assert!(
        parent
            .playlist_ticket(&state, "hls:camera-a")
            .await
            .is_err(),
        "the key itself is no media ticket"
    );
    assert!(
        audience_access(&state, &headers, &query, "hls:camera-b", "hls:camera-b")
            .await
            .is_err()
    );
    assert!(
        audience_access(&state, &headers, &query, "program", "program")
            .await
            .is_err()
    );
    assert!(
        ticket_headers(&state, &headers, &query, "hls:camera-a")
            .await
            .is_err()
    );
    sqlx::query("DELETE FROM media_obs_key")
        .execute(&state.app.auth_db)
        .await
        .unwrap();
    assert!(
        audience_access(&state, &headers, &query, "hls:camera-a", "hls:camera-a")
            .await
            .is_err()
    );
}
