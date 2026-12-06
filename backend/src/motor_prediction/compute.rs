//! The motor prediction itself (docs/live-prediction.md, "Motor
//! prediction"): pure, from the planner's prepared input and a basis (fill,
//! tank pressure, N₂O temperature, target). Blocking work: the station runs
//! it off the async runtime and caches it by its inputs.
use super::*;
use crate::apogee_planner::flight::{self, Environment, FlightResult, Motor};
use crate::apogee_planner::hybrid;
use crate::apogee_planner::motor::{self, FillMotor};
use crate::apogee_planner::solver::{self, Input};

/// Points per curve after downsampling.
pub(crate) const CURVE_POINTS: usize = 100;
/// The impulse search's bracket (multiples of the basis motor's impulse).
pub(crate) const IMPULSE_K_MIN: f64 = 0.1;
pub(crate) const IMPULSE_K_MAX: f64 = 4.0;
/// The finite-difference steps of the sensitivities.
pub(crate) const SENS_FILL_KG: f64 = 0.1;
pub(crate) const SENS_TANK_C: f64 = 1.0;
pub(crate) const SENS_PSI: f64 = 10.0;
/// Ignition and burnout: thrust at this share of its peak (the burn
/// report's and the hybrid model's definition).
pub(crate) const BURN_FRAC: f64 = 0.05;

/// The motor at a fill, N₂O temperature and tank pressure with the learned
/// impulse correction, the physics burn it came from (None: the
/// impulse-scaling fallback) and the thrust factor applied to that burn.
pub(crate) fn motor_at(
    input: &Input,
    fill_kg: f64,
    tank_c: f64,
    psi: f64,
) -> (FillMotor, Option<hybrid::Burn>, f64) {
    let k = input.impulse_correction(fill_kg, tank_c, psi);
    match &input.physics {
        Some(pm) => {
            let (fm, burn, k) = motor::physics_burn_for_fill(
                &input.cfg,
                pm,
                fill_kg,
                tank_c,
                psi,
                input.tank_volume_l,
                k,
            );
            (fm, Some(burn), k)
        }
        None => (
            motor::motor_for_fill(
                &input.cfg,
                &input.fit,
                fill_kg,
                tank_c,
                psi,
                input.tank_volume_l,
                k,
            ),
            None,
            k,
        ),
    }
}

pub(crate) fn environment(input: &Input) -> Environment {
    input.weather.environment(
        input.cfg.environment.wind_shear_exponent,
        input.cfg.environment.wind_profile_cap,
    )
}

fn fly(input: &Input, env: &Environment, m: &Motor) -> FlightResult {
    flight::fly(&input.cfg, env, m, input.dt)
}

/// `m` with `k` times its impulse the way the flight model rescales a motor
/// to `total_impulse_ns` (flight.rs `Motor::from_config`): `k^e` on the
/// thrust axis, `k^(1-e)` on the time axis (`e` the vehicle's
/// `impulse_scaling_thrust_exponent`), and with `scale_propellant_with_impulse`
/// the propellant (and a physics motor's propellant curve) times `k`.
pub(crate) fn impulse_scaled(input: &Input, m: &Motor, k: f64) -> Motor {
    let e = input.cfg.motor.impulse_scaling_thrust_exponent;
    let mut s = m.scaled(k.powf(e), k.powf(1.0 - e));
    let pk = if input.cfg.motor.scale_propellant_with_impulse {
        k
    } else {
        1.0
    };
    s.prop_kg = m.prop_kg * pk;
    s.prop_curve = m.prop_curve.iter().map(|x| x * pk).collect();
    s.exit_area_m2 = m.exit_area_m2;
    s.pa_ref = m.pa_ref;
    s
}

/// The impulse reaching `target_m` on the basis motor's shape (bisection on
/// the impulse multiple; apogee rises with impulse). The status says when
/// the bracket does not reach it.
pub(crate) fn required_impulse(
    input: &Input,
    env: &Environment,
    m: &Motor,
    target_m: f64,
) -> (Option<f64>, &'static str, u32) {
    let mut flights = 0;
    let mut apogee = |k: f64| {
        flights += 1;
        fly(input, env, &impulse_scaled(input, m, k)).apogee_m
    };
    if !(m.impulse > 0.0) {
        return (None, STATUS_NO_MOTOR, 0);
    }
    if apogee(IMPULSE_K_MAX) < target_m {
        return (None, STATUS_UNREACHABLE_HIGH, flights);
    }
    if apogee(IMPULSE_K_MIN) > target_m {
        return (None, STATUS_UNREACHABLE_LOW, flights);
    }
    let (mut lo, mut hi) = (IMPULSE_K_MIN, IMPULSE_K_MAX);
    for _ in 0..40 {
        if hi - lo <= 1e-3 {
            break;
        }
        let mid = 0.5 * (lo + hi);
        if apogee(mid) < target_m {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (Some(0.5 * (lo + hi) * m.impulse), STATUS_OK, flights)
}

/// The fill whose motor gives `impulse_ns` at the basis tank temperature and
/// pressure, inside the planner's fill limits (bisection: impulse rises with
/// fill).
pub(crate) fn fill_for_impulse(
    input: &Input,
    tank_c: f64,
    psi: f64,
    impulse_ns: f64,
) -> (Option<f64>, &'static str) {
    let lim = solver::limits(input);
    let (lo0, hi0) = (lim.min_fill_kg.max(0.2), lim.max_fill_kg);
    if !(hi0 > lo0) {
        return (None, STATUS_NO_FILL_RANGE);
    }
    let imp = |f: f64| motor_at(input, f, tank_c, psi).0.impulse_ns;
    if imp(hi0) < impulse_ns {
        return (None, STATUS_UNREACHABLE_HIGH);
    }
    if imp(lo0) > impulse_ns {
        return (None, STATUS_UNREACHABLE_LOW);
    }
    let (mut lo, mut hi) = (lo0, hi0);
    for _ in 0..30 {
        if hi - lo <= 0.005 {
            break;
        }
        let mid = 0.5 * (lo + hi);
        if imp(mid) < impulse_ns {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (Some(0.5 * (lo + hi)), STATUS_OK)
}

/// The motor class letter (A: up to 2.5 N·s, each letter doubling) and the
/// share of its class the impulse reaches (%).
pub(crate) fn motor_class(impulse_ns: f64) -> Option<(char, f64)> {
    if !(impulse_ns > 0.0) {
        return None;
    }
    let n = (impulse_ns / 1.25).log2().ceil().max(1.0) as u32;
    let letter = char::from_u32('A' as u32 + n - 1).filter(|c| c.is_ascii_uppercase())?;
    let top = 1.25 * 2f64.powi(n as i32);
    Some((letter, round(100.0 * impulse_ns / top, 0)))
}

pub(crate) fn round(x: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (x * k).round() / k
}

/// Every `stride`-th point plus the last.
fn downsample(points: Vec<[f64; 2]>) -> Vec<[f64; 2]> {
    let stride = points.len().div_ceil(CURVE_POINTS).max(1);
    let last = points.last().copied();
    let mut out: Vec<[f64; 2]> = points.into_iter().step_by(stride).collect();
    if let Some(l) = last
        && out.last() != Some(&l)
    {
        out.push(l);
    }
    out
}

/// Ignition, peak and burnout on a thrust curve (5 % of peak).
pub(crate) fn burn_window(t: &[f64], f: &[f64]) -> Option<(f64, f64, f64)> {
    let peak = f.iter().copied().fold(0.0, f64::max);
    if !(peak > 0.0) {
        return None;
    }
    let on = t.iter().zip(f).find(|(_, x)| **x >= BURN_FRAC * peak)?.0;
    let off = t
        .iter()
        .zip(f)
        .rev()
        .find(|(_, x)| **x >= BURN_FRAC * peak)?
        .0;
    Some((*on, *off, peak))
}

fn curve(id: &str, label: &str, unit: &str, decimals: i32, pts: Vec<[f64; 2]>) -> Curve {
    Curve {
        id: id.into(),
        label: label.into(),
        unit: unit.into(),
        points: downsample(
            pts.into_iter()
                .filter(|p| p[1].is_finite())
                .map(|p| [round(p[0], 3), round(p[1], decimals)])
                .collect(),
        ),
    }
}

fn scalar(id: &str, label: &str, value: f64, unit: &str, decimals: i32) -> Scalar {
    Scalar {
        id: id.into(),
        label: label.into(),
        value: value.is_finite().then(|| round(value, decimals)),
        text: None,
        unit: unit.into(),
    }
}

/// The curves of a physics burn (thrust with the applied factor `k`).
fn physics_curves(b: &hybrid::Burn, k: f64, pad_pa: f64) -> Vec<Curve> {
    let s = &b.samples;
    let pick = |f: &dyn Fn(&hybrid::Sample) -> f64| -> Vec<[f64; 2]> {
        s.iter().map(|x| [x.t, f(x)]).collect()
    };
    vec![
        curve(CURVE_THRUST, "Thrust", "N", 1, pick(&|x| x.thrust * k)),
        curve(
            CURVE_CHAMBER,
            "Chamber pressure",
            "psig",
            1,
            pick(&|x| (x.pc - pad_pa) / hybrid::PSI),
        ),
        curve(
            CURVE_TANK,
            "Tank pressure",
            "psig",
            1,
            pick(&|x| x.p_tank / hybrid::PSI - 14.696),
        ),
        curve(
            CURVE_OX_FLOW,
            "Oxidiser mass flow",
            "kg/s",
            3,
            pick(&|x| x.mdot_ox),
        ),
        curve(
            CURVE_FUEL_FLOW,
            "Fuel mass flow",
            "kg/s",
            4,
            pick(&|x| x.mdot_f),
        ),
        curve(
            CURVE_OF,
            "O/F ratio",
            "",
            2,
            s.iter()
                .filter(|x| x.mdot_f > 1e-6 && x.mdot_ox > 0.0)
                .map(|x| [x.t, x.mdot_ox / x.mdot_f])
                .collect(),
        ),
        curve(
            CURVE_OX_LEFT,
            "Oxidiser remaining",
            "kg",
            3,
            pick(&|x| x.m_n2o),
        ),
    ]
}

/// One prediction: the motor, its burn, the flight and the derived data for
/// the basis. `env` is the flight's environment on the basis weather.
pub(crate) fn compute(input: &Input, basis: &Basis) -> (MotorPrediction, Motor) {
    let (fill, tc, psi) = (basis.fill_kg, basis.tank_temp_c, basis.supercharge_psi);
    let env = environment(input);
    let mut out = MotorPrediction {
        label: flight_predictor::predict::LABEL.into(),
        predicted: true,
        basis: basis.clone(),
        motor_model: if input.physics.is_some() {
            "physics".into()
        } else {
            "impulse_scaling".into()
        },
        ..Default::default()
    };
    let (fm, burn, k) = motor_at(input, fill, tc, psi);
    out.impulse_correction = round(input.impulse_correction(fill, tc, psi), 4);
    let m = &fm.motor;
    let t: Vec<f64> = m.t.clone();
    let window = burn_window(&t, &m.f);
    // ---- Curves, phases and the motor's own numbers.
    let mut s = Vec::new();
    s.push(scalar(
        "total_impulse_ns",
        "Total impulse",
        fm.impulse_ns,
        "N·s",
        0,
    ));
    if let Some((on, off, peak)) = window {
        s.push(scalar(
            "average_thrust_n",
            "Average thrust",
            fm.impulse_ns / (off - on).max(1e-3),
            "N",
            0,
        ));
        s.push(scalar("peak_thrust_n", "Peak thrust", peak, "N", 0));
        s.push(scalar("burn_time_s", "Burn time", off - on, "s", 2));
    }
    if let Some((letter, pct)) = motor_class(fm.impulse_ns) {
        s.push(Scalar {
            id: "motor_class".into(),
            label: "Motor class".into(),
            value: Some(pct),
            text: Some(format!("{letter} ({pct:.0} %)")),
            unit: "%".into(),
        });
    }
    match &burn {
        Some(b) => {
            let pad_pa = input
                .physics
                .as_ref()
                .map(|p| p.pad_pa)
                .unwrap_or(101_325.0);
            out.curves = physics_curves(b, k, pad_pa);
            let sm = &b.summary;
            let used = sm.ox_used_kg + sm.fuel_used_kg;
            s.push(scalar(
                "isp_s",
                "Specific impulse",
                if used > 0.0 {
                    fm.impulse_ns / (used * hybrid::G0)
                } else {
                    f64::NAN
                },
                "s",
                1,
            ));
            s.push(scalar(
                "ox_used_kg",
                "Oxidiser used",
                sm.ox_used_kg,
                "kg",
                2,
            ));
            s.push(scalar(
                "fuel_burned_kg",
                "Fuel burned",
                sm.fuel_used_kg,
                "kg",
                3,
            ));
            s.push(scalar(
                "ox_residual_kg",
                "Oxidiser left at burnout",
                sm.ox_left_kg,
                "kg",
                3,
            ));
            s.push(scalar("mean_of", "Mean O/F", sm.mean_of, "", 2));
            s.push(scalar(
                "peak_chamber_psi",
                "Peak chamber pressure",
                (sm.peak_pc_pa - pad_pa) / hybrid::PSI,
                "psig",
                0,
            ));
            if let Some((l, v)) = crate::model_learning::burn_phases(b) {
                let (kl, kv) = input.phase_factors(fill, tc, psi);
                // Ignition as the phases define it (5 % of the burn's peak).
                let on = sm.liquid_end_s - l;
                let liquid = l * kl;
                let vapour = v * kv;
                out.phases = Some(Phases {
                    liquid_burn_s: round(liquid, 2),
                    vapour_burn_s: round(vapour, 2),
                    total_burn_s: round(liquid + vapour, 2),
                    ignition_s: round(on, 2),
                    transition_s: round(on + liquid, 2),
                    burnout_s: round(on + liquid + vapour, 2),
                    model_liquid_burn_s: round(l, 2),
                    model_vapour_burn_s: round(v, 2),
                    model_transition_s: round(sm.liquid_end_s, 2),
                    learned_correction: input.phase_correction.is_some(),
                });
            } else {
                out.unavailable.push(
                    "Liquid and vapour burn times: the model burn shows no liquid→vapour transition."
                        .into(),
                );
            }
        }
        None => {
            out.curves = vec![curve(
                CURVE_THRUST,
                "Thrust",
                "N",
                1,
                t.iter().zip(&m.f).map(|(a, b)| [*a, *b]).collect(),
            )];
            out.unavailable.push(
                "Chamber and tank pressure, mass flows, O/F, the oxidiser left and the liquid/vapour burn times need the physics motor model; the station flies the impulse-scaling fallback (a measured curve scaled to the fitted impulse).".into(),
            );
        }
    }
    if let Some(p) = &out.phases {
        out.markers
            .push(marker(p.ignition_s, "ignition", "Ignition"));
        out.markers.push(marker(
            p.model_transition_s,
            "transition",
            "Liquid → vapour (model)",
        ));
        if p.learned_correction && (p.transition_s - p.model_transition_s).abs() >= 0.01 {
            out.markers.push(marker(
                p.transition_s,
                "transition_predicted",
                "Liquid → vapour (with the learned correction)",
            ));
        }
        out.markers.push(marker(p.burnout_s, "burnout", "Burnout"));
    } else if let Some((on, off, _)) = window {
        out.markers.push(marker(on, "ignition", "Ignition"));
        out.markers.push(marker(off, "burnout", "Burnout"));
    }
    out.motor = s;
    // ---- The flight on this motor.
    let r = fly(input, &env, m);
    let mut flights = 1u32;
    let origin = flight_predictor::geo::Origin {
        lat_deg: input.weather.site.lat_deg,
        lon_deg: input.weather.site.lon_deg,
        alt_msl_m: input.weather.site.alt_msl_m,
    };
    let b = r.drift_bearing_deg.to_radians();
    let (lat, lon) = origin.lat_lon(r.drift_m * b.sin(), r.drift_m * b.cos());
    out.flight = vec![
        scalar("apogee_m", "Apogee (AGL)", r.apogee_m, "m", 0),
        scalar(
            "time_to_apogee_s",
            "Time to apogee",
            r.apogee_s - r.liftoff_s,
            "s",
            1,
        ),
        scalar(
            "rail_exit_mps",
            "Rail exit speed",
            r.rail_exit_mps,
            "m/s",
            1,
        ),
        scalar(
            "rail_exit_twr",
            "Thrust-to-weight off the rail",
            r.rail_exit_twr,
            "",
            2,
        ),
        scalar("max_mach", "Max Mach", r.max_mach, "", 2),
        scalar(
            "max_q_kpa",
            "Max dynamic pressure",
            r.max_q_pa / 1000.0,
            "kPa",
            1,
        ),
        scalar(
            "max_accel_g",
            "Max acceleration",
            r.max_accel_mps2 / hybrid::G0,
            "g",
            1,
        ),
        scalar("max_speed_mps", "Max speed", r.max_speed_mps, "m/s", 0),
        scalar("burnout_s", "Burnout (flight)", r.burnout_s, "s", 2),
        scalar("drift_m", "Landing drift", r.drift_m, "m", 0),
        scalar(
            "drift_bearing_deg",
            "Landing bearing",
            r.drift_bearing_deg,
            "°",
            0,
        ),
    ];
    out.landing = Some(Landing {
        lat_deg: round(lat, 7),
        lon_deg: round(lon, 7),
        drift_m: round(r.drift_m, 1),
        drift_bearing_deg: round(r.drift_bearing_deg, 1),
    });
    if r.liftoff_s <= 0.0 {
        out.warnings
            .push("The motor does not lift the vehicle off the rail.".into());
    }
    // ---- Required impulse for the target and the fill that gives it.
    let mut imp = ImpulseBudget {
        available_ns: round(fm.impulse_ns, 0),
        sigma_ns: round(fm.impulse_ns * fm.sigma_rel, 0),
        target_apogee_m: basis.target_apogee_m,
        ..Default::default()
    };
    match basis.target_apogee_m {
        Some(target) => {
            let (req, status, n) = required_impulse(input, &env, m, target);
            flights += n;
            imp.required_status = status.into();
            if let Some(req) = req {
                imp.required_ns = Some(round(req, 0));
                imp.margin_ns = Some(round(fm.impulse_ns - req, 0));
                imp.margin_pct = Some(round(100.0 * (fm.impulse_ns - req) / req, 1));
                let (f, fs) = fill_for_impulse(input, tc, psi, req);
                imp.fill_for_required_status = fs.into();
                if let Some(f) = f {
                    imp.fill_for_required_kg = Some(round(f, 2));
                    let (fm2, _, _) = motor_at(input, f, tc, psi);
                    flights += 1;
                    imp.apogee_at_fill_for_required_m =
                        Some(round(fly(input, &env, &fm2.motor).apogee_m, 0));
                }
            } else {
                out.warnings.push(match status {
                    STATUS_UNREACHABLE_HIGH => format!(
                        "No impulse up to {IMPULSE_K_MAX}× the motor's reaches {target:.0} m on this motor's shape."
                    ),
                    STATUS_UNREACHABLE_LOW => format!(
                        "Even {IMPULSE_K_MIN}× the motor's impulse flies above {target:.0} m."
                    ),
                    _ => "The motor has no impulse.".into(),
                });
            }
        }
        None => imp.required_status = STATUS_NO_TARGET.into(),
    }
    out.impulse = imp;
    // ---- Sensitivities (central differences on the whole chain).
    let mut at = |f: f64, c: f64, p: f64| {
        let (fm, _, _) = motor_at(input, f, c, p);
        flights += 1;
        (fly(input, &env, &fm.motor).apogee_m, fm.impulse_ns)
    };
    let mut sens = Vec::new();
    let df = SENS_FILL_KG.min(fill * 0.5);
    let (a1, i1) = at(fill + df, tc, psi);
    let (a0, i0) = at((fill - df).max(0.05), tc, psi);
    sens.push(Sensitivity {
        id: "fill_kg".into(),
        label: "Fill".into(),
        per: "per kg".into(),
        step: round(df, 3),
        apogee_m: round((a1 - a0) / (2.0 * df), 1),
        impulse_ns: round((i1 - i0) / (2.0 * df), 0),
    });
    let (a1, i1) = at(fill, tc + SENS_TANK_C, psi);
    let (a0, i0) = at(fill, tc - SENS_TANK_C, psi);
    sens.push(Sensitivity {
        id: "tank_temp_c".into(),
        label: "N₂O temperature".into(),
        per: "per °C".into(),
        step: SENS_TANK_C,
        apogee_m: round((a1 - a0) / (2.0 * SENS_TANK_C), 1),
        impulse_ns: round((i1 - i0) / (2.0 * SENS_TANK_C), 0),
    });
    let (a1, i1) = at(fill, tc, psi + SENS_PSI);
    let (a0, i0) = at(fill, tc, (psi - SENS_PSI).max(0.0));
    sens.push(Sensitivity {
        id: "supercharge_psi".into(),
        label: "Supercharge".into(),
        per: "per 10 psi".into(),
        step: SENS_PSI,
        apogee_m: round((a1 - a0) / 2.0, 1),
        impulse_ns: round((i1 - i0) / 2.0, 0),
    });
    out.sensitivities = sens;
    out.flights = flights;
    (out, fm.motor)
}

fn marker(t_s: f64, kind: &str, label: &str) -> Marker {
    Marker {
        t_s: round(t_s, 2),
        kind: kind.into(),
        label: label.into(),
    }
}
