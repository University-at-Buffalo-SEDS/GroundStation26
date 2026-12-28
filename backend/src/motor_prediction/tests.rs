use super::compute::{self, motor_at, required_impulse};
use super::*;
use crate::apogee_planner::flight::{self, THRUST_CSV};
use crate::apogee_planner::{hybrid, motor, solver, weather};
use crate::station_mode::Mode;

const MODES: [Mode; 5] = [
    Mode::Normal,
    Mode::Hitl,
    Mode::TestFire,
    Mode::Testing,
    Mode::IntegratedGroundTest,
];

/// The planner's reference input: the committed vehicle, calm 15 °C weather,
/// the physics motor (or the impulse-scaling fallback).
pub(super) fn input(target_m: f64, physics: bool) -> solver::Input {
    let site = weather::Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    };
    let w = weather::ManualWeather {
        surface_temp_c: 15.0,
        ..Default::default()
    }
    .snapshot(site, 0, 0);
    solver::Input {
        physics: physics
            .then(|| hybrid::loaded().unwrap())
            .map(|model| motor::PhysicsMotor {
                model,
                params: model.flight(),
                sigma_rel: 0.08,
                residual: None,
                pad_pa: 91_000.0,
            }),
        cfg: flight::Config::reference(),
        weather: w,
        fit: motor::MotorFit::fit(&[motor::FitPoint::reference()]),
        target_m,
        tank_c: 15.0,
        tank_volume_l: crate::apogee_planner::DEFAULT_TANK_VOLUME_L,
        min_ullage: 0.15,
        min_fill_kg: 3.0,
        max_supercharge_psi: 800.0,
        limit_sources: vec!["test".into()],
        nominal_supercharge_psi: 750.0,
        launch_ms: 0,
        dt: 0.01,
        regulators: solver::Regulators::default(),
        launch_mass_window_kg: None,
        fill_tolerance_kg: 0.0,
        motor_correction: None,
        phase_correction: None,
        dispersion_scale: 1.0,
        band_basis: Default::default(),
    }
}

fn basis(fill: f64, target: Option<f64>) -> Basis {
    Basis {
        fill_kg: fill,
        fill_source: "test".into(),
        supercharge_psi: 750.0,
        supercharge_source: "test".into(),
        tank_temp_c: 15.0,
        tank_temp_source: "test".into(),
        target_apogee_m: target,
    }
}

/// The recorded 2026-11-16 fire as the thrust cell would send it: 100 Hz,
/// a 3.2 kg offset, 5 s before and after.
fn recorded_fire(t0: i64) -> (Vec<(i64, f64)>, f64, f64) {
    let (t, f) = flight::parse_curve(THRUST_CSV);
    let end = *t.last().unwrap();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let s = -5.0 + i as f64 * 0.01;
        if s > end + 5.0 {
            break;
        }
        let thrust = if (0.0..=end).contains(&s) {
            hybrid::interp(&t, &f, s)
        } else {
            0.0
        };
        out.push((
            t0 + (s * 1000.0).round() as i64,
            3.2 + thrust / measured::G0,
        ));
        i += 1;
    }
    let impulse: f64 = t
        .windows(2)
        .zip(f.windows(2))
        .map(|(a, b)| 0.5 * (b[0] + b[1]) * (a[1] - a[0]))
        .sum();
    let (on, off, _) = compute::burn_window(&t, &f).unwrap();
    (out, impulse, off - on)
}

fn row(data_type: &str, sender: &str, t_ms: i64, values: &[f32]) -> TelemetryRow {
    TelemetryRow {
        timestamp_ms: t_ms,
        data_type: data_type.into(),
        sender_id: sender.into(),
        values: values.iter().map(|v| Some(*v)).collect(),
        over_range: 0,
        over_range_low: 0,
    }
}

/// A prediction, a measured load-cell burn from the recorded fire and the
/// thrust cell live at `t0` (the contract fixture's block).
pub(super) fn example_inner(t0: i64) -> (Inner, solver::Input) {
    let input = input(3048.0, true);
    let (mut p, m) = compute::compute(&input, &basis(8.2, Some(3048.0)));
    p.created_ms = t0 - 60_000;
    let mut inner = Inner {
        prediction: Some(p),
        ..Default::default()
    };
    let env = compute::environment(&input);
    let liftoff_s = flight::fly(&input.cfg, &env, &m, input.dt).liftoff_s;
    inner.ctx = Some(DerivedCtx {
        cfg: input.cfg.clone(),
        env,
        motor: m,
        liftoff_s,
        ignition_s: 0.3,
        fill_pred_kg: 8.2,
    });
    let (fire, _, _) = recorded_fire(t0 - 20_000);
    for (t, kg) in fire {
        observe_into(
            &mut inner.buf,
            &row(
                "HTFP_LIVE",
                "HTFP",
                t,
                &[kg as f32, 40.0, 0.0, 700.0, 300.0],
            ),
            t,
        );
    }
    let last = inner.buf.cell[1].back().unwrap().0;
    inner.buf.cell_seen_ms[1] = Some(t0);
    measure(&mut inner, last + 100);
    (inner, input)
}

#[test]
fn the_required_impulse_search_is_monotonic_and_converges() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let input = input(2500.0, true);
    let env = compute::environment(&input);
    let (fm, _, _) = motor_at(&input, 7.0, 15.0, 750.0);
    let apogee = |k: f64| {
        flight::fly(
            &input.cfg,
            &env,
            &compute::impulse_scaled(&input, &fm.motor, k),
            input.dt,
        )
        .apogee_m
    };
    let mut last = 0.0;
    for k in [0.3, 0.6, 0.9, 1.2, 1.6, 2.2] {
        let a = apogee(k);
        assert!(a > last, "apogee rises with impulse: {k} -> {a}");
        last = a;
    }
    let (req, status, flights) = required_impulse(&input, &env, &fm.motor, 2500.0);
    assert_eq!(status, STATUS_OK);
    let req = req.unwrap();
    let a = apogee(req / fm.motor.impulse);
    assert!((a - 2500.0).abs() < 15.0, "{a}");
    assert!(flights < 30, "{flights}");
    // Out of reach either way.
    assert_eq!(
        required_impulse(&input, &env, &fm.motor, 200_000.0).1,
        STATUS_UNREACHABLE_HIGH
    );
    assert_eq!(
        required_impulse(&input, &env, &fm.motor, 1.0).1,
        STATUS_UNREACHABLE_LOW
    );
}

#[test]
fn the_block_has_phases_curves_and_derived_numbers() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let input = input(3048.0, true);
    let (p, _) = compute::compute(&input, &basis(8.0, Some(3048.0)));
    let ph = p.phases.as_ref().expect("phases");
    assert!(ph.liquid_burn_s > 1.0 && ph.vapour_burn_s > 0.1, "{ph:?}");
    assert!((ph.total_burn_s - ph.liquid_burn_s - ph.vapour_burn_s).abs() < 0.02);
    assert!(ph.ignition_s < ph.transition_s && ph.transition_s < ph.burnout_s);
    for id in [
        CURVE_THRUST,
        CURVE_CHAMBER,
        CURVE_TANK,
        CURVE_OX_FLOW,
        CURVE_FUEL_FLOW,
        CURVE_OF,
        CURVE_OX_LEFT,
    ] {
        let c = p.curves.iter().find(|c| c.id == id).expect(id);
        assert!(
            c.points.len() > 20 && c.points.len() <= compute::CURVE_POINTS + 1,
            "{id}"
        );
    }
    assert!(p.markers.iter().any(|m| m.kind == "transition"));
    let ids = |v: &[Scalar]| v.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
    for id in [
        "total_impulse_ns",
        "average_thrust_n",
        "peak_thrust_n",
        "isp_s",
        "motor_class",
        "fuel_burned_kg",
        "ox_residual_kg",
    ] {
        assert!(ids(&p.motor).contains(&id.to_string()), "{id}");
    }
    for id in [
        "apogee_m",
        "rail_exit_twr",
        "rail_exit_mps",
        "max_mach",
        "max_q_kpa",
        "max_accel_g",
        "time_to_apogee_s",
    ] {
        let s = p.flight.iter().find(|s| s.id == id).expect(id);
        assert!(s.value.unwrap() > 0.0, "{id}");
    }
    assert!(p.landing.is_some());
    let imp = &p.impulse;
    assert_eq!(imp.required_status, STATUS_OK);
    let (req, avail) = (imp.required_ns.unwrap(), imp.available_ns);
    assert!((imp.margin_ns.unwrap() - (avail - req)).abs() <= 1.0);
    // The fill for the required impulse gives about the target.
    if let Some(a) = imp.apogee_at_fill_for_required_m {
        assert!((a - 3048.0).abs() < 300.0, "{a}");
    }
    let sens: Vec<&str> = p.sensitivities.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(sens, ["fill_kg", "tank_temp_c", "supercharge_psi"]);
    assert!(p.sensitivities[0].apogee_m > 0.0, "more fill flies higher");
}

#[test]
fn the_fallback_motor_says_what_it_cannot_give() {
    let input = input(3048.0, false);
    let (p, _) = compute::compute(&input, &basis(8.0, Some(3048.0)));
    assert!(p.phases.is_none());
    assert_eq!(p.curves.len(), 1);
    assert_eq!(p.motor_model, "impulse_scaling");
    assert!(!p.unavailable.is_empty());
    assert!(p.impulse.required_ns.is_some());
}

#[test]
fn the_motor_class_letter() {
    assert_eq!(compute::motor_class(9192.0).unwrap().0, 'M');
    assert_eq!(compute::motor_class(2.0).unwrap().0, 'A');
    assert_eq!(compute::motor_class(10_241.0).unwrap().0, 'N');
    assert!(compute::motor_class(0.0).is_none());
}

#[test]
fn the_run_kind_follows_the_cell_the_mode_and_the_setting() {
    for mode in MODES {
        assert_eq!(effective_run_kind(RUN_FLIGHT, mode, Some(0)).0, RUN_FLIGHT);
        assert_eq!(
            effective_run_kind(RUN_TEST_FIRE, mode, None).0,
            RUN_TEST_FIRE
        );
        let (k, why) = effective_run_kind(RUN_AUTO, mode, Some(1));
        assert_eq!(k, RUN_TEST_FIRE);
        assert_eq!(why, "1000 kg thrust cell (HTFP) live");
        let expect = if mode == Mode::TestFire {
            RUN_TEST_FIRE
        } else {
            RUN_FLIGHT
        };
        assert_eq!(effective_run_kind(RUN_AUTO, mode, None).0, expect);
    }
}

#[test]
fn auto_flips_to_test_fire_while_the_cell_is_live_in_hitl_too() {
    let t0 = 1_800_000_000_000;
    for (data_type, sender, values) in [
        ("HTFP_LIVE", "HTFP", vec![12.0, 40.0, 0.0, 700.0, 0.0]),
        ("LOADCELL_WEIGHT_KG", "DAQ", vec![12.0]),
    ] {
        let mut inner = Inner::default();
        let v = |inner: &Inner, now: i64| block(inner, RUN_AUTO, Mode::Hitl, now);
        assert_eq!(v(&inner, t0)["run_kind"]["effective"], RUN_FLIGHT);
        observe_into(&mut inner.buf, &row(data_type, sender, t0, &values), t0);
        let live = v(&inner, t0 + 500);
        assert_eq!(live["run_kind"]["effective"], RUN_TEST_FIRE);
        assert_eq!(live["run_kind"]["thrust_cell"]["source"], sender);
        // Silent past the stand-in timing: back to a flight.
        assert_eq!(
            v(&inner, t0 + CELL_LIVE_MS + 1)["run_kind"]["effective"],
            RUN_FLIGHT
        );
        // A non-finite value is no value.
        let mut nan = Inner::default();
        observe_into(&mut nan.buf, &row(data_type, sender, t0, &[f32::NAN]), t0);
        assert_eq!(v(&nan, t0)["run_kind"]["effective"], RUN_FLIGHT);
    }
}

#[test]
fn the_full_block_is_published_in_every_mode_and_run_kind() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let t0 = 1_800_000_000_000;
    let (inner, _) = example_inner(t0);
    for mode in MODES {
        for setting in [RUN_AUTO, RUN_FLIGHT, RUN_TEST_FIRE] {
            let b = block(&inner, setting, mode, t0);
            let p = &b["prediction"];
            assert_eq!(b["available"], true);
            assert!(p["impulse"]["required_ns"].as_f64().unwrap() > 0.0);
            assert!(p["phases"]["liquid_burn_s"].as_f64().unwrap() > 0.0);
            assert!(p["phases"]["vapour_burn_s"].as_f64().unwrap() > 0.0);
            assert_eq!(p["curves"].as_array().unwrap().len(), 7);
            assert_eq!(p["sensitivities"].as_array().unwrap().len(), 3);
            assert!(p["flight"].as_array().unwrap().len() >= 7);
            assert!(p["landing"]["lat_deg"].is_number(), "landing kept");
            assert!(b["summary"]["margin_ns"].is_number());
            assert_eq!(b["overlays"].as_array().unwrap().len(), 3);
            let heading = if b["run_kind"]["effective"] == RUN_TEST_FIRE {
                "Apogee if flown"
            } else {
                "Flight"
            };
            assert_eq!(b["run_kind"]["flight_heading"], heading);
        }
    }
}

#[test]
fn the_recorded_fire_measures_its_impulse_burn_time_and_knee() {
    let t0 = 1_800_000_000_000;
    let (samples, impulse, burn) = recorded_fire(t0);
    let m = measured::load_cell_burn(&samples, &[], "Measured", t0 + 60_000).unwrap();
    assert!(m.complete);
    assert!((m.tare_kg.unwrap() - 3.2).abs() < 0.05);
    let got = m.total_impulse_ns.unwrap();
    assert!((got - impulse).abs() / impulse < 0.02, "{got} vs {impulse}");
    let bt = m.burn_time_s.unwrap();
    assert!((bt - burn).abs() < 0.15, "{bt} vs {burn}");
    let tr = m.transition_s.expect("the knee on the recorded thrust");
    assert!(tr > 1.0 && tr < bt, "{tr}");
    assert!((m.liquid_burn_s.unwrap() + m.vapour_burn_s.unwrap() - bt).abs() < 0.3);
    // Mid-burn: not complete, no burn time yet.
    let half: Vec<(i64, f64)> = samples
        .iter()
        .copied()
        .filter(|s| s.0 < t0 + 2_000)
        .collect();
    let live = measured::load_cell_burn(&half, &[], "Measured", t0 + 2_000).unwrap();
    assert!(!live.complete && live.burn_time_s.is_none());
    assert!(live.total_impulse_ns.unwrap() < got);
    assert!(!live.data_ended, "still coming in");
}

/// Data that stops under thrust is no finished burn, however long ago it
/// stopped and however high the thrust was.
#[test]
fn data_that_stops_under_thrust_ended_during_the_burn() {
    let t0 = 1_800_000_000_000;
    let reading = |t: f64, kg: f64| match t {
        t if t < 0.0 => 2.0,
        t if t < 4.0 => 2.0 + kg * (1.0 - 0.05 * t) * (1.0 + 0.01 * (t * 331.0).sin()),
        _ => 2.0,
    };
    let of = |kg: f64, end_s: f64, now_s: f64| {
        let samples: Vec<(i64, f64)> = (-400..)
            .map(|i| f64::from(i) / 100.0)
            .take_while(|t| *t <= end_s)
            .map(|t| (t0 + (t * 1000.0).round() as i64, reading(t, kg)))
            .collect();
        let now = t0 + (now_s * 1000.0) as i64;
        measured::load_cell_burn(&samples, &[], "Measured", now).unwrap()
    };
    for kg in [400.0, 620.0, 900.0] {
        for end_s in [0.5, 2.0, 3.9] {
            assert!(!of(kg, end_s, end_s + 1.0).data_ended);
            for silent_s in [6.0, 3_600.0] {
                let m = of(kg, end_s, end_s + silent_s);
                assert!(m.data_ended && !m.complete, "{kg} kg, {end_s} s");
                assert!(m.burn_time_s.is_none() && m.transition_s.is_none());
                assert!(m.notes[0].starts_with("Data ended during the burn"));
                assert!(m.notes[0].contains("at least"), "{}", m.notes[0]);
                let rows = measured::comparison(&MotorPrediction::default(), &m);
                assert!(rows.iter().all(|r| r.measured.is_none()), "{rows:?}");
            }
        }
        // The end of the burn is in the data: 0.4 s of it are enough.
        for (end_s, now_s) in [(4.4, 10.0), (6.0, 6.0), (6.0, 60.0)] {
            let m = of(kg, end_s, now_s);
            assert!(m.complete && !m.data_ended, "{kg} kg, {end_s} s");
            assert!((m.burn_time_s.unwrap() - 4.0).abs() < 0.11);
        }
    }
}

/// A flight of the predictor's own model, sampled as the rocket would send
/// it at 20 Hz from 2 s before ignition: the accelerometer (specific force on
/// the body axis, here z, taken along the velocity once moving: +1 g on the
/// pad), the ENU velocity and the altitude.
fn synthetic_flight(
    input: &solver::Input,
    m: &flight::Motor,
    t0: i64,
) -> (Vec<(i64, [f64; 3])>, Vec<(i64, [f64; 3])>, Vec<(i64, f64)>) {
    let env = compute::environment(input);
    let mut tr = flight::Trace::new(0.05, 1.0);
    flight::fly_traced(&input.cfg, &env, m, input.dt, Some(&mut tr));
    let pts: Vec<_> = tr
        .points
        .iter()
        .filter(|p| matches!(p.phase, "pad" | "boost" | "coast"))
        .collect();
    let g = flight::gravity(env.site_lat_deg, env.site_msl_m);
    let (mut acc, mut vel, mut alt) = (Vec::new(), Vec::new(), Vec::new());
    // Two seconds on the pad before ignition: +1 g on the body axis.
    for i in 0..40 {
        let t = t0 - 2_000 + i * 50;
        acc.push((t, [0.0, 0.0, g]));
        vel.push((t, [0.0; 3]));
        alt.push((t, 0.0));
    }
    for w in pts.windows(3) {
        let dt = w[2].t - w[0].t;
        if dt <= 0.0 {
            continue;
        }
        let a: Vec<f64> = (0..3).map(|i| (w[2].vel[i] - w[0].vel[i]) / dt).collect();
        let f = [a[0], a[1], a[2] + g];
        let v = w[1].vel;
        let s = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let along = if s > 0.5 {
            (f[0] * v[0] + f[1] * v[1] + f[2] * v[2]) / s
        } else {
            f[2]
        };
        let t = t0 + (w[1].t * 1000.0).round() as i64;
        acc.push((t, [0.0, 0.0, along]));
        vel.push((t, v));
        alt.push((t, w[1].pos[2]));
    }
    (acc, vel, alt)
}

#[test]
fn derived_thrust_rebuilds_the_impulse_of_a_known_flight() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let input = input(3048.0, true);
    let (fm, _, _) = motor_at(&input, 8.0, 15.0, 750.0);
    let env = compute::environment(&input);
    let r = flight::fly(&input.cfg, &env, &fm.motor, input.dt);
    let t0 = 1_800_000_000_000;
    let (acc, vel, alt) = synthetic_flight(&input, &fm.motor, t0);
    let (on, _, _) = compute::burn_window(&fm.motor.t, &fm.motor.f).unwrap();
    let model = derived::Model {
        cfg: &input.cfg,
        env: &env,
        motor: &fm.motor,
        liftoff_s: r.liftoff_s,
        ignition_s: on,
        fill_pred_kg: 8.0,
        fill_loaded_kg: 8.0,
    };
    // The thrust after liftoff at the flight's altitude (the motor gains
    // (p_pad - p) x exit area): what the trajectory can show.
    let truth: f64 = alt
        .windows(2)
        .map(|w| {
            let tb = (w[0].0 - t0) as f64 / 1000.0;
            let (_, p_air, _, _, _) = flight::atmosphere(
                env.site_msl_m + w[0].1.max(0.0),
                env.temp_offset_k,
                env.p_sl_pa,
            );
            let f = if tb >= r.liftoff_s {
                fm.motor.thrust_at(tb, p_air)
            } else {
                0.0
            };
            f * (w[1].0 - w[0].0) as f64 / 1000.0
        })
        .sum();
    for (form, accel) in [("imu", acc.as_slice()), ("kinematic", &[][..])] {
        let d = derived::RocketData {
            accel,
            vel: &vel,
            alt: &alt,
            tank: &[],
        };
        let m = derived::derived_burn(&d, &model).expect(form);
        assert_eq!(m.form.as_deref(), Some(form));
        assert!(m.complete, "{form}");
        let got = m.total_impulse_ns.unwrap();
        let tol = if form == "imu" { 0.05 } else { 0.10 };
        assert!(
            (got - truth).abs() / truth < tol,
            "{form}: {got} vs {truth}"
        );
        let [lo, hi] = m.impulse_band_ns.unwrap();
        assert!(lo < got && got < hi, "{form}: {lo} {got} {hi}");
        assert_eq!(m.source, SOURCE_DERIVED);
    }
}

#[test]
fn the_measured_source_switches_and_both_are_published() {
    let Some(_) = hybrid::loaded_or_skip() else {
        return;
    };
    let t0 = 1_800_000_000_000;
    let (mut inner, input) = example_inner(t0);
    // A flight on the same motor, sampled: the derived burn too.
    let ctx = inner.ctx.clone().unwrap();
    let (acc, vel, alt) = synthetic_flight(&input, &ctx.motor, t0 - 10_000);
    for (t, f) in acc {
        push(&mut inner.buf.accel, t, f);
    }
    for (t, v) in vel {
        push(&mut inner.buf.vel, t, v);
    }
    for (t, a) in alt {
        push(&mut inner.buf.alt, t, a);
    }
    measure(&mut inner, t0);
    let live = block(&inner, RUN_AUTO, Mode::Hitl, t0);
    let m = &live["measured"];
    assert!(m["load_cell"].is_object() && m["trajectory_weather"].is_object());
    assert_eq!(m["measured_thrust_source"], SOURCE_LOAD_CELL);
    assert_eq!(m["label"], "Measured: 1000 kg thrust cell (HTFP)");
    assert!(!m["comparison"].as_array().unwrap().is_empty());
    // The cell goes silent: the derived thrust is the measured one.
    inner.load_cell.as_mut().unwrap().data_ended = true;
    let cut = block(&inner, RUN_AUTO, Mode::Hitl, t0);
    assert_eq!(
        cut["measured"]["label"],
        "Measured: 1000 kg thrust cell (HTFP): data ended during the burn"
    );
    inner.load_cell.as_mut().unwrap().data_ended = false;
    let later = block(&inner, RUN_AUTO, Mode::Hitl, t0 + CELL_LIVE_MS + 1);
    assert_eq!(later["measured"]["measured_thrust_source"], SOURCE_DERIVED);
    assert_eq!(later["measured"]["label"], LABEL_DERIVED);
    // Neither: none.
    let empty = block(&Inner::default(), RUN_AUTO, Mode::Normal, t0);
    assert_eq!(empty["measured"]["measured_thrust_source"], SOURCE_NONE);
    assert_eq!(empty["available"], false);
}

#[test]
fn comparison_rows_carry_their_error() {
    let r = measured::comparison_row("x", "X", "N·s", Some(1000.0), Some(1100.0));
    assert_eq!(r.error, Some(100.0));
    assert_eq!(r.error_pct, Some(10.0));
    let r = measured::comparison_row("x", "X", "s", Some(2.0), None);
    assert!(r.error.is_none() && r.error_pct.is_none());
}

#[test]
fn the_thrust_cell_matches_the_stations_own_definitions() {
    use crate::burn_report::merge::{self, Channel as C};
    assert_eq!(
        (THRUST_CELL[0].data_type, THRUST_CELL[0].sender),
        C::Kg1000.gs_type()
    );
    assert_eq!(
        (TANK_CELL[0].data_type, TANK_CELL[0].sender),
        C::Kg50.gs_type()
    );
    assert_eq!(CHAMBER_PT[0].data_type, C::Chamber.gs_type().0);
    for (cell, ch) in [
        (&THRUST_CELL[1], C::Kg1000),
        (&TANK_CELL[1], C::Kg50),
        (&CHAMBER_PT[1], C::Chamber),
    ] {
        assert_eq!(cell.data_type, merge::HTFP_LIVE_TYPE);
        assert_eq!(cell.sender, merge::HTFP_LIVE_SENDER);
        let i = merge::HTFP_LIVE_INDEX.iter().find(|x| x.0 == ch).unwrap().1;
        assert_eq!(cell.index, i);
    }
    // The layouts stand the HTFP's KG1000 in for the DAQ's.
    let layout: serde_json::Value =
        serde_json::from_str(include_str!("../../layout/layout.json")).unwrap();
    assert!(layout["stand_ins"].as_array().unwrap().iter().any(|s| {
        s["channel"]["data_type"] == THRUST_CELL[0].data_type
            && s["source"]["data_type"] == THRUST_CELL[1].data_type
            && s["source"]["index"] == THRUST_CELL[1].index
    }));
}
