use super::*;
include!("tests/leak_and_trim.rs");
include!("tests/nitrogen_admission.rs");

include!("tests/launch_qualification.rs");
mod inherited_freshness_diagnostic {
    use super::*;
    use std::time::{Duration, Instant};
    async fn ready() -> Arc<AppState> {
        let state = fixture().await;
        let mut rt = state.gse.lock().unwrap();
        real_clock(&mut rt);
        assert!(
            rt.test_now_ms.is_none(),
            "must exercise real monotonic clock"
        );
        rt.operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, 0)
            .unwrap();
        rt.operational.saved.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        drop(rt);
        state
    }
    fn facts(rt: &Runtime, input: Inputs) -> serde_json::Value {
        let fresh = input.pressure.filter(|p| {
            p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2000
        });
        let config_valid = rt.engine.config.validate().is_ok();
        let limit = rt
            .engine
            .config
            .pressure_limit(rt.engine.nitrous_target_psi, 50.)
            .is_ok_and(|limit| limit > rt.engine.nitrous_target_psi);
        let nitrogen = rt.engine.status.nitrogen_passed || rt.engine.status.nitrogen_overridden;
        let phase = matches!(rt.engine.status.phase, Phase::Passed | Phase::Paused);
        let zero = fresh.is_some_and(|p| {
            rt.engine
                .status
                .baseline
                .as_ref()
                .is_some_and(|b| b.is_zero(p.value))
        });
        let actual = rt.engine.allows(Action::StartFill, input);
        assert_eq!(
            actual,
            input.prelaunch
                && input.interlock
                && config_valid
                && fresh.is_some()
                && limit
                && nitrogen
                && phase
                && zero
        );
        serde_json::json!({"now_ms":input.now_ms,"pressure_at_ms":input.pressure.map(|p|p.at_ms),"pressure_age_ms":input.pressure.map(|p|input.now_ms.saturating_sub(p.at_ms)),"prelaunch":input.prelaunch,"interlock":input.interlock,"config_valid":config_valid,"fresh_pressure":fresh.is_some(),"pressure_limit":limit,"nitrogen_evidence":nitrogen,"phase":phase,"zero_baseline_with_fresh_pressure":zero,"allows":actual})
    }
    #[tokio::test]
    async fn real_persist_hold_expires_old_input_then_new_reports_restore_current_context() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        let (path, original) = {
            let rt = state.gse.lock().unwrap();
            (rt.operational.path.clone().unwrap(), rt.pressure.unwrap())
        };
        let (entered, release) = operational::persist_diagnostic::arm(path);
        let helper = std::thread::spawn(move || {
            let at = entered.recv_timeout(Duration::from_secs(10)).unwrap();
            std::thread::sleep(Duration::from_millis(2200));
            let held = at.elapsed();
            release.send(()).unwrap();
            held
        });
        let wall = Instant::now();
        apply_cold_flow_override(&state, "alice", "Diagnostic real persistence hold").unwrap();
        let held = helper.join().unwrap();
        assert!(held >= Duration::from_millis(2200));
        let mut rt = state.gse.lock().unwrap();
        assert_eq!(rt.pressure.unwrap().at_ms, original.at_ms);
        let old_input = rt.input(true, true);
        let old = facts(&rt, old_input);
        assert_eq!(old["allows"], false);
        assert_eq!(old["fresh_pressure"], false);
        for field in [
            "prelaunch",
            "interlock",
            "config_valid",
            "pressure_limit",
            "nitrogen_evidence",
            "phase",
        ] {
            assert_eq!(old[field], true, "{field}");
        }
        println!(
            "PERSIST_FRESHNESS old={old} actual_barrier_ms={} total_wall_ms={}",
            held.as_millis(),
            wall.elapsed().as_millis()
        );
        // A new receipt through the actual observer, not a mutation of old Sample.at_ms.
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let new_sample = rt.pressure.unwrap();
        assert!(new_sample.at_ms > original.at_ms);
        assert_eq!(original.at_ms, old_input.pressure.unwrap().at_ms);
        let new_input = rt.input(true, true);
        let new = facts(&rt, new_input);
        assert_eq!(new["allows"], true);
        println!(
            "PERSIST_FRESHNESS genuine_new_reports={new} original_stamp_retained={}",
            original.at_ms
        );
        drop(rt);
        cleanup(&state);
    }
    #[tokio::test]
    async fn fresh_reports_do_not_repair_changed_prelaunch_or_interlock() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        apply_cold_flow_override(&state, "alice", "Context negative control").unwrap();
        let mut rt = state.gse.lock().unwrap();
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let input = rt.input(true, true);
        assert_eq!(facts(&rt, input)["allows"], true);
        drop(rt);
        state.set_local_flight_state(FlightState::Ascent);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.));
            let changed_state = rt.input(
                prelaunch(&state),
                interlock(&state, &state.action_policy_snapshot()),
            );
            let denied = facts(&rt, changed_state);
            assert_eq!(denied["allows"], false);
            assert_eq!(denied["fresh_pressure"], true);
            assert_eq!(denied["prelaunch"], false);
            println!("PERSIST_FRESHNESS actual_state_Ascent={denied}");
        }
        state.set_local_flight_state(FlightState::Idle);
        // Production policy decoration acquires GSE; never call it while
        // the test already holds that mutex.
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = false;
        state.set_action_policy(policy);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.));
            let changed_interlock = rt.input(
                prelaunch(&state),
                interlock(&state, &state.action_policy_snapshot()),
            );
            let denied = facts(&rt, changed_interlock);
            assert_eq!(denied["allows"], false);
            assert_eq!(denied["fresh_pressure"], true);
            assert_eq!(denied["interlock"], false);
            println!("PERSIST_FRESHNESS actual_key_interlock_disabled={denied}");
        }
        cleanup(&state);
    }
    #[tokio::test]
    async fn fresh_reports_do_not_repair_unsafe_changed_ceiling() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        apply_cold_flow_override(&state, "alice", "Configuration negative control").unwrap();
        let mut rt = state.gse.lock().unwrap();
        rt.engine.config.pressure_ceiling_psi = Some(1.);
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let input = rt.input(true, true);
        let denied = facts(&rt, input);
        assert_eq!(denied["allows"], false);
        assert_eq!(denied["fresh_pressure"], true);
        println!("PERSIST_FRESHNESS changed_ceiling={denied}");
        drop(rt);
        cleanup(&state);
    }
}
