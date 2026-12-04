//! Reading trust: earning it, losing it, and protection degraded while untrusted.
use super::*;

/// Rylan's bench observation: the PT unplugged at power-up reads full scale,
/// then fades to 0 over time. Rail (the clamped 2000 psi of today's boards and
/// NaN of the next), an exponential decay, then 0. Nothing but the supply
/// closes; trust only at about 0 psi; then a real fill trips as usual.
#[tokio::test]
async fn powerup_rail_then_fade_never_trips_and_is_trusted_at_zero() {
    for tau in [400.0f32, 1_500.0, 4_000.0, 30_000.0] {
        let mut f = Fixture::boot().await;
        for _ in 0..50 {
            f.quiet_sample(overpressure::FULL_SCALE_PSI, 20);
        }
        for _ in 0..25 {
            f.quiet_sample(f32::NAN, 20);
        }
        assert!(!f.trusted());
        let (start, mut trusted_at) = (f.now, None);
        let mut noise = Noise(tau as u32);
        while f.now - start < 12 * tau as u64 + 3_000 {
            let t = (f.now + 20 - start) as f32;
            f.quiet_sample((1_979.0 * (-t / tau).exp() + noise.next()).max(0.0), 20);
            assert!(f.latch().is_none(), "tau {tau}: tripped on the fade");
            if f.trusted() && trusted_at.is_none() {
                trusted_at = f.state.gse.lock().unwrap().overpressure.lock().trend;
            }
        }
        pump_test_link(&f.state, &f.peer);
        assert!(f.only_supply_closes(), "tau {tau}: {:?}", f.commands());
        assert!(f.has(NITROUS_CLOSE) && f.has(NITROGEN_CLOSE), "tau {tau}");
        assert!(
            trusted_at.is_some_and(|psi| psi <= overpressure::TRUST_ZERO_PSI),
            "tau {tau}: {trusted_at:?}"
        );
        let (at850, relief, _) = f.climb_to_relief(0.0, 4.0, &mut noise);
        assert!(relief >= at850 + SUSTAIN && relief < at850 + SUSTAIN + 20);
    }
}

/// Real pressure when the station starts (or the Valve Board restarts):
/// untrusted at first, only the supplies close at relief; trusted after the
/// 2 s stable window, then a trip needs a fresh 250 ms sustain.
#[tokio::test]
async fn steady_pressure_at_start_is_protected_after_the_window() {
    for level in [1_000.0f32, 900.0, 800.0] {
        let mut f = Fixture::boot().await;
        let first = f.now + 20;
        let mut trusted = None;
        let mut noise = Noise(level as u32);
        while (f.now + 20).saturating_sub(first) < overpressure::TRUST_STABLE_MS + 400
            && !f.has(DUMP_OPEN)
        {
            f.sample(level + noise.next());
            if f.trusted() && trusted.is_none() {
                trusted = Some(f.now);
            }
            if trusted.is_none() {
                assert!(f.only_supply_closes(), "{level}: {:?}", f.commands());
            }
        }
        let trusted = trusted.expect("trusted");
        assert!(trusted >= first + overpressure::TRUST_STABLE_MS);
        assert!(trusted < first + overpressure::TRUST_STABLE_MS + 20);
        if level >= 850.0 {
            assert!(f.has(NITROUS_CLOSE) && f.has(NITROGEN_CLOSE));
            assert!(f.now >= trusted + SUSTAIN && f.now < trusted + SUSTAIN + 20);
            assert_relief_order(&f);
            assert_eq!(f.has(PILOT_OPEN), level >= 950.0, "{level}");
        } else {
            assert!(f.commands().is_empty() && f.latch().is_none());
            let (at850, relief, _) = f.climb_to_relief(level, 2.0, &mut noise);
            assert!(relief >= at850 + SUSTAIN && relief < at850 + SUSTAIN + 20);
        }
    }
}

/// A real fill interrupted by one invalid reading above the floor (NaN or the
/// 2000 psi clamp): the climb after it is a rise, which the stable window
/// accepts, so protection is back 2 s later; meanwhile only the supplies
/// close. A fill from 0 is unchanged.
#[tokio::test]
async fn fill_glitch_regains_protection_after_the_window() {
    for (glitch, at) in [(f32::NAN, 800.0f32), (2_000.0, 840.0)] {
        let mut f = Fixture::boot().await;
        let mut noise = Noise(at as u32);
        let mut psi = 0.0f32;
        while psi < at {
            psi += 2.0;
            f.quiet_sample((psi + noise.next()).max(0.0), 20);
        }
        assert!(f.trusted() && f.commands().is_empty());
        f.sample(glitch);
        assert!(!f.trusted());
        let back = f.now + 20;
        // Climbing at 20 psi/s, with the PT's noise: protection returns after
        // the window, and the trip then needs the usual sustain.
        let (run850, relief, trusted) = f.climb_to_relief(at, 0.4, &mut noise);
        assert!(trusted >= back + overpressure::TRUST_STABLE_MS);
        assert!(trusted < back + overpressure::TRUST_STABLE_MS + 20);
        let from = run850.max(trusted);
        assert!(
            relief >= from + SUSTAIN && relief < from + SUSTAIN + 20,
            "{at}: {relief} vs {from}"
        );
    }
    let mut f = Fixture::boot().await;
    let mut noise = Noise(7);
    let (at850, relief, _) = f.climb_to_relief(0.0, 1.0, &mut noise);
    assert!(relief >= at850 + SUSTAIN && relief < at850 + SUSTAIN + 20);
}

/// The station side of the rail: a 2000 psi (clamped) or NaN reading is
/// invalid on ingress and in the monitor, never pressure and never trusted,
/// so a railed, floating PT neither relieves nor broadcasts Abort.
#[tokio::test]
async fn railed_or_nan_tank_pressure_is_invalid_and_never_trips() {
    let packet = |psi: f32| {
        sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "VB",
            crate::telemetry_task::get_current_timestamp_ms(),
            Arc::from(psi.to_le_bytes().to_vec().into_boxed_slice()),
        )
        .unwrap()
    };
    let psi = |value: f32| crate::telemetry_task::valve_pressure_psi(&packet(value)).unwrap();
    assert_eq!(psi(1_999.0), 1_999.0);
    assert_eq!(psi(0.0), 0.0);
    for invalid in [2_000.0, 2_500.0, -1.0, f32::NAN, f32::INFINITY] {
        assert!(psi(invalid).is_nan(), "{invalid}");
    }
    for boot in [true, false] {
        let mut f = if boot {
            Fixture::boot().await
        } else {
            Fixture::new().await
        };
        for i in 0..500 {
            f.quiet_sample(if i % 2 == 0 { 2_000.0 } else { f32::NAN }, 20);
        }
        pump_test_link(&f.state, &f.peer);
        assert!(f.commands().is_empty() && f.latch().is_none() && !f.trusted());
        assert!(!f.state.abort_indicator_latched());
    }
}

/// Solenoid spikes (2-3 samples) on a real steady 840 psi never trip; each
/// restarts the window, and protection returns 2 s after the last.
#[tokio::test]
async fn solenoid_spikes_never_trip_and_protection_returns() {
    let mut f = Fixture::new().await;
    let mut noise = Noise(840);
    for _ in 0..50 {
        f.quiet_sample(840.0 + noise.next(), 20);
    }
    for k in 0..30 {
        for _ in 0..2 + k % 2 {
            f.quiet_sample(1_038.0 + noise.next(), 20);
        }
        for _ in 0..40 {
            f.quiet_sample(840.0 + noise.next(), 20);
        }
    }
    pump_test_link(&f.state, &f.peer);
    assert!(f.commands().is_empty() && f.latch().is_none() && !f.trusted());
    for _ in 0..overpressure::TRUST_STABLE_MS / 20 - 40 {
        f.quiet_sample(840.0 + noise.next(), 20);
    }
    assert!(!f.trusted());
    f.quiet_sample(840.0 + noise.next(), 20);
    assert!(f.trusted());
}

/// The Valve Board's [U] report: parsed, shown, never adopted as a trip, and
/// the station stops trusting the series too.
#[tokio::test]
async fn board_untrusted_report_is_shown_never_adopted_and_drops_trust() {
    assert_eq!(
        overpressure::parse_board_report(
            "Valve Board overpressure reading untrusted, not acted on: 1990 psi [U0]"
        ),
        Some(('U', 1990, 0))
    );
    let mut f = Fixture::new().await;
    f.sample(300.0);
    assert!(f.trusted());
    let shown = f
        .board("Valve Board overpressure reading untrusted, not acted on: 1990 psi [U0]")
        .expect("shown");
    assert!(shown.contains("Nitrogen and Nitrous only"), "{shown}");
    assert!(f.commands().is_empty() && f.latch().is_none() && !f.trusted());
    assert_eq!(
        f.status()["overpressure"]["sensor"]["valve_board"]["code"],
        "U"
    );
    assert_eq!(f.status()["overpressure"]["sensor"]["trusted"], false);
    assert_eq!(f.status()["ox_tank_pt_trusted"], false);
    assert_eq!(
        f.status()["ox_tank_pt_untrusted_reason"],
        "valve_board_untrusted"
    );
    // Re-earned below the floor.
    f.sample(300.0);
    assert!(f.trusted());
    assert_eq!(f.status()["ox_tank_pt_trusted"], true);
    assert!(f.status()["ox_tank_pt_untrusted_reason"].is_null());
}

/// After Launch admission an untrusted reading only alarms: no supply close.
#[tokio::test]
async fn untrusted_reading_after_launch_admission_commands_nothing() {
    let mut f = Fixture::boot().await;
    f.state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    for _ in 0..30 {
        f.sample(1_000.0);
    }
    assert!(f.commands().is_empty() && f.latch().is_none());
}

/// The trust state the tank-source selection reads: `ox_tank_pt_trusted` and
/// `ox_tank_pt_untrusted_reason`.
#[tokio::test]
async fn trust_reason_is_served_for_each_cause() {
    let reason = |f: &Fixture| f.status()["ox_tank_pt_untrusted_reason"].clone();
    let mut f = Fixture::boot().await;
    assert_eq!(reason(&f), "untrusted_startup");
    f.sample(1_990.0);
    assert_eq!(reason(&f), "untrusted_startup");
    let mut f = Fixture::new().await;
    f.sample(300.0);
    assert_eq!(f.status()["ox_tank_pt_trusted"], true);
    f.sample(f32::NAN);
    assert_eq!(reason(&f), "invalid");
    f.sample(300.0);
    f.sample(700.0);
    assert_eq!(reason(&f), "implausible");
    f.quiet_sample(300.0, 3_000);
    f.quiet_sample(900.0, 20);
    assert_eq!(reason(&f), "floating", "a second step within 5 s");
    f.advance(2_100);
    assert_eq!(reason(&f), "stale");
}

/// The persistent "protection degraded" status row: raised while the tank
/// pressure is untrusted, with the reason; resolved only by fresh, trusted
/// data; never raised before any reading.
#[tokio::test]
async fn protection_degraded_row_follows_trust() {
    let mut f = Fixture::boot().await;
    crate::alert_condition_runtime::restore_empty_for_test(&f.state);
    assert!(!f.degraded_row(), "nothing seen yet");
    // A steady 800 psi at start: untrusted for the stable window.
    f.sample(800.0);
    assert!(f.degraded_row());
    let message = f
        .state
        .alert_conditions
        .snapshot()
        .records
        .iter()
        .rfind(|c| c.key == "tank_overpressure_protection_degraded:VB")
        .map(|c| c.message.clone())
        .expect("row");
    assert!(
        message.starts_with(overpressure::DEGRADED_PREFIX) && message.contains("not trusted yet"),
        "{message}"
    );
    for _ in 0..overpressure::TRUST_STABLE_MS / 20 - 1 {
        f.sample(800.0);
    }
    assert!(f.degraded_row(), "just inside the window");
    f.sample(800.0);
    assert!(!f.degraded_row(), "trusted after the window");
    // A Valve Board sensor report raises it again until trusted data.
    f.board("Valve Board overpressure sensor invalid, raw ADC 4095 [F3]");
    assert!(f.degraded_row());
    f.sample(700.0);
    assert!(!f.degraded_row());
    // An invalid reading, and staleness, too.
    f.sample(f32::NAN);
    assert!(f.degraded_row());
    f.sample(700.0);
    assert!(!f.degraded_row());
    f.advance(2_100);
    assert!(f.degraded_row(), "stale");
}

/// While degraded: fill start/resume, N2 pressurisation and Turbocharge are
/// refused with the reason; Abort, vent, dump and supply closes never are.
#[tokio::test]
async fn protection_degraded_refuses_only_what_raises_tank_pressure() {
    let mut f = Fixture::boot().await;
    f.sample(1_990.0);
    for cmd in [
        TelemetryCommand::StartFill,
        TelemetryCommand::NitrogenTest,
        TelemetryCommand::Turbocharge,
    ] {
        let reason = f.refused_while_degraded(cmd.clone()).expect("refused");
        assert!(
            reason.contains("started above the abort pressure"),
            "{reason}"
        );
        assert_eq!(command_allowed(&f.state, &cmd), Some(false), "{cmd:?}");
        let shown = command_refusal_reason(&f.state, &cmd).unwrap_or_default();
        assert!(
            shown.starts_with(overpressure::DEGRADED_PREFIX),
            "{cmd:?}: {shown}"
        );
    }
    for cmd in [
        TelemetryCommand::Abort,
        TelemetryCommand::NormallyOpen,
        TelemetryCommand::Dump,
        TelemetryCommand::NitrogenClose,
        TelemetryCommand::NitrousClose,
        TelemetryCommand::PauseFill,
        TelemetryCommand::CancelFill,
    ] {
        assert_eq!(f.refused_while_degraded(cmd.clone()), None, "{cmd:?}");
    }
    // The policy the UI renders carries the same reason.
    let mut policy = f.state.action_policy_snapshot();
    decorate_policy(&f.state, &mut policy);
    for cmd in ["StartFill", "NitrogenTest", "Turbocharge"] {
        let control = policy.controls.iter().find(|c| c.cmd == cmd).expect(cmd);
        assert!(!control.enabled, "{cmd}");
        assert!(
            control
                .disabled_reason
                .as_deref()
                .is_some_and(|r| r.starts_with(overpressure::DEGRADED_PREFIX)),
            "{cmd}: {:?}",
            control.disabled_reason
        );
    }
    // Trusted again at about 0 psi: nothing refused by it.
    let mut psi = 1_990.0f32;
    while psi > 0.0 {
        psi = (psi - 100.0).max(0.0);
        f.quiet_sample(psi, 20);
    }
    // The trend (250 ms low-pass) follows this fast fade down to 0.
    for _ in 0..100 {
        f.quiet_sample(0.0, 20);
    }
    assert!(
        f.refused_while_degraded(TelemetryCommand::StartFill)
            .is_none()
    );
}

/// A running fill pauses with the supplies closed (then every valve) once
/// protection is degraded; nothing relieves or aborts.
#[tokio::test]
async fn protection_degraded_pauses_a_running_fill_with_supplies_closed() {
    let mut f = Fixture::new().await;
    f.sample(600.0);
    f.state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    f.sample(f32::NAN);
    tick(&f.state, true);
    pump_test_link(&f.state, &f.peer);
    let rt = f.state.gse.lock().unwrap();
    assert!(
        matches!(rt.engine.status.phase, Phase::PauseSetup | Phase::Paused),
        "{:?}",
        rt.engine.status.phase
    );
    assert!(
        rt.engine
            .status
            .message
            .contains("tank overpressure protection degraded"),
        "{}",
        rt.engine.status.message
    );
    drop(rt);
    let (nitrous, nitrogen) = (f.position(NITROUS_CLOSE), f.position(NITROGEN_CLOSE));
    assert!(
        nitrous.is_some() && nitrogen.is_some(),
        "{:?}",
        f.commands()
    );
    assert!(!f.has(DUMP_OPEN) && !f.has(VENT_OPEN) && !f.has(PILOT_OPEN) && !f.has(AB_ABORT));
    assert!(f.latch().is_none() && !f.state.abort_indicator_latched());
}

/// The monitor publishes its trust, lock-free, for the fire tank-source rule
/// (htfp_live::tank_source::VbTrust), on every decision and board report.
#[tokio::test]
async fn trust_is_published_for_the_tank_source_rule() {
    use crate::htfp_live::tank_source::VbTrust;
    let trust = |f: &Fixture| f.state.gse.overpressure.tank_source_trust();
    let mut f = Fixture::boot().await;
    assert_eq!(trust(&f), VbTrust::Startup);
    f.sample(1_990.0);
    assert_eq!(trust(&f), VbTrust::Startup, "a start alone");
    let mut f = Fixture::boot().await;
    f.sample(0.0);
    assert_eq!(trust(&f), VbTrust::Trusted);
    f.sample(f32::NAN);
    assert_eq!(trust(&f), VbTrust::Invalid);
    f.sample(300.0);
    assert_eq!(trust(&f), VbTrust::Trusted);
    f.sample(700.0);
    assert_eq!(trust(&f), VbTrust::Implausible);
    f.quiet_sample(300.0, 3_000);
    f.quiet_sample(900.0, 20);
    assert_eq!(trust(&f), VbTrust::Floating);
    f.quiet_sample(300.0, 20);
    assert_eq!(trust(&f), VbTrust::Floating, "the step back down, settling");
    f.advance(2_100);
    assert_eq!(trust(&f), VbTrust::Stale);
    let mut f = Fixture::boot().await;
    f.sample(100.0);
    assert_eq!(trust(&f), VbTrust::Trusted);
    f.board("Valve Board overpressure reading untrusted, not acted on: 1990 psi [U0]");
    assert_eq!(trust(&f), VbTrust::ValveBoardUntrusted);
    f.board("Valve Board overpressure sensor implausible or disconnected: 1038 psi [I0]");
    assert_eq!(trust(&f), VbTrust::Floating);
}
