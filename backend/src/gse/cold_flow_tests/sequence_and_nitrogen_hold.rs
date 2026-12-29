// Sequence routes and nitrogen-hold cold flow.

#[tokio::test]
async fn actual_sequence_pause_resume_cancel_routes_follow_live_server_gates() {
    const NAME: &str = "gse::cold_flow::tests::actual_sequence_pause_resume_cancel_routes_follow_live_server_gates";
    const CHILD: &str = "GS_SEQUENCE_PAUSE_ROUTE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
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
        assert!(text.contains("1 passed"));
        return;
    }
    let mut f = Fixture::new().await;
    let boards = |state: &AppState| {
        for board in [
            crate::types::Board::GatewayBoard,
            crate::types::Board::ValveBoard,
            crate::types::Board::ActuatorBoard,
            crate::types::Board::DaqBoard,
        ] {
            state.mark_board_seen(
                board.sender_id(),
                crate::telemetry_task::get_current_timestamp_ms(),
            );
        }
    };
    boards(&f.state);
    f.actual = RELIEVED;
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.config.dry_self_test_confirmed = true;
        for (key, open) in KEYS.into_iter().zip(RELIEVED) {
            rt.observe_valve(key, open);
        }
    }
    let step = |f: &mut Fixture| {
        f.pump();
        boards(&f.state);
        {
            let mut rt = f.state.gse.lock().unwrap();
            let now = rt.test_now_ms.unwrap() + 100;
            rt.test_now_ms = Some(now);
            rt.observe_pressure(Some(0.));
            for (i, key) in KEYS.into_iter().enumerate() {
                rt.observe_valve(key, f.actual[i]);
            }
        }
        crate::gse::tick(&f.state, true);
        let phase = f.state.gse.lock().unwrap().engine.status.phase;
        assert_ne!(
            phase,
            Phase::Fault,
            "{}",
            f.state.gse.lock().unwrap().engine.status.message
        );
        phase
    };
    assert!(crate::gse::handle_command(
        &f.state,
        &TelemetryCommand::ValveSelfTest
    ));
    for _ in 0..400 {
        if step(&mut f) == Phase::SelfHold {
            break;
        }
    }
    let key = f
        .state
        .gse
        .lock()
        .unwrap()
        .progress
        .current()
        .unwrap()
        .key
        .clone();
    let body = serde_json::to_value(&key).unwrap();
    let mut wrong = key.clone();
    wrong.run_id = "f".repeat(32);
    assert!(matches!(
        f.call("/api/gse/sequences/pause", body.clone(), None)
            .await
            .0,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    assert_eq!(
        f.call(
            "/api/gse/sequences/pause",
            serde_json::to_value(&wrong).unwrap(),
            Some("cold-origin-token")
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (code, value) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(
        code,
        StatusCode::CONFLICT,
        "nothing to resume while running: {value}"
    );
    let (code, value) = f
        .call(
            "/api/gse/sequences/pause",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    assert_eq!(
        f.state.gse.lock().unwrap().engine.status.phase,
        Phase::PauseSetup
    );
    for _ in 0..100 {
        if step(&mut f) == Phase::Paused {
            break;
        }
    }
    step(&mut f);
    assert_eq!(f.actual, CLOSED);
    let (code, _) = f
        .call(
            "/api/gse/sequences/pause",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT, "already paused");
    let (code, value) = f
        .call(
            "/api/gse/sequences/resume",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    assert_eq!(
        f.state.gse.lock().unwrap().engine.status.phase,
        Phase::SelfSetup
    );
    for _ in 0..50 {
        step(&mut f);
    }
    let (code, value) = f
        .call(
            "/api/gse/sequences/cancel",
            body.clone(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    for _ in 0..100 {
        if step(&mut f) == Phase::Cancelled {
            break;
        }
    }
    step(&mut f);
    assert_eq!(f.actual, RELIEVED);
    progress::flush(&f.state);
    assert!(progress::controls(&f.state).is_none());
    let envelope = progress::envelope(&f.state);
    assert_eq!(
        envelope["terminal"][0]["outcome"], "cancelled",
        "{envelope}"
    );
}
#[tokio::test]
async fn nitrogen_hold_offers_cold_flow_that_releases_the_held_pressure_without_repressurising() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "nitrogen_hold_offers_cold_flow_that_releases_the_held_pressure_without_repressurising",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    let path = f._root.0.join("qualification.json");
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.5,
            samples: 50,
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.path = Some(path.clone());
            rt.operational
                .saved
                .qualification
                .complete(Milestone::SelfTest, 0)
                .unwrap();
            rt.operational.running = true;
        }
        let now = rt.now();
        let reserved = super::progress::reserve(&f.state);
        let input = rt.input(true, true);
        rt.progress_start(reserved, Kind::NitrogenTest, input);
        let _ = rt
            .engine
            .hold_test_pressure(now, gse_sequence::TestHold::Passed);
    }
    for _ in 0..20 {
        f.step(115.);
    }
    // The fixture has no live board topology; restore the readiness the
    // operational tick withdrew while the engine settled its hold.
    if !crate::runtime_mode::is_hitl() {
        f.state.gse.lock().unwrap().operational.topology_stable = true;
    }
    assert_eq!(
        f.state.gse.lock().unwrap().engine.status.phase,
        Phase::Paused
    );
    assert_eq!(
        f.actual, CLOSED,
        "the hold keeps pressure: every valve closed"
    );
    super::progress::flush(&f.state);
    let controls = super::progress::controls(&f.state).expect("held run controls");
    let choice = controls.hold_choice.expect("Cold flow / Dump choice");
    assert!(choice.passed);
    assert!(choice.cold_flow.allowed, "{:?}", choice.cold_flow);
    assert!(choice.dump.allowed, "{:?}", choice.dump);
    assert!(controls.cancel.allowed, "Cancel stays separate from Dump");
    let before = f.sent.lock().unwrap().len();
    f.start().await;
    // The configured 100 psi target is below the 115 psi held: no nitrogen.
    f.until(ColdPhase::AwaitingRelease, 115.);
    let sent: Vec<_> = f.sent.lock().unwrap()[before..]
        .iter()
        .map(|(k, b)| (k.clone(), b[0] & 0x7f))
        .collect();
    assert!(
        !sent.iter().any(|(k, c)| k == "ACTUATOR_COMMAND" && *c == 9),
        "never re-pressurises: {sent:?}"
    );
    assert!(
        !sent.iter().any(|(k, c)| k == "VALVE_COMMAND" && *c == 0),
        "pilot waits for release"
    );
    let rt = f.state.gse.lock().unwrap();
    assert!(rt.engine.test_hold().is_none());
    if !crate::runtime_mode::is_hitl() {
        assert!(
            rt.operational
                .saved
                .qualification
                .completed(Milestone::NitrogenTest),
            "the passed hold completes the nitrogen (cold-flow) qualification"
        );
    }
}
#[tokio::test]
async fn nitrogen_hold_cold_flow_target_is_capped_at_the_test_top_step() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "nitrogen_hold_cold_flow_target_is_capped_at_the_test_top_step",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.config.cold_flow_target_psi = None; // folded into the test top step
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.5,
            samples: 50,
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.running = true;
        }
        let now = rt.now();
        let reserved = super::progress::reserve(&f.state);
        let input = rt.input(true, true);
        rt.progress_start(reserved, Kind::NitrogenTest, input);
        let _ = rt
            .engine
            .hold_test_pressure(now, gse_sequence::TestHold::Failed("leak".into()));
    }
    for _ in 0..20 {
        f.step(110.);
    }
    if !crate::runtime_mode::is_hitl() {
        f.state.gse.lock().unwrap().operational.topology_stable = true;
    }
    super::progress::flush(&f.state);
    let choice = super::progress::controls(&f.state)
        .unwrap()
        .hold_choice
        .unwrap();
    assert!(!choice.passed);
    assert!(choice.message.starts_with("Nitrogen test failed: leak"));
    assert!(choice.cold_flow.allowed, "{:?}", choice.cold_flow);
    f.start().await;
    let target = f
        .state
        .gse
        .lock()
        .unwrap()
        .cold_flow
        .as_ref()
        .unwrap()
        .controller
        .observation()
        .target_psi;
    assert_eq!(target, 110.0, "min(top step 120, held 110)");
}
#[tokio::test]
async fn dump_route_is_offered_only_at_a_nitrogen_hold_and_keeps_the_run() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "dump_route_is_offered_only_at_a_nitrogen_hold_and_keeps_the_run",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    let key = {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.5,
            samples: 50,
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.running = true;
        }
        let reserved = super::progress::reserve(&f.state);
        let input = rt.input(true, true);
        rt.progress_start(reserved, Kind::NitrogenTest, input);
        rt.progress.current().unwrap().key.clone()
    };
    // Not offered before the hold.
    let (code, _) = f
        .call(
            "/api/gse/sequences/dump",
            serde_json::to_value(&key).unwrap(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    {
        let mut rt = f.state.gse.lock().unwrap();
        let now = rt.now();
        let _ = rt
            .engine
            .hold_test_pressure(now, gse_sequence::TestHold::Passed);
    }
    for _ in 0..20 {
        f.step(115.);
    }
    if !crate::runtime_mode::is_hitl() {
        f.state.gse.lock().unwrap().operational.topology_stable = true;
    }
    let (code, value) = f
        .call(
            "/api/gse/sequences/dump",
            serde_json::to_value(&key).unwrap(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    let rt = f.state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::Dumping);
    assert!(rt.engine.dumping_to_zero());
    assert_eq!(
        rt.progress.current().unwrap().key,
        key,
        "same run; its modal stays open"
    );
    assert!(!rt.progress.current().unwrap().outcome.terminal());
}
/// gse_flows sim: cold flow cancelled from a passed nitrogen-test hold left
/// the engine Cancelled while the station still reported the nitrogen test
/// passed, so StartFill stayed refused ("the sequence is Cancelled"). An
/// operator Cancel returns to Passed when the result still counts; cold flow
/// must do the same, and must stay Cancelled when it does not.
#[test]
fn ending_cold_flow_returns_to_passed_only_while_the_nitrogen_result_counts() {
    for mode in [
        crate::station_mode::Mode::Normal,
        crate::station_mode::Mode::Hitl,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let hitl = mode == crate::station_mode::Mode::Hitl;
        let baseline = gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.5,
            samples: 50,
        };
        for counts in [true, false] {
            let mut rt = Runtime::default();
            rt.engine.config.maximum_zero_offset_psi = Some(8.0);
            if hitl {
                rt.engine.status.nitrogen_passed = counts;
                rt.engine.status.baseline = Some(baseline.clone());
            } else {
                rt.operational
                    .saved
                    .qualification
                    .complete(Milestone::SelfTest, 0)
                    .unwrap();
                if counts {
                    rt.operational
                        .saved
                        .qualification
                        .complete(Milestone::NitrogenTest, 0)
                        .unwrap();
                    rt.operational.saved.baseline = Some(baseline.clone());
                }
            }
            // Cold flow owns the engine as Paused while it runs.
            rt.engine.status.phase = Phase::Paused;
            end_engine_after_cold_flow(&mut rt);
            let want = if counts {
                Phase::Passed
            } else {
                Phase::Cancelled
            };
            assert_eq!(rt.engine.status.phase, want, "{mode:?} counts={counts}");
            assert_eq!(rt.engine.status.nitrogen_passed, counts, "{mode:?}");
            if counts {
                assert!(
                    rt.engine.status.baseline.is_some(),
                    "{mode:?}: fill needs the zero baseline"
                );
            }
            // The fill gate itself is unchanged: it admits only from Passed.
            let input = Inputs {
                now_ms: 1000,
                pressure: Some(gse_sequence::Sample {
                    value: 0.0,
                    at_ms: 1000,
                }),
                valves: [None; 5],
                prelaunch: true,
                interlock: true,
            };
            let reason = rt.engine.refusal_reason(Action::StartFill, input);
            assert_eq!(reason.is_none(), counts, "{mode:?}: {reason:?}");
        }
    }
}
/// The same over the routed station: a passed nitrogen hold handed to cold
/// flow, cold flow cancelled through the sequence route, then the operator's
/// StartFill is admitted and the fill configures its valves.
#[tokio::test]
async fn cold_flow_cancelled_from_a_passed_hold_unlocks_the_fill() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "cold_flow_cancelled_from_a_passed_hold_unlocks_the_fill",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    // Not about the fill mass limit: its 50 kg cell counts as watched.
    f.state.gse.lock().unwrap().mass_lock.assume_watched_for_test();
    let path = f._root.0.join("qualification.json");
    let mut targets = f.state.fill_targets_snapshot();
    targets.nitrous.target_pressure_psi = 140.0;
    f.state.set_fill_targets(targets);
    {
        let mut rt = f.state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.5,
            samples: 50,
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.path = Some(path.clone());
            rt.operational
                .saved
                .qualification
                .complete(Milestone::SelfTest, 0)
                .unwrap();
            rt.operational.running = true;
        }
        let now = rt.now();
        let reserved = super::progress::reserve(&f.state);
        let input = rt.input(true, true);
        rt.progress_start(reserved, Kind::NitrogenTest, input);
        let _ = rt
            .engine
            .hold_test_pressure(now, gse_sequence::TestHold::Passed);
    }
    for _ in 0..20 {
        f.step(115.);
    }
    if !crate::runtime_mode::is_hitl() {
        f.state.gse.lock().unwrap().operational.topology_stable = true;
    }
    let key = f.start().await;
    f.until(ColdPhase::AwaitingRelease, 115.);
    let (code, value) = f
        .call(
            "/api/gse/sequences/cancel",
            serde_json::to_value(&key).unwrap(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    for _ in 0..300 {
        if f.phase() == ColdPhase::Cancelled {
            break;
        }
        f.step(0.);
    }
    assert_eq!(f.phase(), ColdPhase::Cancelled);
    for _ in 0..5 {
        f.step(0.);
    }
    if !crate::runtime_mode::is_hitl() {
        f.state.gse.lock().unwrap().operational.topology_stable = true;
    }
    {
        let rt = f.state.gse.lock().unwrap();
        assert_eq!(
            rt.engine.status.phase,
            Phase::Passed,
            "{}",
            rt.engine.status.message
        );
        assert!(rt.engine.status.nitrogen_passed);
    }
    assert_eq!(
        command_allowed(&f.state, &TelemetryCommand::StartFill),
        Some(true)
    );
    assert!(handle_command(&f.state, &TelemetryCommand::StartFill));
    let phase = f.state.gse.lock().unwrap().engine.status.phase;
    assert_eq!(
        phase,
        Phase::FillSetup,
        "{}",
        f.state.gse.lock().unwrap().engine.status.message
    );
}
/// A cold flow started at rest, without a counting nitrogen test, still ends
/// Cancelled and the fill stays refused.
#[tokio::test]
async fn cold_flow_without_a_counting_nitrogen_test_stays_cancelled() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "cold_flow_without_a_counting_nitrogen_test_stays_cancelled",
    ) {
        return;
    }
    let mut f = Fixture::new().await;
    let key = f.start().await;
    f.hold();
    let (code, value) = f
        .call(
            "/api/gse/sequences/cancel",
            serde_json::to_value(&key).unwrap(),
            Some("cold-origin-token"),
        )
        .await;
    assert_eq!(code, StatusCode::OK, "{value}");
    for _ in 0..300 {
        if f.phase() == ColdPhase::Cancelled {
            break;
        }
        f.step(0.);
    }
    assert_eq!(f.phase(), ColdPhase::Cancelled);
    f.step(0.);
    let rt = f.state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::Cancelled);
    assert!(!rt.engine.status.nitrogen_passed);
}
