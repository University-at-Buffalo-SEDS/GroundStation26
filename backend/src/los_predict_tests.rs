use super::*;
use crate::apogee_planner::weather::{ManualWeather, Site};

const SITE: Site = Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.016,
};

/// The nominal_10k mock flight's GPS track: (t s, lat, lon, alt MSL).
fn mock_gps() -> Vec<(f64, f64, f64, f64)> {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../test-data/igt/nominal_10k/IGT/GPS0.CSV"
    ))
    .unwrap()
    .lines()
    .skip(1)
    .map(|l| {
        let v: Vec<f64> = l.split(',').map(|x| x.parse().unwrap()).collect();
        (v[0] / 1000.0, v[1], v[2], v[3])
    })
    .collect()
}

fn mock_model() -> Model {
    // The mock flight's weather (summary.json): 4 m/s from 300°, 30 °C at the pad.
    let w = ManualWeather {
        surface_temp_c: 30.0,
        wind_mps: 4.0,
        wind_from_deg: 300.0,
        gust_mps: 1.0,
        ..Default::default()
    };
    Model::from_weather(&w.snapshot(SITE, 0, 0), SITE)
}

/// The mock flight's phase at t (summary.json events).
fn mock_phase(t: f64) -> Option<Phase> {
    match t {
        t if t < 19.395 => Some(Phase::Boost),
        t if t < 37.785 => Some(Phase::Coast),
        t if t < 141.272 => Some(Phase::Drogue),
        t if t < 204.03 => Some(Phase::Main),
        _ => None,
    }
}

fn fix_at(gps: &[(f64, f64, f64, f64)], t: f64, origin: &Origin) -> LastFix {
    let i = gps.iter().position(|g| g.0 >= t).unwrap();
    let j = gps.iter().position(|g| g.0 >= t - 2.0).unwrap();
    let (a, b) = (gps[i], gps[j]);
    let (e1, n1) = origin.en(a.1, a.2);
    let (e0, n0) = origin.en(b.1, b.2);
    let dt = a.0 - b.0;
    LastFix {
        t_ms: (a.0 * 1000.0) as i64,
        lat_deg: a.1,
        lon_deg: a.2,
        alt_msl_m: a.3,
        ve_mps: Some((e1 - e0) / dt),
        vn_mps: Some((n1 - n0) / dt),
        vu_mps: Some((a.3 - b.3) / dt),
        source: Some("FC GPS".into()),
    }
}

fn gps_at(gps: &[(f64, f64, f64, f64)], t: f64) -> (f64, f64, f64, f64) {
    *gps.iter().find(|g| g.0 >= t).unwrap_or(gps.last().unwrap())
}

/// Cuts the mock flight's signal at points along the flight and checks the
/// predicted landing against where it landed, and the predicted position 20 s
/// after the cut against the track. Printed with --nocapture.
#[test]
fn signal_cuts_on_the_mock_flight_predict_the_landing() {
    let gps = mock_gps();
    let m = mock_model();
    let land = gps_at(&gps, 206.0);
    println!(
        "cut s | phase   | landing error m | 95% ellipse m | +20 s position error m | in 95% area"
    );
    for (cut, max_err) in [
        (25.0, 400.0),
        (36.0, 300.0),
        (45.0, 250.0),
        (80.0, 200.0),
        (120.0, 150.0),
        (145.0, 80.0),
        (180.0, 60.0),
    ] {
        let fix = fix_at(&gps, cut, &m.origin);
        let phase = mock_phase(cut);
        let started = std::time::Instant::now();
        let p = predict(&m, &fix, phase, 20.0, SAMPLES, 1);
        let cpu = started.elapsed();
        let (llat, llon) = m.origin.lat_lon(p.landing_en.0, p.landing_en.1);
        let (err, _) = distance_bearing(llat, llon, land.1, land.2);
        let (plat, plon) = m.origin.lat_lon(p.now_enu[0], p.now_enu[1]);
        let truth = gps_at(&gps, cut + 20.0);
        let (now_err, _) = distance_bearing(plat, plon, truth.1, truth.2);
        let el = p.landing_ellipse.unwrap();
        // Is the true landing inside the 95 % ellipse?
        let (te, tn) = m.origin.en(land.1, land.2);
        let b = el.major_bearing_deg.to_radians();
        let (de, dn) = (te - el.e, tn - el.n);
        let (x, y) = (de * b.sin() + dn * b.cos(), de * b.cos() - dn * b.sin());
        let inside = (x / el.semi_major_m).powi(2) + (y / el.semi_minor_m.max(0.5)).powi(2) <= 1.0;
        println!(
            "{cut:5.0} | {:7} | {err:15.0} | {:6.0} x {:4.0} | {now_err:22.0} | {inside}  ({cpu:?})",
            format!("{phase:?}")
                .to_lowercase()
                .replace("some(", "")
                .replace(')', ""),
            el.semi_major_m,
            el.semi_minor_m
        );
        assert!(err < max_err, "cut at {cut} s: landing error {err:.0} m");
        assert!(
            now_err < 150.0,
            "cut at {cut} s: position error {now_err:.0} m 20 s later"
        );
    }
}

/// The station's pre-flight plan of the mock flight (its motor, site and wind):
/// the ascent a boost cut is flown on along.
fn mock_plan_ascent() -> planner::PlannedAscent {
    let summary: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../test-data/igt/nominal_10k/summary.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let mut cfg = flight::Config::reference();
    cfg.motor.total_impulse_ns = summary["motor"]["total_impulse_ns"].as_f64();
    cfg.motor.scale_propellant_with_impulse = true;
    let m = mock_model();
    let motor = flight::Motor::from_config(&cfg.motor, flight::THRUST_CSV);
    let mut tr = flight::Trace::new(0.05, 0.5);
    flight::fly_traced(&cfg, &m.env, &motor, 0.002, Some(&mut tr));
    std::sync::Arc::new(
        tr.points
            .iter()
            .filter(|p| matches!(p.phase, "boost" | "coast"))
            .map(|p| (p.t, p.pos, p.phase == "boost"))
            .collect(),
    )
}

/// A cut in the boost (the motor still burning) is flown on along the planned
/// ascent; without a plan the estimate falls far short. The mock flight's GPS
/// has no lock from ignition to burnout (as on a real boost), so the recorded
/// cut is the last pad fix; the synthetic ones are fixes on the planned track.
#[test]
fn a_boost_cut_follows_the_planned_ascent() {
    let gps = mock_gps();
    let mut m = mock_model();
    let land = gps_at(&gps, 206.0);
    let apogee_true = gps.iter().map(|g| g.3).fold(f64::MIN, f64::max) - SITE.alt_msl_m;
    let plan = mock_plan_ascent();
    let mut fixes = vec![("recorded pad fix 10.3 s", fix_at(&gps, 10.3, &m.origin))];
    for t in [3.0, 6.0] {
        let p = plan.iter().find(|p| p.0 >= t).unwrap();
        let (lat, lon) = m.origin.lat_lon(p.1[0], p.1[1]);
        fixes.push((
            if t < 4.0 {
                "synthetic 3 s into the burn"
            } else {
                "synthetic 6 s into the burn"
            },
            LastFix {
                t_ms: 0,
                lat_deg: lat,
                lon_deg: lon,
                alt_msl_m: SITE.alt_msl_m + p.1[2],
                ve_mps: None,
                vn_mps: None,
                vu_mps: None,
                source: Some("test".into()),
            },
        ));
    }
    for (what, fix) in fixes {
        m.planned_ascent = None;
        let bare = predict(&m, &fix, Some(Phase::Boost), 20.0, 16, 1);
        m.planned_ascent = Some(plan.clone());
        let p = predict(&m, &fix, Some(Phase::Boost), 20.0, 16, 1);
        let err = |p: &Prediction| {
            let (a, b) = m.origin.lat_lon(p.landing_en.0, p.landing_en.1);
            distance_bearing(a, b, land.1, land.2).0
        };
        let apogee = p.path.iter().map(|x| x.1[2]).fold(f64::MIN, f64::max);
        let el = p.landing_ellipse.unwrap();
        println!(
            "{what}: landing error {:.0} m with the plan ({:.0} m without), apogee {apogee:.0} m (true {apogee_true:.0} m), 95% zone {:.0} x {:.0} m",
            err(&p),
            err(&bare),
            el.semi_major_m,
            el.semi_minor_m
        );
        assert!(err(&p) < err(&bare), "the plan helps: {what}");
        assert!(err(&p) < 400.0, "{what}: {:.0} m", err(&p));
        assert!(
            (apogee / apogee_true - 1.0).abs() < 0.1,
            "{apogee} vs {apogee_true}"
        );
        // The motor's uncertainty opens the zone.
        assert!(el.semi_major_m > 100.0);
    }
}

#[test]
fn uncertainty_grows_with_time_since_the_fix() {
    let gps = mock_gps();
    let m = mock_model();
    let fix = fix_at(&gps, 60.0, &m.origin);
    let a = predict(&m, &fix, Some(Phase::Drogue), 5.0, SAMPLES, 1)
        .now_ellipse
        .unwrap();
    let b = predict(&m, &fix, Some(Phase::Drogue), 60.0, SAMPLES, 1)
        .now_ellipse
        .unwrap();
    assert!(b.semi_major_m > 2.0 * a.semi_major_m, "{a:?} {b:?}");
    // After the landing the position stops at the landing point.
    let p = predict(&m, &fix, Some(Phase::Drogue), 2000.0, 0, 1);
    assert_eq!(p.phase_now, "landed");
    assert_eq!(p.landing_in_s, 0.0);
    assert!(((p.now_enu[0], p.now_enu[1]).0 - p.landing_en.0).abs() < 1e-9);
}

#[test]
fn a_climbing_fix_coasts_to_apogee_first() {
    let m = mock_model();
    let fix = LastFix {
        t_ms: 0,
        lat_deg: SITE.lat_deg,
        lon_deg: SITE.lon_deg,
        alt_msl_m: SITE.alt_msl_m + 1500.0,
        ve_mps: Some(0.0),
        vn_mps: Some(0.0),
        vu_mps: Some(150.0),
        source: None,
    };
    let p = predict(&m, &fix, Some(Phase::Coast), 5.0, 0, 1);
    assert!(
        p.now_enu[2] > 1500.0 + 400.0,
        "still climbing: {:?}",
        p.now_enu
    );
    let top = p.path.iter().map(|x| x.1[2]).fold(0.0, f64::max);
    assert!(top > 2300.0 && top < 3200.0, "{top}");
    assert_eq!(p.path.first().unwrap().0, "coast");
    assert!(p.path.iter().any(|x| x.0 == "drogue") && p.path.iter().any(|x| x.0 == "main"));
}

#[test]
fn the_route_view_has_the_overlay() {
    let gps = mock_gps();
    let m = mock_model();
    let fix = fix_at(&gps, 100.0, &m.origin);
    let p = predict(&m, &fix, Some(Phase::Drogue), 12.0, 16, 1);
    let v = prediction_json(&m, &fix, &p, 12.0, Some((31.75, -102.05)));
    let ov = &v["overlay"];
    assert_eq!(ov["kind"], "los_prediction");
    assert_eq!(ov["label"], LABEL);
    let kinds: Vec<&str> = ov["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["last_fix", "predicted_position", "landing"]);
    let areas: Vec<&str> = ov["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["kind"].as_str().unwrap())
        .collect();
    assert_eq!(areas, ["position_uncertainty", "landing_ellipse"]);
    assert_eq!(ov["tracks"][0]["phase"], "drogue");
    assert!(v["from_station"]["distance_m"].as_f64().unwrap() > 100.0);
    assert!(v["landing"]["in_s"].as_f64().unwrap() > 30.0);
    assert_eq!(v["phase"], "drogue");
}

#[test]
fn the_last_fix_velocity_comes_from_the_track() {
    let o = Origin {
        lat_deg: SITE.lat_deg,
        lon_deg: SITE.lon_deg,
        alt_msl_m: SITE.alt_msl_m,
    };
    let mut fixes = VecDeque::new();
    for k in 0..=30 {
        let t = k as f64 * 0.1;
        let (lat, lon) = o.lat_lon(4.0 * t, -2.0 * t);
        fixes.push_back(Gps {
            t_ms: (t * 1000.0) as i64,
            lat,
            lon,
            alt: 2000.0 - 25.0 * t,
            rf: false,
            nav: NavExtra::default(),
        });
    }
    let f = last_fix(&fixes, &o).unwrap();
    assert!(
        (f.ve_mps.unwrap() - 4.0).abs() < 0.05
            && (f.vn_mps.unwrap() + 2.0).abs() < 0.05
            && (f.vu_mps.unwrap() + 25.0).abs() < 0.05,
        "{f:?}"
    );
    assert_eq!(f.t_ms, 3000);
}

/// The live state machine: packets stop in flight, the station predicts; a
/// GPS fix comes back and the error is logged. (The module state is global, so
/// this is the only test that drives it.) It runs in its own test process:
/// other tests reload that global state (`igt::load_persisted` points the log
/// at their own directory, rows from any FC sender reach `observe_row`), and
/// under host load such a reload landed mid-test and moved the log away.
#[tokio::test]
async fn live_loss_and_return_of_signal() {
    if crate::operator_queue::isolated_case(module_path!(), "live_loss_and_return_of_signal") {
        return;
    }
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    load(root.0.clone());
    *state.state.lock().unwrap() = FlightState::Descent;
    let gps = mock_gps();
    let now = now_ms();
    // The track up to 100 s, received 20 s ago.
    let base = now - 20_000 - 100_000;
    for g in gps.iter().filter(|g| g.0 >= 90.0 && g.0 <= 100.0) {
        let row = TelemetryRow::marked(
            base + (g.0 * 1000.0) as i64,
            "GPS_DATA".into(),
            "FC".into(),
            vec![Some(g.1 as f32), Some(g.2 as f32), Some(g.3 as f32)],
        );
        observe_row(&row);
    }
    tick(&state);
    let v = view(&state);
    assert_eq!(v["state"], "predicting", "{v}");
    assert_eq!(v["label"], LABEL);
    assert!(v["overlay"]["markers"].is_array());
    assert!(v["since_fix_s"].as_f64().unwrap() >= 19.0);
    assert!(watch_target().is_some());
    // The predicted landing area is now the recovery search's target.
    let search = state.recovery_search.status_body(now);
    assert_eq!(search["target"]["source"], "los_prediction", "{search}");
    assert!(v["basis"].as_str().unwrap().contains("No packets"), "{v}");
    // Packets come back without a position (barometer only): still an
    // estimate, now saying so; a reported main deployment moves it on.
    observe_row(&TelemetryRow::marked(
        now,
        "BAROMETER_DATA".into(),
        "FC".into(),
        vec![Some(900.0), Some(90_000.0), Some(20.0)],
    ));
    *state.state.lock().unwrap() = FlightState::Reefing;
    tick(&state);
    let v = view(&state);
    assert_eq!(v["state"], "predicting", "{v}");
    assert!(v["basis"].as_str().unwrap().contains("no position"), "{v}");
    assert_eq!(v["deployments_seen"]["main"], true, "{v}");
    *state.state.lock().unwrap() = FlightState::Descent;
    // Signal back: a fix at the true position 20 s after the last one.
    let truth = gps_at(&gps, 120.0);
    observe_row(&TelemetryRow::marked(
        now,
        "GPS_DATA".into(),
        "FC".into(),
        vec![
            Some(truth.1 as f32),
            Some(truth.2 as f32),
            Some(truth.3 as f32),
        ],
    ));
    tick(&state);
    let v = view(&state);
    assert_eq!(v["state"], "resolved", "{v}");
    let c = &v["comparison"];
    assert_eq!(c["resolved_by"], "gps_fix");
    let err = c["error_m"].as_f64().unwrap();
    assert!(err < 300.0, "{c}");
    assert_eq!(v["history"].as_array().unwrap().len(), 1);
    assert!(watch_target().is_none());
    let log = std::fs::read_to_string(root.0.join(DIR).join(LOG_FILE)).unwrap();
    assert_eq!(log.lines().count(), 1);
    // Out of flight: idle.
    *state.state.lock().unwrap() = FlightState::Landed;
    tick(&state);
    assert_ne!(view(&state)["state"], "predicting");
}

#[tokio::test]
async fn simulate_validates_and_predicts() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    let body = json!({"last_fix": {"t_ms": 0, "lat_deg": 31.76, "lon_deg": -102.04, "alt_msl_m": 2500.0}, "phase": "drogue", "elapsed_s": 30.0, "site": SITE});
    let v = simulate(&state, body.to_string().as_bytes()).unwrap();
    assert_eq!(v["state"], "predicting");
    assert_eq!(v["simulated"], true);
    assert!(v["predicted_now"]["alt_agl_m"].as_f64().unwrap() < 1610.0);
    assert!(simulate(&state, br#"{"last_fix": {"t_ms": 0, "lat_deg": 91, "lon_deg": 0, "alt_msl_m": 0}, "elapsed_s": 1}"#).is_err());
    assert!(simulate(&state, br#"{"last_fix": {"t_ms": 0, "lat_deg": 1, "lon_deg": 0, "alt_msl_m": 0}, "elapsed_s": 1, "phase": "orbit"}"#).is_err());
}

// ------------------------------------------------------------ in-flight data

/// A drogue descent through a true wind profile, observed at 1 Hz by GPS
/// (the drift observations the station builds from the fixes), and its landing.
fn descent_in(
    m: &Model,
    true_wind: &flight::WindProfile,
    from_h: f64,
    rate_k: f64,
) -> (Vec<DriftObs>, flight::Trace) {
    let mut env = m.env.clone();
    env.wind = true_wind.clone();
    let mut tr = flight::Trace::new(1.0, 1.0);
    flight::descend(
        &m.cfg,
        &env,
        flight::DescentStart {
            e: 0.0,
            n: 0.0,
            h: from_h,
            t: 0.0,
            drogue_in_s: None,
            main_open: false,
        },
        flight::DescentScale {
            drogue_rate: rate_k,
            main_rate: rate_k,
        },
        0.05,
        Some(&mut tr),
    );
    let obs = tr
        .points
        .windows(2)
        .map(|w| {
            let dt = w[1].t - w[0].t;
            DriftObs {
                t_ms: (w[1].t * 1000.0) as i64,
                h_agl: 0.5 * (w[0].pos[2] + w[1].pos[2]),
                ve: (w[1].pos[0] - w[0].pos[0]) / dt,
                vn: (w[1].pos[1] - w[0].pos[1]) / dt,
                vu: (w[1].pos[2] - w[0].pos[2]) / dt,
            }
        })
        .collect();
    (obs, tr)
}

/// The forecast is wrong (4 m/s from 300° against a true 9 m/s from 250°): the
/// winds the rocket drifted with under the drogue replace the forecast where
/// it has been and correct it below, and the landing predicted at a cut 60 s
/// into the descent moves most of the way to the true landing.
#[test]
fn measured_winds_correct_a_wrong_forecast() {
    let m = mock_model();
    let truth = flight::WindProfile::power_law(9.0, 250.0, 0.14, 1.4);
    let (obs, tr) = descent_in(&m, &truth, 3000.0, 1.0);
    let land = tr.points.last().unwrap().pos;
    let cut = tr.points.iter().find(|p| p.t >= 60.0).unwrap();
    let (lat, lon) = m.origin.lat_lon(cut.pos[0], cut.pos[1]);
    let fix = LastFix {
        t_ms: (cut.t * 1000.0) as i64,
        lat_deg: lat,
        lon_deg: lon,
        alt_msl_m: m.origin.alt_msl_m + cut.pos[2],
        ve_mps: Some(cut.vel[0]),
        vn_mps: Some(cut.vel[1]),
        vu_mps: Some(cut.vel[2]),
        source: None,
    };
    let seen: Vec<DriftObs> = obs.iter().filter(|o| o.t_ms <= fix.t_ms).copied().collect();
    let err = |m: &Model| {
        let p = predict(m, &fix, Some(Phase::Drogue), 0.0, 0, 1);
        ((p.landing_en.0 - land[0]).powi(2) + (p.landing_en.1 - land[1]).powi(2)).sqrt()
    };
    let before = err(&m);
    let mut learned = m.clone();
    let items = learned.with_flight_data(&seen, fix.t_ms, Some(Phase::Drogue));
    let after = err(&learned);
    println!(
        "landing error: forecast only {before:.0} m, with the measured winds {after:.0} m; {items:?}"
    );
    assert!(after < 0.6 * before, "{before} -> {after}");
    assert!(
        items.iter().any(|i| i["kind"] == "measured_wind"),
        "{items:?}"
    );
    // The measured layers narrow the wind uncertainty.
    assert!(learned.wind_speed_rel < m.wind_speed_rel);
}

/// The canopy falls 20 % faster than the vehicle's rate: the measured rate
/// flies the rest of the descent, and the landing time follows.
#[test]
fn a_measured_descent_rate_flies_the_rest_of_the_descent() {
    let m = mock_model();
    let (obs, tr) = descent_in(&m, &m.env.wind, 2500.0, 1.2);
    let cut = tr.points.iter().find(|p| p.t >= 30.0).unwrap();
    let land_t = tr
        .points
        .iter()
        .find(|p| p.pos[2] <= m.cfg.recovery.main_deploy_alt_agl_m)
        .unwrap()
        .t;
    let (lat, lon) = m.origin.lat_lon(cut.pos[0], cut.pos[1]);
    let fix = LastFix {
        t_ms: (cut.t * 1000.0) as i64,
        lat_deg: lat,
        lon_deg: lon,
        alt_msl_m: m.origin.alt_msl_m + cut.pos[2],
        ve_mps: None,
        vn_mps: None,
        vu_mps: Some(cut.vel[2]),
        source: None,
    };
    let seen: Vec<DriftObs> = obs.iter().filter(|o| o.t_ms <= fix.t_ms).copied().collect();
    let mut learned = m.clone();
    let items = learned.with_flight_data(&seen, fix.t_ms, Some(Phase::Drogue));
    let rate = items.iter().find(|i| i["kind"] == "descent_rate").unwrap();
    assert!(
        (rate["scale"].as_f64().unwrap() - 1.2).abs() < 0.03,
        "{rate}"
    );
    assert_eq!(learned.rate_scale.main_rate, 1.0, "the main is not out yet");
    // Time to the main's altitude: the model's rate is 20 % late, the measured one is on time.
    let to_main = |m: &Model| {
        let tr = fly_from(
            m,
            &m.env,
            m.rate_scale,
            [0.0, 0.0, cut.pos[2]],
            [0.0, 0.0, cut.vel[2]],
            Some(Phase::Drogue),
            1.0,
        );
        tr.events.iter().find(|e| e.0 == "main").unwrap().1 + cut.t
    };
    let (plain, measured) = (to_main(&m), to_main(&learned));
    println!(
        "main at {land_t:.1} s; predicted {plain:.1} s (model rate), {measured:.1} s (measured rate)"
    );
    assert!((measured - land_t).abs() < 2.0 && (plain - land_t).abs() > 5.0);
}

/// Packets without a position: the FC barometer's newer altitude re-anchors
/// the estimate (the position dead-reckoned to that time, its uncertainty
/// grown), and the basis says so.
#[tokio::test]
async fn the_barometer_reanchors_the_estimate() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    let site = planner::launch_site(&state);
    let o = Origin {
        lat_deg: site.lat_deg,
        lon_deg: site.lon_deg,
        alt_msl_m: site.alt_msl_m,
    };
    let fix = LastFix {
        t_ms: 100_000,
        lat_deg: o.lat_deg,
        lon_deg: o.lon_deg,
        alt_msl_m: site.alt_msl_m + 2000.0,
        ve_mps: Some(3.0),
        vn_mps: Some(0.0),
        vu_mps: Some(-25.0),
        source: Some("FC GPS".into()),
    };
    // 20 s later the barometer reads 1400 m (the model would say about 1500).
    let baro: VecDeque<(i64, f64)> = (0..=6)
        .map(|i| (117_000 + i * 500, 1475.0 - 25.0 * 0.5 * i as f64))
        .collect();
    let now = 125_000;
    let (model, start, items) = estimate_model(&state, &fix, Some(Phase::Drogue), &[], &baro, now);
    assert_eq!(start.t_ms, 120_000);
    assert!(
        (start.alt_msl_m - site.alt_msl_m - 1400.0).abs() < 1e-6,
        "{start:?}"
    );
    assert!((start.vu_mps.unwrap() + 25.0).abs() < 0.5, "{start:?}");
    assert!(model.fix_sigma_m > FIX_SIGMA_M, "dead-reckoned: wider");
    let b = items.iter().find(|i| i["kind"] == "baro").unwrap();
    assert_eq!(b["dead_reckoned_s"], 20.0);
    assert!(items.iter().any(|i| i["kind"] == "weather"));
    let text = basis(&fix, Some(Phase::Drogue), 25.0, "manual", false, &items);
    assert!(
        text.contains("FC barometer") && text.contains("Estimate, not a measurement"),
        "{text}"
    );
    // An older barometer reading changes nothing.
    let old: VecDeque<(i64, f64)> = [(99_000, 2010.0)].into_iter().collect();
    let (_, start, items) = estimate_model(&state, &fix, Some(Phase::Drogue), &[], &old, now);
    assert_eq!(start, fix);
    assert!(!items.iter().any(|i| i["kind"] == "baro"));
}

/// In flight, with online weather on, the station refreshes an old forecast
/// for the current hour (mocked forecast service), at most every 5 min; the
/// estimate then flies the refreshed forecast over the plan's; on the pad, or
/// with online weather off, nothing is fetched.
#[tokio::test]
async fn the_forecast_is_refreshed_in_flight() {
    use crate::apogee_planner::planning_tests::{FORECAST_TEST_LOCK, forecast_server};
    use crate::apogee_planner::tests::{principal, rig};
    use std::sync::atomic::Ordering;
    let _serial = FORECAST_TEST_LOCK.lock().await;
    let r = rig(crate::station_mode::Mode::Normal).await;
    let (server, base) = forecast_server().await;
    *planner::weather::TEST_BASE_URL.lock().unwrap() = Some(base);
    // A plan flown on manual weather, applied.
    let plan = planner::compute(&r.state, Some(&principal(false, true))).unwrap();
    planner::apply(&r.state, &principal(false, true), &plan.id).unwrap();
    assert_eq!(planner::flight_weather(&r.state).1, "applied plan");
    let now = now_ms();
    // Online weather off: nothing.
    *r.state.state.lock().unwrap() = FlightState::Descent;
    assert!(!refresh_weather_in_flight(&r.state, now).await);
    let mut s = planner::settings_snapshot(&r.state);
    s.weather_source = "auto".into();
    s.online_weather_enabled = true;
    planner::update_settings(&r.state, &principal(true, true), s).unwrap();
    // On the pad: nothing.
    *r.state.state.lock().unwrap() = FlightState::Idle;
    assert!(!refresh_weather_in_flight(&r.state, now).await);
    assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    // In flight: one fetch, for the current hour.
    *r.state.state.lock().unwrap() = FlightState::Descent;
    assert!(refresh_weather_in_flight(&r.state, now).await);
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);
    let (snap, choice) = planner::flight_weather(&r.state);
    assert_eq!(snap.provider, "open_meteo");
    assert!(choice.contains("since the plan"), "{choice}");
    let m = Model::current(&r.state);
    assert_eq!(m.weather_basis["provider"], "open_meteo");
    // Fresh: no second fetch; failing service: the cache stays.
    assert!(!refresh_weather_in_flight(&r.state, now + 60_000).await);
    server.fail.store(true, Ordering::SeqCst);
    assert!(
        !refresh_weather_in_flight(&r.state, now + inflight::IN_FLIGHT_REFRESH_MS + 60_000).await
    );
    assert_eq!(planner::flight_weather(&r.state).0.provider, "open_meteo");
    *planner::weather::TEST_BASE_URL.lock().unwrap() = None;
}
