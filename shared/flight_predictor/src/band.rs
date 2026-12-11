//! The apogee band (docs/flight-predictor.md, "Apogee band"): an interval at a
//! stated confidence from the input uncertainties, with each input's share.
//!
//! Three pieces, each replaceable on its own:
//! - the **input-uncertainty table** ([`Spread`], built by [`spreads`]): every
//!   input the flight depends on, its realistic 1σ and where that σ comes from
//!   (the fire archive, a sensor, the forecast, the .ork);
//! - the **motor** ([`crate::motor::MotorModel`]): a thrust curve for a fill and
//!   its impulse 1σ;
//! - the **propagation** ([`compute`]): the apogee flown at each input's
//!   ±z·σ (z the confidence's two-sided normal quantile) gives a quadratic
//!   response per input; a Monte Carlo over that response surface (no more
//!   flights) gives the interval. Inputs are independent; interactions between
//!   inputs are not modelled (a test checks the surface against a Monte Carlo
//!   of full flights).
//!
//! Nothing is stacked worst-case: each input is a 1σ normal, and the interval
//! is the [(1−c)/2, (1+c)/2] quantiles of their combined effect.
use crate::geo::{Rng, round};
use serde::{Deserialize, Serialize};

/// The band's confidence: a 90 % interval (5th to 95th percentile).
pub const CONFIDENCE: f64 = 0.90;
/// Samples of the response surface (arithmetic only, no flights).
const SURFACE_SAMPLES: usize = 20_000;

/// One input's uncertainty: 1σ in `unit`, and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spread {
    /// `impulse`, `fill`, `tank_temp`, `tank_pressure`, `drag`, `dry_mass`,
    /// `wind`, `air_temp`, `air_pressure`.
    pub key: String,
    pub label: String,
    /// 1σ in `unit` (`fraction` for relative inputs).
    pub sigma: f64,
    /// `fraction`, `kg`, `°C`, `psi`, `m/s`, `hPa`.
    pub unit: String,
    /// Where the σ comes from.
    pub source: String,
    /// Measured now (a sensor or the fill reading) rather than planned or assumed.
    #[serde(default)]
    pub measured: bool,
}

impl Spread {
    pub fn new(key: &str, label: &str, sigma: f64, unit: &str, source: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            sigma,
            unit: unit.into(),
            source: source.into(),
            measured: false,
        }
    }
    fn measured(mut self, yes: bool) -> Self {
        self.measured = yes;
        self
    }
    /// "±9.8 %", "±0.15 kg".
    pub fn sigma_text(&self) -> String {
        match self.unit.as_str() {
            "fraction" => format!("±{:.1} %", self.sigma * 100.0),
            "kg" => format!("±{:.2} kg", self.sigma),
            "m/s" | "°C" | "hPa" => format!("±{:.1} {}", self.sigma, self.unit),
            u => format!("±{:.0} {u}", self.sigma),
        }
    }
}

/// What the table needs to know about the run: which values are measured.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Basis {
    /// The fill is the loaded fill's reading (else a target the cutoff aims at).
    pub fill_measured: bool,
    /// The GSE fill cutoff lands within ± this of the target (kg).
    pub fill_tolerance_kg: f64,
    /// The tank pressure is the tank PT's reading (else the regulator set point).
    pub tank_pressure_measured: bool,
    /// The N₂O temperature is measured (else the surface temperature stands in).
    pub tank_temp_measured: bool,
    /// The drag scale's 1σ from flight calibrations and how many there are
    /// (None: no flight of this vehicle yet).
    pub drag_sigma_rel: Option<f64>,
    pub drag_flights: usize,
    /// The surface pressure is the station's barometer on the pad.
    pub pressure_measured: bool,
    /// Hours from the forecast to the launch (0 for live observations).
    pub weather_lead_h: f64,
    /// The weather is a manual entry or the model's assumption.
    pub weather_manual: bool,
    /// The forecast gust (m/s): gustiness widens the wind σ.
    pub gust_mps: f64,
}

/// Fill reading 1σ (kg): the KG50 fill cell re-tared before the fill. Its
/// noise is 0.03–0.1 kg and its zero drifts up to 0.07 kg/min at night
/// (docs/loadcell-investigation-2026-11.md §2.4): about 0.1 kg over the
/// minutes from the end of the fill to the launch, RSS with the noise.
pub const FILL_READING_SIGMA_KG: f64 = 0.12;
/// Tank PT 1σ (psi): ±0.25 % of a 0–1500 psi span (about 4 psi) plus the
/// readout; taken as 5 psi.
pub const TANK_PT_SIGMA_PSI: f64 = 5.0;
/// Regulator set point 1σ (psi): droop and setting resolution of the N2
/// regulator that caps a supercharged tank.
pub const REGULATOR_SIGMA_PSI: f64 = 15.0;
/// N₂O temperature 1σ (°C) with no sensor: the tank against the surface air
/// (fill-line chilling, sun on the tank) is not measured; 4 °C is assumed.
pub const TANK_TEMP_PROXY_SIGMA_C: f64 = 4.0;
/// N₂O temperature 1σ with a tank sensor (a thermocouple on the tank wall).
pub const TANK_TEMP_SENSOR_SIGMA_C: f64 = 1.0;
/// Drag 1σ before any flight of this vehicle: the component build-up agrees
/// with the .ork's OpenRocket simulations within 2 % (docs/apogee-planner.md
/// §11), but OpenRocket's own drag against flown rockets is typically within
/// about ±10 %; 8 % is taken as 1σ.
pub const DRAG_SIGMA_UNFLOWN: f64 = 0.08;
/// Drag 1σ floor after flights (the calibration scatter, at least this).
pub const DRAG_SIGMA_FLOOR: f64 = 0.03;
/// Dry mass 1σ (kg): the 40.84 kg stage mass was weighed (Midland); whether
/// the ~1.1 kg fuel grain was in it is not recorded (vehicle.json
/// `dry_mass_source`), so ±1.1 kg is taken as a 2σ range.
pub const DRY_MASS_SIGMA_KG: f64 = 0.55;

/// The input-uncertainty table for one run. `impulse` comes from the motor
/// (its curve's own 1σ and the source of it).
pub fn spreads(basis: &Basis, impulse_sigma_rel: f64, impulse_source: &str) -> Vec<Spread> {
    let mut v = vec![Spread::new(
        "impulse",
        "Motor impulse",
        impulse_sigma_rel,
        "fraction",
        impulse_source,
    )];
    v.push(if basis.fill_measured {
        Spread::new(
            "fill",
            "Loaded fill",
            FILL_READING_SIGMA_KG,
            "kg",
            "fill cell reading (KG50 re-tared before the fill: noise and zero drift)",
        )
        .measured(true)
    } else {
        let tol = basis.fill_tolerance_kg.max(0.0);
        // The cutoff lands uniformly within ±tol: σ = tol/√3, RSS the reading.
        let s = ((tol * tol) / 3.0 + FILL_READING_SIGMA_KG.powi(2)).sqrt();
        Spread::new(
            "fill",
            "Fill at cutoff",
            s,
            "kg",
            format!(
                "fill cutoff within ±{tol:.2} kg of the target (uniform) and the fill cell reading (±{FILL_READING_SIGMA_KG:.2} kg)"
            ),
        )
    });
    v.push(if basis.tank_temp_measured {
        Spread::new(
            "tank_temp",
            "N₂O temperature",
            TANK_TEMP_SENSOR_SIGMA_C,
            "°C",
            "tank temperature sensor",
        )
        .measured(true)
    } else {
        Spread::new(
            "tank_temp",
            "N₂O temperature",
            TANK_TEMP_PROXY_SIGMA_C,
            "°C",
            "no tank temperature sensor: the surface temperature stands in (assumed ±4 °C)",
        )
    });
    v.push(if basis.tank_pressure_measured {
        Spread::new(
            "tank_pressure",
            "Tank pressure",
            TANK_PT_SIGMA_PSI,
            "psi",
            "tank PT reading",
        )
        .measured(true)
    } else {
        Spread::new(
            "tank_pressure",
            "Tank pressure",
            REGULATOR_SIGMA_PSI,
            "psi",
            "regulator set point (droop and setting)",
        )
    });
    v.push(match basis.drag_sigma_rel {
        Some(s) if basis.drag_flights > 0 => Spread::new(
            "drag",
            "Drag (Cd)",
            s.max(DRAG_SIGMA_FLOOR),
            "fraction",
            format!(
                "flight calibration from {} flight(s)",
                basis.drag_flights
            ),
        ),
        _ => Spread::new(
            "drag",
            "Drag (Cd)",
            DRAG_SIGMA_UNFLOWN,
            "fraction",
            "no flight of this vehicle yet: OpenRocket-style drag build-up (within 2 % of the .ork's own simulations; OpenRocket vs flights typically ±10 %)",
        ),
    });
    v.push(Spread::new(
        "dry_mass",
        "Dry mass",
        DRY_MASS_SIGMA_KG,
        "kg",
        "weighed 40.84 kg (.ork stage override); fuel grain in or out of the weighing not recorded",
    ));
    // Weather: the planner's forecast σ (docs/apogee-planner.md §4).
    let (t, w) = if basis.weather_manual {
        (3.0, 2.0)
    } else {
        (
            1.5 + 0.2 * basis.weather_lead_h.max(0.0),
            1.5 + 0.25 * basis.weather_lead_h.max(0.0),
        )
    };
    let src = if basis.weather_manual {
        "manual weather entry".to_string()
    } else {
        format!(
            "forecast {:.1} h ahead of the launch",
            basis.weather_lead_h.max(0.0)
        )
    };
    v.push(Spread::new(
        "wind",
        "Wind (whole profile)",
        (w + basis.gust_mps.max(0.0)).min(10.0),
        "m/s",
        format!("{src}, gusts included"),
    ));
    v.push(Spread::new(
        "air_temp",
        "Air temperature",
        t.min(8.0),
        "°C",
        src.clone(),
    ));
    v.push(if basis.pressure_measured {
        Spread::new(
            "air_pressure",
            "Air pressure",
            0.5,
            "hPa",
            "the station's barometer on the pad",
        )
        .measured(true)
    } else {
        Spread::new("air_pressure", "Air pressure", 1.5, "hPa", src)
    });
    v
}

/// One input's effect on the apogee.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Contributor {
    pub key: String,
    pub label: String,
    /// The input's 1σ as text ("±9.8 %") and its source.
    pub spread: String,
    pub source: String,
    #[serde(default)]
    pub measured: bool,
    /// Apogee with this input alone at −1σ and +1σ (m).
    pub minus_m: f64,
    pub plus_m: f64,
    /// This input's 1σ effect on the apogee (m).
    pub sigma_m: f64,
    /// Its share of the apogee variance (0..1; the shares add to 1).
    pub share: f64,
}

/// The apogee interval at a stated confidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApogeeBand {
    /// 0.9: the interval holds the apogee with 90 % probability under the
    /// stated input uncertainties.
    pub confidence: f64,
    pub low_m: f64,
    pub high_m: f64,
    /// The nominal (all inputs at their values).
    pub nominal_m: f64,
    /// 1σ of the apogee (m).
    pub sigma_m: f64,
    /// Largest share first.
    pub contributors: Vec<Contributor>,
    /// How it was computed, in a line.
    pub method: String,
    /// Flights flown for it.
    pub flights: u32,
}

impl ApogeeBand {
    /// The largest contributors, `n` of them, as "Motor impulse 92 %".
    pub fn top(&self, n: usize) -> String {
        self.contributors
            .iter()
            .take(n)
            .map(|c| format!("{} {:.0} %", c.label, c.share * 100.0))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// The two-sided standard normal quantile for a confidence (0.9 → 1.645).
pub fn z_for(confidence: f64) -> f64 {
    // Acklam's inverse normal is overkill here: bisection on erf.
    let p = 0.5 + confidence.clamp(0.5, 0.999) / 2.0;
    let (mut lo, mut hi) = (0.0, 6.0);
    for _ in 0..60 {
        let m = 0.5 * (lo + hi);
        if normal_cdf(m) < p {
            lo = m;
        } else {
            hi = m;
        }
    }
    0.5 * (lo + hi)
}

fn normal_cdf(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

/// Abramowitz–Stegun 7.1.26 (|error| < 1.5e-7).
fn erf(x: f64) -> f64 {
    let s = x.signum();
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let y = 1.0
        - (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736) * t
            + 0.254_829_592)
            * t
            * (-x * x).exp();
    s * y
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let x = p * (sorted.len() - 1) as f64;
    let (i, f) = (x.floor() as usize, x - x.floor());
    let j = (i + 1).min(sorted.len() - 1);
    sorted[i] + (sorted[j] - sorted[i]) * f
}

/// The band: `fly(key, delta)` flies the run with input `key` moved by
/// `delta` (in the spread's unit; everything else nominal) and returns the
/// apogee. Two flights per input plus the nominal.
pub fn compute(
    spreads: &[Spread],
    nominal_m: f64,
    confidence: f64,
    fly: &mut dyn FnMut(&str, f64) -> f64,
) -> ApogeeBand {
    let z = z_for(confidence);
    // Per input: a(u) = b·u + c·u² in units of σ, through ±z.
    let mut terms = Vec::new();
    for s in spreads.iter().filter(|s| s.sigma > 0.0) {
        let hi = fly(&s.key, z * s.sigma);
        let lo = fly(&s.key, -z * s.sigma);
        let b = (hi - lo) / (2.0 * z);
        let c = ((hi + lo) / 2.0 - nominal_m) / (z * z);
        terms.push((s, b, c));
    }
    let var: Vec<f64> = terms.iter().map(|(_, b, c)| b * b + 2.0 * c * c).collect();
    let total: f64 = var.iter().sum();
    let mut rng = Rng::new(0x5EED_BA4D);
    let mut samples = Vec::with_capacity(SURFACE_SAMPLES);
    for _ in 0..SURFACE_SAMPLES {
        let mut a = nominal_m;
        for (_, b, c) in &terms {
            let u = rng.normal();
            a += b * u + c * u * u;
        }
        samples.push(a);
    }
    samples.sort_by(f64::total_cmp);
    let mut contributors: Vec<Contributor> = terms
        .iter()
        .zip(&var)
        .map(|((s, b, c), v)| Contributor {
            key: s.key.clone(),
            label: s.label.clone(),
            spread: s.sigma_text(),
            source: s.source.clone(),
            measured: s.measured,
            minus_m: round(nominal_m - b + c, 1),
            plus_m: round(nominal_m + b + c, 1),
            sigma_m: round(v.sqrt(), 1),
            share: if total > 0.0 {
                round(v / total, 4)
            } else {
                0.0
            },
        })
        .collect();
    contributors.sort_by(|a, b| b.share.total_cmp(&a.share));
    ApogeeBand {
        confidence,
        low_m: round(percentile(&samples, (1.0 - confidence) / 2.0), 1),
        high_m: round(percentile(&samples, (1.0 + confidence) / 2.0), 1),
        nominal_m: round(nominal_m, 1),
        sigma_m: round(total.sqrt(), 1),
        contributors,
        method: format!(
            "{:.0} % interval: each input flown at ±{z:.2}σ (a quadratic response per input), {SURFACE_SAMPLES} Monte Carlo samples of the inputs over that response; inputs independent, no worst-case stacking",
            confidence * 100.0
        ),
        flights: 2 * terms.len() as u32,
    }
}

/// One run to band: the vehicle, weather, motor and the fill's state.
pub struct Case<'a> {
    pub cfg: &'a crate::flight::Config,
    pub weather: &'a crate::weather::Snapshot,
    pub motor: &'a dyn crate::motor::MotorModel,
    pub fill_kg: f64,
    pub tank_c: f64,
    pub supercharge_psi: f64,
    pub tank_volume_l: f64,
    pub dt: f64,
    /// A learned impulse multiplier for (fill, tank °C, psi); None: 1.
    pub impulse_correction: Option<&'a dyn Fn(f64, f64, f64) -> f64>,
}

impl Case<'_> {
    /// The motor at the case's fill and tank state.
    pub fn motor_now(&self) -> crate::motor::FillMotor {
        self.fill_motor(
            self.fill_kg,
            self.tank_c,
            self.supercharge_psi,
            1.0,
            self.cfg,
        )
    }
    fn fill_motor(
        &self,
        fill: f64,
        tc: f64,
        psi: f64,
        k: f64,
        cfg: &crate::flight::Config,
    ) -> crate::motor::FillMotor {
        let k = k * self.impulse_correction.map_or(1.0, |f| f(fill, tc, psi));
        self.motor
            .fill_motor(cfg, fill, tc, psi, self.tank_volume_l, k)
    }
    /// The nominal flight.
    pub fn fly(&self) -> crate::flight::FlightResult {
        self.fly_with(None)
    }
    /// The flight with input `key` moved by `delta` (in its spread's unit).
    pub fn fly_with(&self, moved: Option<(&str, f64)>) -> crate::flight::FlightResult {
        self.fly_reusing(moved, None)
    }
    /// [`Case::fly_with`] reusing the nominal motor (`motor_now`) where the
    /// moved input does not change the burn: the vehicle and weather inputs,
    /// and the impulse when the model's impulse factor only scales thrust.
    pub fn fly_reusing(
        &self,
        moved: Option<(&str, f64)>,
        nominal: Option<&crate::motor::FillMotor>,
    ) -> crate::flight::FlightResult {
        use crate::flight;
        let (key, d) = moved.unwrap_or(("", 0.0));
        let mut cfg = self.cfg.clone();
        let mut w = self.weather.clone();
        let (mut fill, mut tc, mut psi, mut k) =
            (self.fill_kg, self.tank_c, self.supercharge_psi, 1.0);
        match key {
            "impulse" => k = (1.0 + d).max(0.05),
            "fill" => fill = (fill + d).max(0.1),
            "tank_temp" => tc += d,
            "tank_pressure" => psi = (psi + d).max(0.0),
            "drag" => cfg.aero.cd_scale *= (1.0 + d).max(0.05),
            "dry_mass" => cfg.vehicle.dry_mass_kg = (cfg.vehicle.dry_mass_kg + d).max(1.0),
            "wind" => {
                let base = w.wind_mps.max(0.5);
                let f = ((base + d) / base).max(0.0);
                w.wind_mps *= f;
                w.gust_mps *= f;
                for l in &mut w.levels {
                    l.speed_mps *= f;
                }
            }
            "air_temp" => {
                w.surface_temp_c += d;
                for l in &mut w.levels {
                    if let Some(t) = l.temp_c.as_mut() {
                        *t += d;
                    }
                }
            }
            "air_pressure" => {
                let p = w
                    .surface_pressure_pa
                    .unwrap_or_else(|| flight::atmosphere(w.site.alt_msl_m, 0.0, 101_325.0).1);
                w.surface_pressure_pa = Some(p + d * 100.0);
            }
            _ => {}
        }
        let same_burn = !matches!(key, "fill" | "tank_temp" | "tank_pressure")
            && (key != "impulse" || self.motor.impulse_scales_thrust());
        let built;
        let m = match nominal.filter(|_| same_burn) {
            Some(n) if k != 1.0 => {
                built = n.motor.thrust_scaled(k);
                &built
            }
            Some(n) => &n.motor,
            None => {
                built = self.fill_motor(fill, tc, psi, k, &cfg).motor;
                &built
            }
        };
        let env = w.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        flight::fly(&cfg, &env, m, self.dt)
    }
    /// The band for this case: its table from `basis` and the motor's 1σ.
    pub fn band(
        &self,
        basis: &Basis,
        confidence: f64,
    ) -> (crate::flight::FlightResult, ApogeeBand, Vec<Spread>) {
        let fm = self.motor_now();
        let nominal = self.fly_reusing(None, Some(&fm));
        let table = spreads(basis, fm.sigma_rel, &self.motor.sigma_source());
        let mut b = compute(&table, nominal.apogee_m, confidence, &mut |key, d| {
            self.fly_reusing(Some((key, d)), Some(&fm)).apogee_m
        });
        b.flights += 1;
        (nominal, b, table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn z_matches_the_normal_table() {
        assert!((z_for(0.90) - 1.6449).abs() < 1e-3);
        assert!((z_for(0.95) - 1.9600).abs() < 1e-3);
    }

    #[test]
    fn a_linear_input_gives_the_normal_interval_and_all_the_share() {
        let s = vec![
            Spread::new("impulse", "Motor impulse", 0.1, "fraction", "test"),
            Spread::new("fill", "Fill", 0.0, "kg", "test"),
        ];
        let b = compute(&s, 3000.0, 0.9, &mut |_, d| 3000.0 + 3000.0 * d);
        assert!((b.sigma_m - 300.0).abs() < 0.5, "{}", b.sigma_m);
        assert!(
            (b.low_m - (3000.0 - 1.645 * 300.0)).abs() < 15.0,
            "{}",
            b.low_m
        );
        assert!(
            (b.high_m - (3000.0 + 1.645 * 300.0)).abs() < 15.0,
            "{}",
            b.high_m
        );
        assert_eq!(b.contributors.len(), 1);
        assert_eq!(b.contributors[0].share, 1.0);
        assert_eq!(b.flights, 2);
    }

    #[test]
    fn independent_inputs_add_in_quadrature_not_worst_case() {
        let s = vec![
            Spread::new("a", "A", 1.0, "kg", "t"),
            Spread::new("b", "B", 1.0, "kg", "t"),
        ];
        let b = compute(&s, 0.0, 0.9, &mut |k, d| {
            if k == "a" { 300.0 * d } else { 400.0 * d }
        });
        assert!((b.sigma_m - 500.0).abs() < 0.5);
        // Worst-case stacking would be ±(300+400)·1.645 = ±1151.
        assert!((b.high_m - 822.0).abs() < 25.0, "{}", b.high_m);
        assert_eq!(b.contributors[0].key, "b");
        assert!((b.contributors[0].share - 0.64).abs() < 1e-3);
    }

    #[test]
    fn measured_values_narrow_their_spreads() {
        let planned = spreads(
            &Basis {
                fill_tolerance_kg: 0.1,
                ..Default::default()
            },
            0.1,
            "fit",
        );
        let measured = spreads(
            &Basis {
                fill_measured: true,
                tank_pressure_measured: true,
                tank_temp_measured: true,
                pressure_measured: true,
                fill_tolerance_kg: 0.1,
                ..Default::default()
            },
            0.1,
            "fit",
        );
        for key in ["fill", "tank_pressure", "tank_temp", "air_pressure"] {
            let p = planned.iter().find(|s| s.key == key).unwrap();
            let m = measured.iter().find(|s| s.key == key).unwrap();
            assert!(m.sigma < p.sigma, "{key}");
            assert!(m.measured && !p.measured, "{key}");
        }
    }
}
