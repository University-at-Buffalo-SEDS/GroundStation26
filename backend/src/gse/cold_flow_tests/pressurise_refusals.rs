// AutoColdFlow pressurises the tank through the N2 supply: its start and
// resume are refused while tank overpressure protection is degraded or an FC
// post-launch hold seeded from the recording lasts.

/// A Valve Board sensor fault report: the tank pressure is no longer trusted.
fn degrade(f: &Fixture) {
    overpressure::board_warning(
        &f.state,
        "Valve Board overpressure sensor invalid, raw ADC 4095 [F3]",
    );
    assert!(
        overpressure::cold_flow_refusal(&f.state, &f.state.gse.lock().unwrap())
            .is_some_and(|r| r.starts_with(overpressure::DEGRADED_PREFIX))
    );
}
fn seed_hold(f: &Fixture) {
    f.state
        .fc_phase
        .seed_hold_for_test(crate::gse::automatic_generation(&f.state));
}
/// The status shows Start unavailable with the reason before any press, and
/// the press is refused with the same reason.
async fn start_refused(f: &Fixture) -> String {
    let status = status(&f.state);
    assert!(!status.start_available);
    let shown = status.reason.to_string();
    let before = f.sent.lock().unwrap().len();
    let (code, value) = f
        .call(
            "/api/gse/cold-flow/start",
            serde_json::json!({}),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT, "{value}");
    assert!(f.state.gse.lock().unwrap().cold_flow.is_none());
    assert_eq!(f.sent.lock().unwrap().len(), before, "nothing sent");
    let detail = value["detail"].as_str().unwrap_or_default().to_string();
    assert_eq!(shown, detail, "shown before the press as refused");
    detail
}

#[tokio::test]
async fn a_seeded_fc_hold_refuses_the_cold_flow_start() {
    crate::mode_suite!(Normal, Testing, Hitl);
    let f = Fixture::new().await;
    seed_hold(&f);
    assert_eq!(start_refused(&f).await, overpressure::SEEDED_HOLD_REFUSAL);
}

#[tokio::test]
async fn degraded_overpressure_protection_refuses_the_cold_flow_start() {
    let f = Fixture::new().await;
    degrade(&f);
    let reason = start_refused(&f).await;
    assert!(reason.starts_with(overpressure::DEGRADED_PREFIX), "{reason}");
}

/// A cold flow paused at its hold, ready to resume, with `cause` applied
/// meanwhile: Resume shows unavailable with the reason, a press is refused
/// with it and nothing reopens.
/// Run in a child process as the pause/resume test is.
async fn resume_refused(name: &str, cause: fn(&Fixture), expect: fn(&str) -> bool) {
    const CHILD: &str = "GS_COLD_FLOW_REFUSAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "off")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
        return;
    }
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let body = serde_json::to_value(&key).unwrap();
    let (code, value) = f
        .call(
            "/api/gse/sequences/pause",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    f.until(ColdPhase::ParkedUnverified, 100.);
    for _ in 0..300 {
        if f.phase() == ColdPhase::Paused {
            break;
        }
        f.step(100.);
    }
    assert_eq!(f.phase(), ColdPhase::Paused);
    cause(&f);
    f.pump();
    // Resume shows unavailable with the reason before any press.
    let shown = progress::controls(&f.state).unwrap().resume;
    assert!(!shown.allowed);
    assert!(
        shown.reason.as_deref().is_some_and(expect),
        "{:?}",
        shown.reason
    );
    let before = f.sent.lock().unwrap().len();
    let (code, value) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT, "{value}");
    let reason = value["detail"].as_str().unwrap_or_default();
    assert!(expect(reason), "{reason}");
    assert_eq!(f.phase(), ColdPhase::Paused, "still paused");
    assert_eq!(f.sent.lock().unwrap().len(), before, "nothing sent");
}

#[tokio::test]
async fn a_seeded_fc_hold_refuses_the_cold_flow_resume() {
    crate::mode_suite!(Normal, Testing, Hitl);
    resume_refused(
        "gse::cold_flow::tests::a_seeded_fc_hold_refuses_the_cold_flow_resume",
        seed_hold,
        |reason| reason == overpressure::SEEDED_HOLD_REFUSAL,
    )
    .await;
}

#[tokio::test]
async fn degraded_overpressure_protection_refuses_the_cold_flow_resume() {
    resume_refused(
        "gse::cold_flow::tests::degraded_overpressure_protection_refuses_the_cold_flow_resume",
        degrade,
        |reason| reason.starts_with(overpressure::DEGRADED_PREFIX),
    )
    .await;
}
