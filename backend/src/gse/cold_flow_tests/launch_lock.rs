// Auto cold flow moves valves: no start and no Resume during a launch
// (launch_lock). Cancel, Pause and ABORT stay open.

/// A Launch sent by hand: the lock holds for its longest time.
fn launch_sent(f: &Fixture) {
    let held = crate::launch_lock::press(&f.state);
    let _sent = crate::launch_lock::sent(&f.state);
    drop(held);
    assert!(crate::launch_lock::active(&f.state));
}

#[tokio::test]
async fn a_launch_refuses_the_cold_flow_start_with_the_lock_reason() {
    let f = Fixture::new().await;
    assert!(status(&f.state).start_available, "{}", status(&f.state).reason);
    launch_sent(&f);
    assert_eq!(
        start_refused(&f).await,
        crate::launch_lock::SEQUENCE_REASON
    );
}

#[tokio::test]
async fn a_launch_refuses_the_cold_flow_resume_but_not_its_cancel() {
    resume_refused(
        "gse::cold_flow::tests::a_launch_refuses_the_cold_flow_resume_but_not_its_cancel",
        |f| {
            launch_sent(f);
            let controls = progress::controls(&f.state).unwrap();
            assert!(controls.cancel.allowed, "{:?}", controls.cancel.reason);
        },
        |reason| reason == crate::launch_lock::SEQUENCE_REASON,
    )
    .await;
}

/// The live release gate, the served snapshot's release flag, and the gate's
/// reason, which the snapshot's message then names too.
fn release_shown(f: &Fixture) -> (bool, bool, Option<String>) {
    let gate = progress::controls(&f.state).unwrap().release.unwrap();
    let envelope = progress::envelope(&f.state);
    let active = &envelope["active"][0];
    let flag = active["cold_flow_release_allowed"].as_bool().unwrap();
    if let Some(reason) = &gate.reason {
        let message = active["message"].as_str().unwrap();
        assert!(message.ends_with(&format!("Release unavailable: {reason}")), "{message}");
    }
    (gate.allowed, flag, gate.reason)
}

#[tokio::test]
async fn a_launch_refuses_the_cold_flow_release_but_not_its_cancel() {
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease);
    assert_eq!(release_shown(&f), (true, true, None));
    launch_sent(&f);
    // Shown before any press: not offered, with the lock's reason.
    let (gate, flag, reason) = release_shown(&f);
    assert!(!gate && !flag);
    assert_eq!(reason.as_deref(), Some(crate::launch_lock::SEQUENCE_REASON));
    let body = serde_json::to_value(&key).unwrap();
    let before = f.sent.lock().unwrap().len();
    let (code, value) = f
        .call(
            "/api/gse/cold-flow/release",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT, "{value}");
    assert_eq!(
        value["detail"].as_str(),
        Some(crate::launch_lock::SEQUENCE_REASON)
    );
    assert_eq!(f.phase(), ColdPhase::AwaitingRelease, "PILOT stays closed");
    assert_eq!(f.sent.lock().unwrap().len(), before, "nothing sent");
    let (code, value) = f
        .call("/api/gse/cold-flow/cancel", body, Some("cold-origin-token"))
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
}
