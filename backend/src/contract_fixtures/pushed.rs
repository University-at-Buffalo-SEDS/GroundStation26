//! The websocket `ResourceSnapshot`/`Resource` frames of the pushed status
//! routes, and their equivalence with the HTTP routes.

use super::*;

async fn principal(state: &Arc<AppState>, user: &str) -> crate::auth::AuthPrincipal {
    state
        .auth
        .authorize_token(
            &state.auth_db,
            Some(&format!("{user}-token")),
            crate::auth::Permission::ViewData,
        )
        .await
        .unwrap()
}

/// The websocket `ResourceSnapshot` (first frame of a connection) and a
/// `Resource` change frame. Every listed path is kept, but only the
/// `/api/station_mode` body (same as `station-mode/status`): the others carry
/// volatile readings, and their own route fixtures cover their shape.
pub(super) async fn pushed_resources(state: &Arc<AppState>, out: &mut Fixtures) {
    let hub = Arc::new(crate::resource_push::Hub::default());
    let (text, _subscription) = hub.connect(state, &principal(state, "viewer").await).await;
    let mut snapshot: Value = serde_json::from_str(&text).unwrap();
    let keep = ["/api/station_mode"];
    snapshot["data"]["resources"]
        .as_array_mut()
        .unwrap()
        .retain(|item| keep.contains(&item["path"].as_str().unwrap_or_default()));
    assert_eq!(
        snapshot["data"]["resources"].as_array().unwrap().len(),
        keep.len(),
        "{snapshot}"
    );
    let frame = snapshot["data"]["resources"][0].clone();
    out.add("websocket/resource-snapshot", snapshot);
    out.add(
        "websocket/resource",
        json!({"ty": "Resource", "data": frame}),
    );
}

/// Each pushed resource carries what its HTTP route answers the same
/// session: status and body shape.
#[tokio::test]
async fn pushed_resources_match_their_http_routes() {
    let _mode = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state.clone(), String::new());
    for user in ["viewer", "operator", "administrator"] {
        let who = principal(&state, user).await;
        for resource in crate::resource_push::registry::RESOURCES {
            let pushed = match resource.sampler {
                crate::resource_push::Sampler::Shared(sample) => sample(state.clone()).await,
                crate::resource_push::Sampler::Personal(sample) => {
                    sample(state.clone(), who.clone()).await
                }
            };
            let request = Request::builder()
                .uri(resource.path)
                .header("Authorization", format!("Bearer {user}-token"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let http = crate::resource_push::Sample::of(response).await;
            assert_eq!(
                pushed.status, http.status,
                "{user} {}: {} vs {}",
                resource.path, pushed.body, http.body
            );
            let keys = |value: &Value| {
                value
                    .as_object()
                    .map(|o| o.keys().cloned().collect::<Vec<_>>())
            };
            assert_eq!(
                keys(&pushed.body),
                keys(&http.body),
                "{user} {}",
                resource.path
            );
            if resource.path == "/api/station-modes" || resource.path == "/api/radio/reject-test" {
                // Reader-specific parts follow the reader.
                assert_eq!(
                    pushed.body["principal_context"], http.body["principal_context"],
                    "{user}"
                );
                assert_eq!(pushed.body["actor"], http.body["actor"], "{user}");
            }
        }
    }
}
