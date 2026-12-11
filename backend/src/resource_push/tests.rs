use super::*;
use std::sync::atomic::AtomicU64;

pub(crate) static VALUE: AtomicU64 = AtomicU64::new(0);
pub(crate) static SAMPLES: AtomicU64 = AtomicU64::new(0);

fn counter(_: Arc<AppState>) -> SampleFuture {
    SAMPLES.fetch_add(1, Ordering::Relaxed);
    Box::pin(async { Sample::ok(serde_json::json!({"value": VALUE.load(Ordering::Relaxed)})) })
}
fn secret(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async { Sample::ok(serde_json::json!({"secret": true})) })
}
fn whoami(_: Arc<AppState>, principal: AuthPrincipal) -> SampleFuture {
    Box::pin(async move { Sample::ok(serde_json::json!({"user": principal.username})) })
}

pub(crate) static TEST_RESOURCES: &[Resource] = &[
    Resource {
        path: "/test/counter",
        permission: Permission::ViewData,
        period: Duration::from_millis(50),
        sampler: Sampler::Shared(counter),
    },
    Resource {
        path: "/test/commands",
        permission: Permission::SendCommands,
        period: Duration::from_millis(50),
        sampler: Sampler::Shared(secret),
    },
    Resource {
        path: "/test/whoami",
        permission: Permission::ViewData,
        period: Duration::from_millis(50),
        sampler: Sampler::Personal(whoami),
    },
];

static BURST_VALUE: AtomicU64 = AtomicU64::new(0);
static BURST_SAMPLES: AtomicU64 = AtomicU64::new(0);
fn burst(_: Arc<AppState>) -> SampleFuture {
    BURST_SAMPLES.fetch_add(1, Ordering::Relaxed);
    Box::pin(async {
        Sample::ok(serde_json::json!({"value": BURST_VALUE.load(Ordering::Relaxed)}))
    })
}
static BURST_RESOURCES: &[Resource] = &[Resource {
    path: "/test/counter",
    permission: Permission::ViewData,
    period: Duration::from_millis(50),
    sampler: Sampler::Shared(burst),
}];

pub(crate) fn principal(name: &str, send_commands: bool) -> AuthPrincipal {
    AuthPrincipal {
        roles: Vec::new(),
        username: Some(name.into()),
        permissions: crate::auth::Permissions {
            view_data: true,
            send_commands,
            ..Default::default()
        },
        expires_at_ms: Some(1),
        anonymous: false,
        session_type: Some("session".into()),
        command_access: Default::default(),
        calibration_access: Default::default(),
    }
}

async fn state() -> (crate::recording_export::tests::TestDirectory, Arc<AppState>) {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, false).await;
    (root, state)
}

fn snapshot(text: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(value["ty"], "ResourceSnapshot");
    assert_eq!(value["data"]["version"], PROTOCOL_VERSION);
    value["data"].clone()
}

#[test]
fn unchanged_samples_are_not_republished_and_frames_are_shared() {
    let hub = Hub::new(TEST_RESOURCES);
    let mut rx = hub.tx.subscribe();
    assert!(
        hub.publish(0, None, &Sample::ok(serde_json::json!({"value": 1})))
            .is_some()
    );
    assert!(
        hub.publish(0, None, &Sample::ok(serde_json::json!({"value": 1})))
            .is_none()
    );
    let changed = hub
        .publish(0, None, &Sample::ok(serde_json::json!({"value": 2})))
        .unwrap();
    assert_eq!(
        rx.try_recv().unwrap().item.as_ref(),
        r#"{"body":{"value":1},"path":"/test/counter","status":200}"#
    );
    let second = rx.try_recv().unwrap();
    // One serialization, shared by every receiver.
    assert!(Arc::ptr_eq(&second.text, &changed.text));
    assert!(rx.try_recv().is_err());
    let frame: serde_json::Value = serde_json::from_str(&second.text).unwrap();
    assert_eq!(
        frame,
        serde_json::json!({"ty":"Resource","data":{"path":"/test/counter","status":200,"body":{"value":2}}})
    );
}

#[tokio::test]
async fn snapshot_lists_and_carries_only_what_the_session_may_get() {
    let (_root, state) = state().await;
    let hub = Arc::new(Hub::new(TEST_RESOURCES));
    let (viewer, _viewer_sub) = hub.connect(&state, &principal("viewer", false)).await;
    let viewer = snapshot(&viewer);
    assert_eq!(
        viewer["paths"],
        serde_json::json!(["/test/counter", "/test/whoami"])
    );
    let bodies: Vec<_> = viewer["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["path"].clone())
        .collect();
    assert_eq!(bodies, vec!["/test/counter", "/test/whoami"]);
    assert_eq!(
        viewer["resources"][1]["body"],
        serde_json::json!({"user": "viewer"})
    );
    let (operator, _operator_sub) = hub.connect(&state, &principal("operator", true)).await;
    let operator = snapshot(&operator);
    assert_eq!(
        operator["paths"],
        serde_json::json!(["/test/counter", "/test/commands", "/test/whoami"])
    );
    assert_eq!(
        operator["resources"][2]["body"],
        serde_json::json!({"user": "operator"})
    );
}

#[tokio::test]
async fn live_frames_respect_permission_and_reader() {
    let (_root, state) = state().await;
    let hub = Arc::new(Hub::new(TEST_RESOURCES));
    let viewer = principal("viewer", false);
    let operator = principal("operator", true);
    let (_, mut viewer_sub) = hub.connect(&state, &viewer).await;
    let (_, mut operator_sub) = hub.connect(&state, &operator).await;
    hub.publish(1, None, &Sample::ok(serde_json::json!({"secret": 2})));
    hub.publish(
        2,
        Some(reader_key(&operator)),
        &Sample::ok(serde_json::json!({"user": "operator", "n": 2})),
    );
    hub.publish(0, None, &Sample::ok(serde_json::json!({"value": 99})));
    let next = |sub: &mut Subscription| {
        let mut sub_rx = std::mem::replace(&mut sub.rx, hub.tx.subscribe());
        let allowed = sub.allowed.clone();
        let reader = sub.reader.clone();
        let mut texts = Vec::new();
        while let Ok(frame) = sub_rx.try_recv() {
            if allowed[frame.index] && frame.reader.as_ref().is_none_or(|r| *r == reader) {
                texts.push(frame.text.to_string());
            }
        }
        texts
    };
    // (The publisher also samples meanwhile; whatever it sends obeys the
    // same rules.)
    let seen = next(&mut viewer_sub);
    assert!(seen.iter().any(|t| t.contains("\"value\":99")), "{seen:?}");
    assert!(
        !seen
            .iter()
            .any(|t| t.contains("secret") || t.contains("operator")),
        "leaked: {seen:?}"
    );
    let seen = next(&mut operator_sub);
    assert!(
        seen.iter().any(|t| t.contains("\"n\":2")) && seen.iter().any(|t| t.contains("secret")),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|t| t.contains("\"user\":\"viewer\"")),
        "leaked: {seen:?}"
    );
    // A reader's personal copies go when its last connection does.
    drop(operator_sub);
    assert!(hub.latest(2, Some(&reader_key(&operator))).is_none());
    assert!(hub.latest(2, Some(&reader_key(&viewer))).is_some());
}

#[tokio::test]
async fn sessions_that_differ_only_in_expiry_share_personal_frames() {
    let mut later = principal("viewer", false);
    later.expires_at_ms = Some(2);
    assert_eq!(reader_key(&principal("viewer", false)), reader_key(&later));
    assert_ne!(
        reader_key(&principal("viewer", false)),
        reader_key(&principal("viewer", true))
    );
}

#[tokio::test]
async fn publisher_pushes_changes_within_a_period_coalesced_and_idles_without_clients() {
    let (_root, state) = state().await;
    let hub = Arc::new(Hub::new(BURST_RESOURCES));
    BURST_VALUE.store(0, Ordering::Relaxed);
    let (_, mut sub) = hub.connect(&state, &principal("viewer", false)).await;
    // A burst of changes faster than the period is coalesced.
    let started = Instant::now();
    let writer = tokio::spawn(async move {
        for value in 1..=400 {
            BURST_VALUE.store(value, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let mut frames = 0;
    let mut last = 0;
    while last != 400 {
        let texts = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .unwrap()
            .unwrap();
        for text in texts {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            if value["data"]["path"] == "/test/counter" {
                frames += 1;
                last = value["data"]["body"]["value"].as_u64().unwrap();
            }
        }
    }
    writer.await.unwrap();
    let elapsed = started.elapsed();
    let bound = (elapsed.as_millis() / 50) as usize + 2;
    assert!(
        frames <= bound,
        "{frames} frames in {elapsed:?}: changes were not coalesced"
    );
    // Once the last change is seen nothing more is sent while it holds.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), sub.recv())
            .await
            .is_err()
    );
    // A single change arrives within about one period.
    let changed = Instant::now();
    BURST_VALUE.store(1_000, Ordering::Relaxed);
    loop {
        let texts = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .unwrap()
            .unwrap();
        if texts.iter().any(|t| t.contains("\"value\":1000")) {
            break;
        }
    }
    assert!(
        changed.elapsed() < Duration::from_millis(1_000),
        "push latency {:?}",
        changed.elapsed()
    );
    // Without a listener nothing is sampled.
    drop(sub);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let before = BURST_SAMPLES.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(BURST_SAMPLES.load(Ordering::Relaxed), before);
}

#[tokio::test]
async fn every_registered_route_samples_on_a_station() {
    let (_root, state) = state().await;
    let hub = Arc::new(Hub::default());
    let (text, _sub) = hub.connect(&state, &principal("viewer", false)).await;
    let data = snapshot(&text);
    let paths: Vec<_> = registry::RESOURCES.iter().map(|r| r.path).collect();
    assert_eq!(data["paths"], serde_json::json!(paths));
    for (item, path) in data["resources"].as_array().unwrap().iter().zip(&paths) {
        assert_eq!(item["path"], *path);
        assert!(item["status"].as_u64().is_some());
    }
}
