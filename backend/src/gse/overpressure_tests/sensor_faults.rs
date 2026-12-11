//! Implausible steps and floating inputs: sensor faults, never trips.
use super::*;

/// Recorded live behaviour with no PT connected to the Valve Board: about
/// 50 Hz (19-23 ms), mostly 0.0 psi, wandering up to 94 psi, plus 2-3 sample
/// spikes to about 1038 psi when the main valve solenoid switches, for
/// 8 minutes. Nothing trips, before or after Launch; the operator sees a
/// sensor fault instead.
#[tokio::test]
async fn floating_input_trace_never_trips_and_reports_an_implausible_sensor() {
    for launched in [false, true] {
        let mut f = Fixture::new().await;
        if launched {
            f.state
                .launch_history
                .lock()
                .unwrap()
                .inhibit_automatic_actions()
                .unwrap();
        }
        let mut rng: u32 = 0x5eed_1234;
        let mut next = |n: u32| {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (rng >> 8) % n
        };
        let mut level = 0.0f32;
        let mut spikes = 0;
        let start = f.now;
        while f.now - start < 8 * 60 * 1000 {
            let dt = 19 + next(5) as u64;
            if next(200) == 0 {
                spikes += 1;
                for _ in 0..2 + next(2) {
                    f.quiet_sample(1000.0 + next(39) as f32, dt);
                }
                continue;
            }
            if next(4) == 0 {
                level = next(95) as f32;
            } else if next(3) == 0 {
                level = 0.0;
            }
            f.quiet_sample(level, dt);
            assert!(f.latch().is_none(), "tripped on the floating input");
        }
        pump_test_link(&f.state, &f.peer);
        assert!(spikes > 100);
        assert!(
            f.latch().is_none() && f.commands().is_empty(),
            "{:?}",
            f.commands()
        );
        assert!(!f.state.abort_indicator_latched());
        let fault = f
            .state
            .gse
            .lock()
            .unwrap()
            .overpressure
            .lock()
            .sensor_fault
            .clone()
            .expect("fault");
        assert!(
            fault.count as usize >= spikes,
            "every spike is an implausible step"
        );
        // Visible in /api/gse/status for a minute after the last glitch.
        let status = f.status();
        assert_eq!(status["overpressure_latched"], false);
        assert_eq!(status["overpressure"]["sensor"]["fault"], true, "{status}");
        assert_eq!(status["overpressure"]["sensor"]["implausible"], true);
        let message = status["overpressure"]["sensor"]["message"]
            .as_str()
            .unwrap();
        assert!(
            message.starts_with("Tank pressure sensor implausible or not connected"),
            "{message}"
        );
        f.advance(61_000);
        assert_eq!(f.status()["overpressure"]["sensor"]["fault"], false);
    }
}

#[tokio::test]
async fn implausible_step_resets_timers_settles_and_then_still_protects() {
    let mut f = Fixture::new().await;
    // Exactly the plausible limit passes; one psi more is a fault, both ways.
    f.sample(100.0);
    f.sample(250.0);
    f.sample(100.0);
    assert!(!f.state.gse.lock().unwrap().overpressure.settling());
    f.sample(251.0);
    assert!(f.state.gse.lock().unwrap().overpressure.settling());
    // The limit scales with the time between readings.
    let mut g = Fixture::new().await;
    g.sample(100.0);
    g.quiet_sample(400.0, 40);
    assert!(!g.state.gse.lock().unwrap().overpressure.settling());
    g.quiet_sample(701.0, 40);
    assert!(g.state.gse.lock().unwrap().overpressure.settling());

    // The incident: 0 -> 1038 psi that then sits high. No trip while settling.
    let mut f = Fixture::new().await;
    for _ in 0..50 {
        f.sample(0.0);
    }
    // 50 samples span 980 ms of settling; the 51st (1000 ms) counts again.
    for _ in 0..51 {
        f.sample(1038.0);
        assert!(f.latch().is_none() && f.commands().is_empty());
    }
    assert!(
        !f.state.gse.lock().unwrap().overpressure.settling(),
        "settled 1000 ms after the step"
    );
    assert_eq!(f.status()["overpressure"]["sensor"]["settling"], false);
    // Untrusted after the step: at the sustain only the supplies close.
    for _ in 0..12 {
        f.sample(1038.0);
        assert!(f.latch().is_none() && f.commands().is_empty());
    }
    f.sample(1038.0);
    assert_eq!(
        f.commands(),
        [NITROUS_CLOSE, NITROGEN_CLOSE].map(|(k, c)| (k.to_string(), c))
    );
    assert!(f.latch().is_none() && !f.state.abort_indicator_latched());
    // Held stable for the 2 s trust window from the step it is accepted as
    // pressure (audit path (a)) and trips after a fresh sustain.
    // Trusted at the window (sample 150, 3000 ms), tripping 13 samples
    // (260 ms) later.
    for _ in 0..(overpressure::TRUST_STABLE_MS / 20 - 64) + 13 {
        f.sample(1038.0);
        assert!(f.latch().is_none() && !f.has(DUMP_OPEN));
    }
    f.sample(1038.0);
    assert!(f.has(PILOT_OPEN) && f.latch().is_some());

    // Each further implausible step restarts settling, and settling readings
    // are not acknowledgement evidence.
    let mut f = Fixture::new().await;
    f.lead(900.0);
    f.sample(900.0);
    assert!(f.latch().is_some());
    for psi in [800.0, 700.0, 600.0, 500.0, 400.0, 300.0, 200.0, 100.0] {
        f.sample(psi);
    }
    f.sample(700.0);
    f.sample(100.0);
    let refused = overpressure::acknowledge(&f.state).unwrap_err();
    assert!(refused.contains("implausible"), "{refused}");
    assert_eq!(f.status()["overpressure"]["sensor"]["settling"], true);
    for _ in 0..50 {
        f.sample(100.0);
    }
    overpressure::acknowledge(&f.state).unwrap();
}

/// A genuine tank ramp from 100 to 1000 psi over seconds still trips relief
/// at 850 psi and the main-valve window plus Abort at 950 psi.
#[tokio::test]
async fn genuine_ramp_trips_relief_at_850_then_main_valve_and_abort_at_950() {
    for (ramp_ms, dt) in [(2_000u64, 20u64), (3_000, 21), (10_000, 33)] {
        let mut f = Fixture::new().await;
        let start = f.now;
        let (mut at850, mut at950, mut relief, mut pilot) = (None, None, None, None);
        while pilot.is_none() {
            let t = f.now + dt - start;
            let psi = if t >= ramp_ms {
                1000.0
            } else {
                100.0 + 900.0 * t as f32 / ramp_ms as f32
            };
            f.now += dt;
            {
                let mut rt = f.state.gse.lock().unwrap();
                rt.test_now_ms = Some(f.now);
                rt.valve_pressure = Some(Sample {
                    value: psi,
                    at_ms: f.now,
                });
            }
            overpressure::evaluate(&f.state);
            pump_test_link(&f.state, &f.peer);
            if psi >= 850.0 && at850.is_none() {
                at850 = Some(f.now);
            }
            if psi >= 950.0 && at950.is_none() {
                at950 = Some(f.now);
            }
            if relief.is_none() && f.has(DUMP_OPEN) {
                relief = Some(f.now);
            }
            if f.has(PILOT_OPEN) {
                pilot = Some(f.now);
            }
            assert!(f.now - start < ramp_ms + 5_000);
        }
        let (at850, at950, relief, pilot) = (
            at850.unwrap(),
            at950.unwrap(),
            relief.unwrap(),
            pilot.unwrap(),
        );
        assert!(
            relief >= at850 + SUSTAIN && relief < at850 + SUSTAIN + dt,
            "{ramp_ms}: {relief} vs {at850}"
        );
        assert!(
            pilot >= at950 + SUSTAIN && pilot < at950 + SUSTAIN + dt,
            "{ramp_ms}: {pilot} vs {at950}"
        );
        assert_relief_order(&f);
        assert!(
            f.state
                .gse
                .lock()
                .unwrap()
                .overpressure
                .lock()
                .sensor_fault
                .is_none()
        );
        f.advance(2_999);
        assert!(!f.has(PILOT_CLOSE) && !f.state.abort_indicator_latched());
        f.advance(1);
        assert!(
            f.has(PILOT_CLOSE) && f.state.abort_indicator_latched(),
            "{ramp_ms}"
        );
    }
}
#[tokio::test]
async fn board_implausible_sensor_report_is_shown_once_and_never_adopted() {
    let mut f = Fixture::new().await;
    let text = "Valve Board overpressure sensor implausible or disconnected: 1038 psi [I0]";
    let shown = f.board(text).expect("shown");
    assert!(
        shown.contains("not connected") && shown.contains("not an overpressure"),
        "{shown}"
    );
    assert!(f.board(text).is_none(), "repeat within a minute is silent");
    assert!(f.commands().is_empty() && f.latch().is_none());
    assert_eq!(f.allowed(TelemetryCommand::Dump), None);
    let status = f.status();
    assert_eq!(
        status["overpressure"]["sensor"]["implausible"], true,
        "{status}"
    );
    assert_eq!(status["overpressure"]["sensor"]["valve_board"]["code"], "I");
    assert_eq!(
        status["overpressure"]["sensor"]["valve_board"]["value"],
        1038
    );
}
