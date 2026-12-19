//! One run: the engine's document (a flight or burn plan) and what the page
//! draws from it: the series on one time axis, the phases, the events, the
//! figures, the checks and the radio link.
use super::*;
use crate::apogee_planner as planner;
use crate::igt::thrust_stream as ts;

/// The simulated downlink: rocket GPS fixes at this rate.
const DOWNLINK_HZ: f64 = 5.0;
/// The station's loss-of-signal timeout (los_predict's default).
const LOS_TIMEOUT_S: f64 = 5.0;
/// A rail exit below this fails (the planner's minimum).
const RAIL_EXIT_MIN_MPS: f64 = planner::solver::MIN_RAIL_EXIT_MPS;
/// The apogee is on target within this fraction.
const APOGEE_TOLERANCE: f64 = 0.05;

fn r(x: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (x * k).round() / k
}

fn f(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

/// What a timeline shows for each event kind the engines emit.
pub(super) fn event_label(kind: &str) -> &'static str {
    match kind {
        "ignition" => "Ignition",
        "liftoff" => "Liftoff",
        "rail_exit" => "Rail exit",
        "burnout" => "Burnout",
        "apogee" => "Apogee",
        "drogue" => "Drogue",
        "main" => "Main",
        "landing" => "Landing",
        "radio_cut" => "Radio cut",
        "los_fallback" => "LOS estimate takes over",
        "fallback" => "Thrust fallback: predicted curve",
        "thrust_filled" => "Thrust batch from prediction",
        _ => "Event",
    }
}

/// Linear interpolation of `(xs, ys)` at `x` (0 outside).
fn interp(xs: &[f64], ys: &[f64], x: f64) -> f64 {
    if xs.len() < 2 || xs.len() != ys.len() || x < xs[0] || x > xs[xs.len() - 1] {
        return 0.0;
    }
    let i = xs.partition_point(|v| *v <= x).max(1).min(xs.len() - 1);
    let (x0, x1, y0, y1) = (xs[i - 1], xs[i], ys[i - 1], ys[i]);
    if x1 - x0 < 1e-12 {
        y0
    } else {
        y0 + (y1 - y0) * (x - x0) / (x1 - x0)
    }
}

fn column(v: &Value, key: &str) -> Vec<f64> {
    v[key]
        .as_array()
        .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(f64::NAN)).collect())
        .unwrap_or_default()
}

/// A deterministic draw stream (xorshift), as the link model's.
struct Draws(u64);
impl Draws {
    fn new(seed: u64) -> Self {
        Self(
            seed.wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407)
                | 1,
        )
    }
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Runs the engine and derives the result. `progress` is told each stage.
pub(super) fn run(
    state: &AppState,
    req: &SimRequest,
    by: Option<String>,
    now_ms: i64,
    settings: &store::Settings,
    progress: &dyn Fn(f64, &str),
) -> Result<(Value, Value), Refusal> {
    run_with(state, req, by, now_ms, settings, progress, &fp::Station)
}

/// [`run`] with the motor provider `source`. A run that names no motor
/// model flies the page's default: FlightForge's burn when it is the
/// provider and can burn, else the planner's model.
pub(super) fn run_with(
    state: &AppState,
    req: &SimRequest,
    by: Option<String>,
    now_ms: i64,
    settings: &store::Settings,
    progress: &dyn Fn(f64, &str),
    source: &dyn fp::BurnSource,
) -> Result<(Value, Value), Refusal> {
    progress(0.1, "Flying the model");
    let manual = planner::settings_snapshot(state).manual_weather;
    let mut request = req.plan_request(&manual);
    if request.motor_model.is_none() {
        request.motor_model = super::motor_choice(state, &source.offer()).1;
    }
    let plan = fp::compute_with(state, &request, by, now_ms, source)?;
    progress(0.6, "Modelling the radio link");
    let result = if req.kind() == "ground_test" {
        ground_test(&plan, req, settings)
    } else {
        flight(state, &plan, req, settings)
    };
    progress(0.9, "Saving");
    Ok((plan, result))
}

// ------------------------------------------------------------------ flight

fn phases_of(points: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for p in points {
        let (Some(t), Some(phase)) = (f(&p["t_s"]), p["phase"].as_str()) else {
            continue;
        };
        let phase = match phase {
            "rail" | "pad" => "boost",
            other => other,
        };
        if let Some(last) = out.last_mut() {
            if last["phase"] == phase {
                last["end_s"] = json!(t);
                continue;
            }
            last["end_s"] = json!(t);
        }
        out.push(json!({"phase": phase, "start_s": t, "end_s": t}));
    }
    out
}

/// The flight's series on the trajectory's time base: altitude, speeds,
/// acceleration (from the velocity), thrust and the tank (on the same
/// times; zero outside the burn).
fn flight_series(plan: &Value) -> (Value, f64, f64) {
    let points = plan["points"].as_array().cloned().unwrap_or_default();
    let burn = &plan["burn"];
    let curve = &plan["thrust_curve"];
    let (bt, bf) = if burn.is_object() {
        (column(burn, "t_s"), column(burn, "thrust_n"))
    } else {
        (column(curve, "t_s"), column(curve, "thrust_n"))
    };
    let (tank_t, tank_p, n2o) = (
        column(burn, "t_s"),
        column(burn, "tank_psi"),
        column(burn, "n2o_kg"),
    );
    let mut cols: [Vec<Value>; 9] = Default::default();
    let mut prev: Option<(f64, [f64; 3])> = None;
    let mut prev_phase: Option<String> = None;
    let (mut max_accel, mut max_speed) = (0.0f64, 0.0f64);
    for p in &points {
        let t = f(&p["t_s"]).unwrap_or(0.0);
        let v = [
            f(&p["ve_mps"]).unwrap_or(0.0),
            f(&p["vn_mps"]).unwrap_or(0.0),
            f(&p["vu_mps"]).unwrap_or(0.0),
        ];
        let speed = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        let accel = match prev {
            Some((t0, v0)) if t - t0 > 1e-6 => {
                let d = [v[0] - v0[0], v[1] - v0[1], v[2] - v0[2]];
                (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() / (t - t0)
            }
            _ => 0.0,
        };
        // The descent model steps to each canopy's rate and to rest on the
        // ground: that step is no acceleration the vehicle sees (null in
        // the series), and the maximum is the ascent's.
        let phase = p["phase"].as_str().unwrap_or("");
        let descent = matches!(phase, "drogue" | "main" | "landed");
        let step = descent && prev_phase.as_deref() != Some(phase);
        if !descent {
            max_accel = max_accel.max(accel);
        }
        max_speed = max_speed.max(speed);
        prev = Some((t, v));
        prev_phase = Some(phase.to_string());
        cols[0].push(json!(r(t, 3)));
        cols[1].push(json!(r(f(&p["u_m"]).unwrap_or(0.0), 1)));
        cols[2].push(json!(r(speed, 2)));
        cols[3].push(json!(r(v[2], 2)));
        cols[4].push(if step {
            Value::Null
        } else {
            json!(r(accel, 2))
        });
        cols[5].push(json!(r(interp(&bt, &bf, t), 1)));
        cols[6].push(if tank_t.is_empty() || tank_p.len() != tank_t.len() {
            Value::Null
        } else {
            json!(r(interp(&tank_t, &tank_p, t), 1))
        });
        cols[7].push(if tank_t.is_empty() || n2o.len() != tank_t.len() {
            Value::Null
        } else {
            json!(r(interp(&tank_t, &n2o, t), 3))
        });
        cols[8].push(json!(p["phase"]));
    }
    let [t, alt, speed, vu, accel, thrust, tank, n2o, phase] = cols;
    (
        json!({"t_s": t, "altitude_m": alt, "speed_mps": speed, "vertical_mps": vu, "accel_mps2": accel,
               "thrust_n": thrust, "tank_psi": tank, "n2o_kg": n2o, "phase": phase}),
        max_accel,
        max_speed,
    )
}

/// The simulated downlink: each fix kept unless lost (seeded), none after
/// the cut. Returns the received times, the longest gap and the last fix
/// before the cut.
fn downlink(end_s: f64, loss: f64, cut_s: Option<f64>, seed: u64) -> (Vec<f64>, f64, usize) {
    let mut draws = Draws::new(seed ^ 0x5157_4c49_4e4b);
    let mut received = Vec::new();
    let mut sent = 0usize;
    let mut t = 0.0;
    while t <= end_s {
        sent += 1;
        let lost = draws.next() < loss || cut_s.is_some_and(|c| t >= c);
        if !lost {
            received.push(r(t, 2));
        }
        t += 1.0 / DOWNLINK_HZ;
    }
    let mut longest = 0.0f64;
    let mut last = 0.0;
    for &x in &received {
        longest = longest.max(x - last);
        last = x;
    }
    longest = longest.max(end_s - last);
    (received, longest, sent)
}

fn flight(state: &AppState, plan: &Value, req: &SimRequest, settings: &store::Settings) -> Value {
    let points = plan["points"].as_array().cloned().unwrap_or_default();
    let s = &plan["summary"];
    let (series, max_accel, max_speed) = flight_series(plan);
    let mut events: Vec<Value> = plan["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let kind = e["kind"].as_str().unwrap_or("");
            json!({"kind": kind, "label": event_label(kind), "t_s": e["t_s"], "e_m": e["e_m"], "n_m": e["n_m"], "u_m": e["u_m"],
                   "lat_deg": e["lat_deg"], "lon_deg": e["lon_deg"]})
        })
        .collect();
    let event = |kind: &str| events.iter().find(|e| e["kind"] == kind).cloned();
    let (drogue, main, landing) = (event("drogue"), event("main"), event("landing"));
    let end_s = landing
        .as_ref()
        .and_then(|l| f(&l["t_s"]))
        .or_else(|| points.last().and_then(|p| f(&p["t_s"])))
        .unwrap_or(0.0);
    // The radio link.
    let loss = req.radio_loss_pct.unwrap_or(0.0) / 100.0;
    let seed = req.seed.unwrap_or(1);
    let (received, longest_gap, sent) = downlink(end_s, loss, req.radio_cut_s, seed);
    let mut link = json!({
        "loss_pct": req.radio_loss_pct.unwrap_or(0.0), "cut_s": req.radio_cut_s, "rate_hz": DOWNLINK_HZ,
        "sent": sent, "received": received.len(),
        "received_fraction": r(received.len() as f64 / sent.max(1) as f64, 3),
        "longest_gap_s": r(longest_gap, 2), "received_t_s": received,
        "los": Value::Null,
    });
    if let Some(cut) = req.radio_cut_s.filter(|c| *c < end_s) {
        events.push(json!({"kind": "radio_cut", "label": event_label("radio_cut"), "t_s": cut}));
        let last_fix_s = link["received_t_s"]
            .as_array()
            .and_then(|a| a.iter().rev().find_map(|x| f(x).filter(|t| *t < cut)));
        if let Some(fix_t) = last_fix_s {
            let los = los_after_cut(state, plan, &points, fix_t, end_s);
            let takeover = fix_t + LOS_TIMEOUT_S;
            if takeover < end_s {
                events.push(json!({"kind": "los_fallback", "label": event_label("los_fallback"), "t_s": r(takeover, 2)}));
            }
            link["los"] = los;
        }
    }
    events.sort_by(|a, b| {
        f(&a["t_s"])
            .unwrap_or(0.0)
            .total_cmp(&f(&b["t_s"]).unwrap_or(0.0))
    });
    // The figures.
    let drift = f(&s["drift_m"]).unwrap_or(0.0);
    let ellipse = &plan["dispersion"]["landing_ellipse"];
    let stats = json!({
        "apogee_m": s["apogee_m"], "apogee_msl_m": s["apogee_msl_m"], "time_to_apogee_s": s["time_to_apogee_s"],
        "max_speed_mps": r(max_speed, 1), "max_mach": s["max_mach"], "max_accel_mps2": r(max_accel, 1),
        "max_accel_g": r(max_accel / 9.80665, 2), "rail_exit_mps": s["rail_exit_mps"],
        "liftoff_s": s["liftoff_s"], "burnout_s": s["burnout_s"], "impulse_ns": s["impulse_ns"], "burn_s": s["burn_s"],
        "drogue": drogue.as_ref().map(|e| json!({"t_s": e["t_s"], "altitude_m": e["u_m"]})),
        "main": main.as_ref().map(|e| json!({"t_s": e["t_s"], "altitude_m": e["u_m"]})),
        "landing": landing.as_ref().map(|e| json!({"t_s": e["t_s"], "lat_deg": e["lat_deg"], "lon_deg": e["lon_deg"],
            "e_m": e["e_m"], "n_m": e["n_m"], "drift_m": s["drift_m"], "drift_bearing_deg": s["drift_bearing_deg"]})),
        "apogee_band_m": plan["dispersion"]["apogee_m"],
    });
    // The checks.
    let mut checks = Vec::new();
    let mut check = |id: &str, label: String, pass: bool, detail: String| {
        checks.push(json!({"id": id, "label": label, "pass": pass, "detail": detail}));
    };
    let liftoff = f(&s["liftoff_s"]).unwrap_or(0.0);
    check(
        "liftoff",
        "Leaves the rail".into(),
        liftoff > 0.0,
        if liftoff > 0.0 {
            format!("liftoff {liftoff:.2} s after ignition")
        } else {
            "the motor does not lift the vehicle".into()
        },
    );
    let rail = f(&s["rail_exit_mps"]).unwrap_or(0.0);
    check(
        "rail_exit",
        format!("Rail exit at least {RAIL_EXIT_MIN_MPS:.1} m/s"),
        rail >= RAIL_EXIT_MIN_MPS,
        format!("{rail:.1} m/s"),
    );
    let apogee = f(&s["apogee_m"]).unwrap_or(0.0);
    if let Some(target) = req
        .target_apogee_m
        .or_else(|| f(&plan["inputs"]["request"]["target_apogee_m"]))
        .filter(|t| *t > 0.0)
    {
        check(
            "apogee_target",
            format!(
                "Apogee within {:.0} % of the target",
                APOGEE_TOLERANCE * 100.0
            ),
            (apogee - target).abs() <= target * APOGEE_TOLERANCE,
            format!("{apogee:.0} m against {target:.0} m"),
        );
    }
    check(
        "main",
        "Main deploys above the ground".into(),
        main.as_ref()
            .and_then(|m| f(&m["u_m"]))
            .is_some_and(|u| u > 0.0),
        main.as_ref()
            .and_then(|m| f(&m["u_m"]))
            .map(|u| format!("at {u:.0} m AGL"))
            .unwrap_or_else(|| "no main deployment".into()),
    );
    let radius = settings.landing_radius_m;
    check(
        "landing_circle",
        format!("Lands inside the landing circle ({radius:.0} m)"),
        landing.is_some() && drift <= radius,
        format!("{drift:.0} m from the pad"),
    );
    if let (Some(ce), Some(cn), Some(a)) = (
        f(&ellipse["center_e_m"]),
        f(&ellipse["center_n_m"]),
        f(&ellipse["semi_major_m"]),
    ) {
        let reach = (ce * ce + cn * cn).sqrt() + a;
        check(
            "landing_ellipse",
            "95 % landing area inside the landing circle".into(),
            reach <= radius,
            format!("reaches {reach:.0} m from the pad"),
        );
    }
    if let Some(error) = f(&link["los"]["error_m"]) {
        let inside = link["los"]["landing_inside"] == true;
        check(
            "los_landing",
            "The loss-of-signal estimate holds the landing".into(),
            inside,
            format!(
                "estimate {error:.0} m from the simulated landing{}",
                if inside {
                    ", inside its 95 % area"
                } else {
                    ", outside its 95 % area"
                }
            ),
        );
    }
    json!({
        "kind": "flight",
        "series": series,
        "phases": phases_of(&points),
        "events": events,
        "stats": stats,
        "checks": checks,
        "link": link,
        "site": plan["site"],
        "wind": {"speed_mps": plan["inputs"]["weather"]["wind_mps"], "from_deg": plan["inputs"]["weather"]["wind_from_deg"],
                 "source": plan["inputs"]["weather"]["provider"]},
        "landing_zone": ellipse,
        "landing_circle_m": radius,
        "trajectory": points.iter().map(|p| json!([p["t_s"], p["e_m"], p["n_m"], p["u_m"]])).collect::<Vec<_>>(),
        "warnings": plan["warnings"],
    })
}

/// The station's loss-of-signal estimate from the last fix before the cut,
/// flown in the run's weather, against the simulated landing.
fn los_after_cut(
    state: &AppState,
    plan: &Value,
    points: &[Value],
    fix_t: f64,
    end_s: f64,
) -> Value {
    use crate::los_predict as los;
    let Some(p) = points
        .iter()
        .min_by(|a, b| {
            (f(&a["t_s"]).unwrap_or(0.0) - fix_t)
                .abs()
                .total_cmp(&(f(&b["t_s"]).unwrap_or(0.0) - fix_t).abs())
        })
        .cloned()
    else {
        return Value::Null;
    };
    let Ok(snap) =
        serde_json::from_value::<planner::weather::Snapshot>(plan["inputs"]["weather"].clone())
    else {
        return Value::Null;
    };
    let site = planner::weather::Site {
        lat_deg: f(&plan["site"]["lat_deg"]).unwrap_or(0.0),
        lon_deg: f(&plan["site"]["lon_deg"]).unwrap_or(0.0),
        alt_msl_m: f(&plan["site"]["alt_msl_m"]).unwrap_or(0.0),
    };
    let model = los::Model::with_config(planner::flight_config(state), &snap, site);
    let fix = los::LastFix {
        t_ms: (fix_t * 1000.0) as i64,
        lat_deg: f(&p["lat_deg"]).unwrap_or(0.0),
        lon_deg: f(&p["lon_deg"]).unwrap_or(0.0),
        alt_msl_m: f(&p["alt_msl_m"]).unwrap_or(0.0),
        ve_mps: f(&p["ve_mps"]),
        vn_mps: f(&p["vn_mps"]),
        vu_mps: f(&p["vu_mps"]),
        source: Some("simulated rocket GPS".into()),
    };
    let phase = match p["phase"].as_str().unwrap_or("") {
        "pad" | "rail" | "boost" => Some(los::Phase::Boost),
        "coast" => Some(los::Phase::Coast),
        "drogue" => Some(los::Phase::Drogue),
        "main" => Some(los::Phase::Main),
        _ => None,
    };
    let prediction = los::predict(&model, &fix, phase, 0.0, 48, 1);
    let (le, ln) = prediction.landing_en;
    let land = plan["events"]
        .as_array()
        .and_then(|a| a.iter().find(|e| e["kind"] == "landing"))
        .cloned()
        .unwrap_or(Value::Null);
    let (ae, an) = (
        f(&land["e_m"]).unwrap_or(0.0),
        f(&land["n_m"]).unwrap_or(0.0),
    );
    let error = ((le - ae).powi(2) + (ln - an).powi(2)).sqrt();
    let inside = prediction
        .landing_ellipse
        .is_some_and(|el| inside_ellipse(&el, ae, an));
    let (lat, lon) = model.origin.lat_lon(le, ln);
    json!({
        "label": "Loss-of-signal estimate (the station's, from the last fix)",
        "last_fix_s": fix_t, "phase": p["phase"],
        "landing": {"e_m": r(le, 1), "n_m": r(ln, 1), "lat_deg": r(lat, 7), "lon_deg": r(lon, 7),
                    "t_s": r(fix_t + prediction.landing_in_s, 1)},
        "landing_ellipse": prediction.landing_ellipse.map(|el| json!({
            "center_e_m": r(el.e, 1), "center_n_m": r(el.n, 1), "semi_major_m": r(el.semi_major_m, 1),
            "semi_minor_m": r(el.semi_minor_m, 1), "major_bearing_deg": r(el.major_bearing_deg, 1)})),
        "error_m": r(error, 1), "landing_inside": inside, "flight_end_s": end_s,
    })
}

/// Whether `(e, n)` lies inside the ellipse (its major axis along
/// `major_bearing_deg`, clockwise from north).
pub(super) fn inside_ellipse(el: &flight_predictor::geo::Ellipse, e: f64, n: f64) -> bool {
    let (de, dn) = (e - el.e, n - el.n);
    let b = el.major_bearing_deg.to_radians();
    let u = de * b.sin() + dn * b.cos();
    let v = de * b.cos() - dn * b.sin();
    let (a, m) = (el.semi_major_m.max(1e-6), el.semi_minor_m.max(1e-6));
    (u / a).powi(2) + (v / m).powi(2) <= 1.0
}

// ------------------------------------------------------------------ ground test

fn ground_test(plan: &Value, req: &SimRequest, settings: &store::Settings) -> Value {
    let _ = settings;
    let burn = &plan["burn"];
    let curve = &plan["thrust_curve"];
    let (t, thrust) = if burn.is_object() {
        (column(burn, "t_s"), column(burn, "thrust_n"))
    } else {
        (column(curve, "t_s"), column(curve, "thrust_n"))
    };
    let tank = column(burn, "tank_psi");
    let chamber = column(burn, "chamber_psi");
    let n2o = column(burn, "n2o_kg");
    let at = |xs: &[f64], i: usize| xs.get(i).copied().map_or(Value::Null, |v| json!(v));
    let series = json!({
        "t_s": t, "thrust_n": thrust,
        "tank_psi": (0..t.len()).map(|i| at(&tank, i)).collect::<Vec<_>>(),
        "chamber_psi": (0..t.len()).map(|i| at(&chamber, i)).collect::<Vec<_>>(),
        "n2o_kg": (0..t.len()).map(|i| at(&n2o, i)).collect::<Vec<_>>(),
    });
    // The thrust stream over the modelled radio.
    let cfg = planner::flight::Config::reference();
    let mut motor = planner::flight::Motor::new(t.clone(), thrust.clone(), 1.0, 0.1, 0.0, 0.0);
    motor.prop_kg = f(&plan["inputs"]["fill_kg"]).unwrap_or(1.0) * 1.2;
    let burn_s = t.last().copied().unwrap_or(0.0);
    let curve_n = |x: f64| interp(&t, &thrust, x);
    let mut events =
        vec![json!({"kind": "ignition", "label": event_label("ignition"), "t_s": 0.0})];
    let burnout = f(&burn["summary"]["burn_time_s"]).unwrap_or(burn_s);
    events.push(json!({"kind": "burnout", "label": event_label("burnout"), "t_s": r(burnout, 2)}));
    let loss = req.radio_loss_pct.unwrap_or(0.0) / 100.0;
    let cut_after_ms = req
        .radio_cut_s
        .map(|c| ts::PREDICTED_IGNITION_MS as i64 + (c * 1000.0) as i64);
    if let Some(c) = req.radio_cut_s {
        events.push(json!({"kind": "radio_cut", "label": event_label("radio_cut"), "t_s": c}));
    }
    let link = match ts::upload_for(1, &cfg, &motor, 0.0, "simulation") {
        Ok(upload) => {
            let run = ts::link::run(upload, &curve_n, loss, cut_after_ms, req.seed.unwrap_or(1));
            // Filled batches as spans on the burn clock.
            let mut spans: Vec<[f64; 2]> = Vec::new();
            for &b in &run.filled {
                let (a, z) = (ts::link::batch_burn_s(b), ts::link::batch_burn_s(b + 1));
                match spans.last_mut() {
                    Some(last) if (last[1] - a).abs() < 1e-6 => last[1] = z,
                    _ => spans.push([a, z]),
                }
            }
            for s in &spans {
                events.push(json!({"kind": "thrust_filled", "label": event_label("thrust_filled"), "t_s": r(s[0].max(0.0), 2)}));
            }
            if let Some(b) = run.fell_back_at {
                events.push(json!({"kind": "fallback", "label": event_label("fallback"), "t_s": r(ts::link::batch_burn_s(b).max(0.0), 2)}));
            }
            json!({
                "loss_pct": req.radio_loss_pct.unwrap_or(0.0), "cut_s": req.radio_cut_s,
                "batches": run.batches, "filled_batches": run.filled.len(), "filled_spans_s": spans,
                "fell_back": run.fell_back(), "frames_sent": run.frames_sent, "frames_delivered": run.frames_delivered,
                "frames_per_s": r(run.frames_per_s, 2),
                "received_fraction": r(run.frames_delivered as f64 / run.frames_sent.max(1) as f64, 3),
            })
        }
        Err(e) => json!({"error": e}),
    };
    events.sort_by(|a, b| {
        f(&a["t_s"])
            .unwrap_or(0.0)
            .total_cmp(&f(&b["t_s"]).unwrap_or(0.0))
    });
    let summary = &burn["summary"];
    let impulse = f(&summary["impulse_ns"])
        .or_else(|| f(&plan["summary"]["impulse_ns"]))
        .unwrap_or(0.0);
    let peak = thrust.iter().copied().fold(0.0, f64::max);
    let stats = json!({
        "impulse_ns": r(impulse, 0), "peak_thrust_n": r(peak, 0), "burn_s": r(burnout, 2),
        "peak_tank_psi": tank.iter().copied().filter(|x| x.is_finite()).reduce(f64::max).map(|x| r(x, 0)),
        "peak_chamber_psi": f(&summary["peak_chamber_psi"]), "ox_used_kg": f(&summary["ox_used_kg"]),
        "isp_s": f(&summary["isp_s"]),
    });
    let filled = link["filled_batches"].as_u64().unwrap_or(0);
    let fell_back = link["fell_back"] == true;
    let checks = vec![
        json!({"id": "burns", "label": "The motor burns", "pass": impulse > 0.0, "detail": format!("{impulse:.0} N·s")}),
        json!({"id": "stream_complete", "label": "Every thrust batch arrives in time", "pass": filled == 0,
               "detail": format!("{filled} of {} batches filled from the predicted curve", link["batches"].as_u64().unwrap_or(0))}),
        json!({"id": "no_fallback", "label": "No fallback to the predicted curve", "pass": !fell_back,
               "detail": if fell_back { "ten batches in a row missed: the FC flies the predicted curve".to_string() } else { "the FC flies the live thrust".to_string() }}),
    ];
    json!({
        "kind": "ground_test",
        "series": series,
        "phases": [{"phase": "boost", "start_s": 0.0, "end_s": r(burnout, 2)}],
        "events": events,
        "stats": stats,
        "checks": checks,
        "link": link,
        "site": plan["site"],
        "warnings": plan["warnings"],
    })
}

/// The run's series as CSV (one row per time of its series).
pub(super) fn csv(doc: &Value) -> String {
    let s = &doc["result"]["series"];
    let keys: Vec<&str> = [
        "t_s",
        "phase",
        "altitude_m",
        "speed_mps",
        "vertical_mps",
        "accel_mps2",
        "thrust_n",
        "tank_psi",
        "chamber_psi",
        "n2o_kg",
    ]
    .into_iter()
    .filter(|k| s[*k].is_array())
    .collect();
    let mut out = format!(
        "# {LABEL}: {} ({}), {}\n",
        doc["name"].as_str().unwrap_or(""),
        doc["id"].as_str().unwrap_or(""),
        doc["inputs_summary"].as_str().unwrap_or("")
    );
    out.push_str(&keys.join(","));
    out.push('\n');
    let n = s["t_s"].as_array().map_or(0, Vec::len);
    for i in 0..n {
        let row: Vec<String> = keys
            .iter()
            .map(|k| match &s[*k][i] {
                Value::Null => String::new(),
                Value::String(t) => t.clone(),
                v => v.to_string(),
            })
            .collect();
        out.push_str(&row.join(","));
        out.push('\n');
    }
    out
}

/// The key figures a list row shows.
pub(super) fn headline(result: &Value) -> Value {
    let s = &result["stats"];
    let checks = result["checks"].as_array().cloned().unwrap_or_default();
    json!({
        "apogee_m": s["apogee_m"], "max_speed_mps": s["max_speed_mps"], "max_mach": s["max_mach"],
        "drift_m": s["landing"]["drift_m"], "drift_bearing_deg": s["landing"]["drift_bearing_deg"],
        "landing_s": s["landing"]["t_s"], "impulse_ns": s["impulse_ns"], "burn_s": s["burn_s"],
        "peak_thrust_n": s["peak_thrust_n"], "fell_back": result["link"]["fell_back"],
        "checks_passed": checks.iter().filter(|c| c["pass"] == true).count(),
        "checks_total": checks.len(),
    })
}

/// Points of a list row's small chart (the Motors and Flight grids' cards).
pub(super) const PREVIEW_POINTS: usize = 40;

/// A list row's small chart: the thrust of a ground test or the altitude of
/// a flight against time from ignition, in the shape of the station's other
/// list previews: `{x_s, y, kind: "thrust_n" | "altitude_m"}`, at most
/// [`PREVIEW_POINTS`] points with the peak always kept; null below two points.
pub(super) fn preview(result: &Value) -> Value {
    let key = if result["kind"] == "ground_test" || result["series"]["altitude_m"].is_null() {
        "thrust_n"
    } else {
        "altitude_m"
    };
    let (t, v): (Vec<f64>, Vec<f64>) = column(&result["series"], "t_s")
        .into_iter()
        .zip(column(&result["series"], key))
        .filter(|(t, v)| t.is_finite() && v.is_finite())
        .unzip();
    let n = t.len();
    if n < 2 {
        return Value::Null;
    }
    let peak = (0..n).max_by(|a, b| v[*a].total_cmp(&v[*b])).unwrap_or(0);
    let step = n.div_ceil(PREVIEW_POINTS - 1).max(1);
    let mut picks: Vec<usize> = (0..n).step_by(step).collect();
    if !picks.contains(&peak) {
        picks.push(peak);
    }
    if picks.last() != Some(&(n - 1)) {
        picks.push(n - 1);
    }
    picks.sort_unstable();
    picks.dedup();
    let x: Vec<f64> = picks.iter().map(|&i| r(t[i], 2)).collect();
    let y: Vec<f64> = picks.iter().map(|&i| r(v[i], 1)).collect();
    json!({"x_s": x, "y": y, "kind": key})
}
