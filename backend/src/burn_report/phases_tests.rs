//! Burn phase detection: the recorded fires (regression and leave-one-out
//! calibration) and synthetic burns with known phases (accuracy, noise,
//! missing channels). `cargo test burn_report::phases -- --nocapture` prints
//! the tables quoted in docs/apogee-planner.md section 8.1.
use super::phases::{self, BurnPhases, Channels, Params};
use super::*;

const WINDOW_1031: &str = include_str!("fixtures/fire_20261031_window.csv");

fn channel(text: &str, name: &str) -> Vec<(f64, f64)> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
        .filter_map(|l| {
            let mut f = l.split(',');
            let t = f.next()?.parse::<f64>().ok()?;
            (f.next()? == name).then_some(())?;
            Some((t, f.next()?.parse::<f64>().ok()?))
        })
        .collect()
}

/// The 2026-10-31 fire as a report from the committed window (valve open at
/// t = 0): chamber and tank PTs and KG50; KG1000 never took load.
pub(crate) fn fire_1031_report() -> BurnReport {
    let t0 = 1_800_000_000_000i64;
    let mut inputs = Inputs {
        valve_open_ms: vec![t0],
        ..Default::default()
    };
    for (name, ty, sender) in [
        ("kg50_kg", "LOADCELL_50_WEIGHT_KG", "DAQ"),
        ("tank_psi", "PRESSURE_TRANSDUCER_CALIBRATED", "VB"),
        ("chamber_psig", "COMBUSTION_CHAMBER_PRESSURE", "DAQ"),
    ] {
        for (t, v) in channel(WINDOW_1031, name) {
            inputs.push_gs(t0 + (t * 1000.0).round() as i64, ty, sender, &[Some(v)]);
        }
    }
    let meta = Meta {
        id: "fire-1031".into(),
        capture_id: None,
        capture_label: "fire 2026-10-31".into(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    };
    compute(&inputs, meta).unwrap()
}

/// A recorded fire and the liquid→vapour transition its analysis marked.
struct Fire {
    name: &'static str,
    report: BurnReport,
    /// s from the valve opening.
    truth_s: f64,
    how: &'static str,
}

fn fires() -> Vec<Fire> {
    vec![
        Fire {
            name: "2026-10-31",
            report: fire_1031_report(),
            // seed quality flag `chamber_pt`: "liquid phase about 5.3 s" from
            // the chamber rise 0.16 s after the valve opened.
            truth_s: 5.46,
            how: "chamber PT drop (seed note: liquid phase 5.3 s from the 0.16 s rise)",
        },
        Fire {
            name: "2026-11-16",
            report: tests::real_fire_report(),
            // testfire_20261116 provenance: "liquid phase (tank-pressure knee)
            // ends about 2.7 s" on a time base 0.1 s after the valve opening.
            truth_s: 2.80,
            how: "tank-pressure knee (provenance: 2.7 s on the valve + 0.1 s base)",
        },
    ]
}

fn detect_with(r: &BurnReport, p: &Params) -> BurnPhases {
    let trusted = !r.quality_flags.iter().any(|f| f.code == "kg1000_no_load");
    phases::detect(
        &Channels {
            thrust: if trusted { &r.curve } else { &[] },
            tank: &r.tank_curve,
            chamber: &r.chamber_curve,
            valve_open_s: Some(0.0),
        },
        p,
    )
}

/// The fraction of `channel` that `p` sets.
fn set_frac(p: &mut Params, channel: &str, frac: f64) {
    match channel {
        "tank" => p.tank_frac = frac,
        "chamber" => p.chamber_frac = frac,
        _ => p.thrust_frac = frac,
    }
}

const CHANNELS: [&str; 3] = ["tank", "chamber", "thrust"];
const GRID: [f64; 13] = [
    0.20, 0.25, 0.30, 0.35, 0.40, 0.45, 0.50, 0.55, 0.60, 0.65, 0.70, 0.75, 0.80,
];
/// A channel's knee within this of the marked transition counts as right.
const TOLERANCE_S: f64 = 0.20;
/// A channel with no fire to learn from keeps this window fraction.
const UNCALIBRATED: f64 = 0.50;

/// Each channel's window fraction from `train`: the middle of the longest run
/// of grid values whose knee is valid and within the tolerance on every
/// training fire that has the channel (the value with the widest margin).
fn calibrate(train: &[&Fire]) -> Params {
    let mut p = Params::default();
    for channel in CHANNELS {
        let mut ok = Vec::new();
        let mut seen = false;
        for frac in GRID {
            let mut q = Params::default();
            set_frac(&mut q, channel, frac);
            let mut good = true;
            for f in train {
                let d = detect_with(&f.report, &q);
                if !d.channels.iter().any(|c| c == channel) {
                    continue;
                }
                seen = true;
                let e = d.evidence.iter().find(|e| e.channel == channel);
                good &= e.is_some_and(|e| e.note.is_empty() || e.note.starts_with("disagrees"))
                    && e.is_some_and(|e| (e.knee_s - f.truth_s).abs() <= TOLERANCE_S);
            }
            ok.push(good);
        }
        let frac = if !seen {
            UNCALIBRATED
        } else {
            let (mut best, mut run_start, mut best_len) = (None, 0, 0);
            for i in 0..=ok.len() {
                if i < ok.len() && ok[i] {
                    continue;
                }
                let len = i - run_start;
                if len > best_len {
                    best_len = len;
                    best = Some((GRID[run_start] + GRID[i - 1]) / 2.0);
                }
                run_start = i + 1;
            }
            best.map_or(UNCALIBRATED, |v| (v * 20.0).round() / 20.0)
        };
        set_frac(&mut p, channel, frac);
    }
    p
}

#[test]
fn recorded_fires_regression() {
    println!(
        "| Fire | channels | ignition | liquid start | transition (±σ) | marked | error | burnout | tank empty | confidence |"
    );
    println!("|---|---|---|---|---|---|---|---|---|---|");
    for f in fires() {
        let d = f
            .report
            .phases
            .clone()
            .expect("every report carries its phases");
        assert_eq!(d, detect_with(&f.report, &Params::default()));
        assert_eq!(d.detector_version, phases::DETECTOR_VERSION);
        let tr = d.transition_s.expect("a transition");
        println!(
            "| {} | {} | {:?} | {:?} | {:.2} ± {:.2} | {:.2} | {:+.2} | {:?} | {:?} | {:.2} {} |",
            f.name,
            d.channels.join("+"),
            d.ignition_s,
            d.liquid_start_s,
            tr,
            d.transition_sigma_s.unwrap_or(0.0),
            f.truth_s,
            tr - f.truth_s,
            d.burnout_s,
            d.tank_empty_s,
            d.confidence,
            d.confidence_label
        );
        for e in &d.evidence {
            println!(
                "    {} knee {:.2} s (slope {:.1} → {:.1}, gain {:.3}, window {:?}) used {} {}",
                e.channel,
                e.knee_s,
                e.slope_before,
                e.slope_after,
                e.fit_gain,
                e.window,
                e.used,
                e.note
            );
        }
        println!("    {:?}", d.notes);
        println!(
            "    liquid {:?} s / vapour {:?} s, impulse {:?} / {:?} N·s, average {:?} / {:?} N, tank at transition {:?} psig; {}",
            d.liquid_burn_s,
            d.vapor_burn_s,
            d.liquid_impulse_ns,
            d.vapor_impulse_ns,
            d.liquid_avg_thrust_n,
            d.vapor_avg_thrust_n,
            d.tank_psi_at_transition,
            f.how
        );
        assert!((tr - f.truth_s).abs() <= TOLERANCE_S, "{}: {tr}", f.name);
        assert!(
            d.confidence_label == "high" || d.confidence_label == "medium",
            "{d:?}"
        );
    }
    // Recorded values (detector version 1).
    let f = fires();
    let d1031 = f[0].report.phases.clone().unwrap();
    let d1116 = f[1].report.phases.clone().unwrap();
    // 10-31: chamber rise at 0.13-0.15 s; tank and chamber knees; the chamber
    // back to its offset by about 6.2 s; the tank blown down near 8.8 s; no
    // trusted thrust (KG1000 never took load).
    assert!(
        d1031.ignition_s.is_some_and(|t| (0.1..0.2).contains(&t)),
        "{d1031:?}"
    );
    assert!(
        d1031.burnout_s.is_some_and(|t| (5.9..6.5).contains(&t)),
        "{d1031:?}"
    );
    assert!(
        d1031.tank_empty_s.is_some_and(|t| (8.3..9.2).contains(&t)),
        "{d1031:?}"
    );
    assert!(d1031.liquid_impulse_ns.is_none() && !d1031.channels.contains(&"thrust".into()));
    assert!(
        d1031
            .evidence
            .iter()
            .any(|e| e.channel == "chamber" && e.used)
    );
    // 11-16: no chamber PT; the tank knee (the thrust shows none: its liquid
    // phase decays steadily); ignition to burnout is the burn report's burn
    // time (5 % of peak); most of the impulse in the liquid phase.
    assert!(!d1116.channels.contains(&"chamber".into()));
    assert!(
        d1116
            .total_burn_s
            .is_some_and(|t| (t - f[1].report.burn_time_s).abs() < 0.06),
        "{:?} vs the report's {}",
        d1116.total_burn_s,
        f[1].report.burn_time_s
    );
    assert!(
        d1116.tank_empty_s.is_some_and(|t| (7.0..7.6).contains(&t)),
        "{d1116:?}"
    );
    let frac = d1116.liquid_impulse_fraction.unwrap();
    assert!((0.6..0.85).contains(&frac), "{frac}");
    let split = d1116.liquid_impulse_ns.unwrap() + d1116.vapor_impulse_ns.unwrap();
    assert!(
        (split - f[1].report.total_impulse_ns).abs() / f[1].report.total_impulse_ns < 0.02,
        "{split}"
    );
}

#[test]
fn calibration_on_the_recorded_fires_is_the_default_and_holds_leave_one_out() {
    let all = fires();
    let refs: Vec<&Fire> = all.iter().collect();
    let full = calibrate(&refs);
    println!(
        "all fires: tank {:.2}, chamber {:.2}, thrust {:.2}",
        full.tank_frac, full.chamber_frac, full.thrust_frac
    );
    let d = Params::default();
    assert_eq!(
        (full.tank_frac, full.chamber_frac, full.thrust_frac),
        (d.tank_frac, d.chamber_frac, d.thrust_frac),
        "the defaults are the calibration on every recorded fire"
    );
    println!("| held out | fractions learnt from the other | transition | marked | error |");
    println!("|---|---|---|---|---|");
    let mut worst = 0.0f64;
    for (i, held) in all.iter().enumerate() {
        let train: Vec<&Fire> = all
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .map(|(_, f)| f)
            .collect();
        let p = calibrate(&train);
        let det = detect_with(&held.report, &p);
        let tr = det.transition_s.expect("a transition");
        let err = tr - held.truth_s;
        worst = worst.max(err.abs());
        println!(
            "| {} | tank {:.2}, chamber {:.2}, thrust {:.2} | {:.2} | {:.2} | {:+.2} |",
            held.name, p.tank_frac, p.chamber_frac, p.thrust_frac, tr, held.truth_s, err
        );
    }
    assert!(worst <= TOLERANCE_S, "leave-one-out error {worst}");
}

// ------------------------------------------------------------------ synthetic

/// A synthetic burn with known phases: self-pressurised tank sagging
/// linearly while liquid is left, then blowing down exponentially; chamber
/// pressure following the tank and dropping to 45 % at the transition;
/// thrust proportional to the chamber pressure.
struct Synth {
    p0: f64,
    liquid_s: f64,
    tau_s: f64,
    noise: f64,
    spikes: bool,
}

const IGNITION_S: f64 = 0.15;

impl Synth {
    fn tank(&self, t: f64) -> f64 {
        let tl = IGNITION_S + self.liquid_s;
        let pl = self.p0 * 0.75;
        if t < 0.0 {
            self.p0
        } else if t <= tl {
            self.p0 - (self.p0 - pl) * t / tl
        } else {
            pl * (-(t - tl) / self.tau_s).exp()
        }
    }
    /// Chamber pressure above its 3 psi offset.
    fn chamber_rise(&self, t: f64) -> f64 {
        let tl = IGNITION_S + self.liquid_s;
        if t < IGNITION_S {
            return 0.0;
        }
        let ramp = ((t - IGNITION_S) / 0.2).min(1.0);
        let f = if t <= tl {
            1.0
        } else {
            0.45 + 0.55 * (-(t - tl) / 0.1).exp()
        };
        let v = 0.4 * self.tank(t) * ramp * f;
        // The flame goes out when the flow is too weak.
        if t > tl && v < 0.04 * 0.4 * self.p0 {
            0.0
        } else {
            v
        }
    }
    fn thrust(&self, t: f64) -> f64 {
        3000.0 / (0.4 * self.p0) * self.chamber_rise(t)
    }
    fn noise(&self, i: usize, salt: u64) -> f64 {
        // Deterministic: a hash of the sample index, uniform → about normal.
        let mut x = (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
        let mut s = 0.0;
        for _ in 0..4 {
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^= x >> 29;
            s += (x >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
        }
        s * 1.7
    }
    fn series(&self, f: impl Fn(f64) -> f64, dt: f64, scale: f64, salt: u64) -> Vec<[f64; 2]> {
        let n = (12.0 / dt) as usize;
        (0..n)
            .map(|i| {
                let t = (i as f64 + 0.5) * dt;
                let mut v = f(t) + self.noise * scale * self.noise(i, salt);
                if self.spikes && i % 37 == 11 {
                    v += 0.6 * scale;
                }
                [(t * 1000.0).round() / 1000.0, (v * 10.0).round() / 10.0]
            })
            .collect()
    }
    /// (thrust, tank, chamber) as the report carries them.
    fn curves(&self) -> (Vec<[f64; 2]>, Vec<[f64; 2]>, Vec<[f64; 2]>) {
        (
            self.series(|t| self.thrust(t), 0.05, 3000.0, 1),
            self.series(|t| self.tank(t).max(0.0), 0.1, self.p0, 2),
            self.series(|t| 3.0 + self.chamber_rise(t), 0.1, 0.4 * self.p0, 3),
        )
    }
    fn burnout(&self) -> f64 {
        let peak = 3000.0;
        let mut t = 12.0;
        while t > 0.0 && self.thrust(t) < 0.05 * peak {
            t -= 0.001;
        }
        t
    }
    fn liquid_impulse(&self) -> (f64, f64) {
        let tl = IGNITION_S + self.liquid_s;
        let mut liquid = 0.0;
        let mut vapor = 0.0;
        let dt = 0.0005;
        let mut t = 0.0;
        while t < 12.0 {
            let f = self.thrust(t + dt / 2.0) * dt;
            if t < tl {
                liquid += f;
            } else {
                vapor += f;
            }
            t += dt;
        }
        (liquid, vapor)
    }
}

fn run(s: &Synth, thrust: bool, tank: bool, chamber: bool) -> BurnPhases {
    let (f, t, c) = s.curves();
    phases::detect(
        &Channels {
            thrust: if thrust { &f } else { &[] },
            tank: if tank { &t } else { &[] },
            chamber: if chamber { &c } else { &[] },
            valve_open_s: Some(0.0),
        },
        &Params::default(),
    )
}

#[test]
fn synthetic_burns_recover_the_known_phases() {
    println!(
        "| liquid s | tank psig | noise | transition error s | burnout error s | liquid impulse error % | confidence |"
    );
    println!("|---|---|---|---|---|---|---|");
    let mut worst = (0.0f64, 0.0f64, 0.0f64);
    for liquid_s in [1.5, 2.7, 4.0, 5.5] {
        for (p0, tau_s) in [(400.0, 1.4), (750.0, 1.0)] {
            for noise in [0.0, 0.005, 0.01] {
                let s = Synth {
                    p0,
                    liquid_s,
                    tau_s,
                    noise,
                    spikes: false,
                };
                let d = run(&s, true, true, true);
                let truth = IGNITION_S + liquid_s;
                let err = d.transition_s.unwrap() - truth;
                let bo = d.burnout_s.unwrap() - s.burnout();
                let (li, _) = s.liquid_impulse();
                let ie = (d.liquid_impulse_ns.unwrap() - li) / li * 100.0;
                println!(
                    "| {liquid_s} | {p0} | {:.1} % | {err:+.3} | {bo:+.3} | {ie:+.1} | {:.2} {} |",
                    noise * 100.0,
                    d.confidence,
                    d.confidence_label
                );
                worst = (
                    worst.0.max(err.abs()),
                    worst.1.max(bo.abs()),
                    worst.2.max(ie.abs()),
                );
                assert!(
                    (d.ignition_s.unwrap() - IGNITION_S).abs() < 0.08,
                    "{:?}",
                    d.ignition_s
                );
                assert_eq!(d.confidence_label, "high", "{d:?}");
                assert!(d.evidence.iter().all(|e| e.used), "{:?}", d.evidence);
            }
        }
    }
    println!(
        "worst: transition {:.3} s, burnout {:.3} s, liquid impulse {:.1} %",
        worst.0, worst.1, worst.2
    );
    assert!(worst.0 <= 0.12, "transition {}", worst.0);
    // The 5 % crossing of the slow exponential tail moves with the noise.
    assert!(worst.1 <= 0.20, "burnout {}", worst.1);
    assert!(worst.2 <= 8.0, "liquid impulse {}", worst.2);
}

#[test]
fn noise_and_spikes_degrade_gracefully() {
    for (noise, spikes, limit) in [(0.02, false, 0.15), (0.03, true, 0.30)] {
        for liquid_s in [2.0, 4.5] {
            let s = Synth {
                p0: 600.0,
                liquid_s,
                tau_s: 1.2,
                noise,
                spikes,
            };
            let d = run(&s, true, true, true);
            let err = d.transition_s.unwrap() - (IGNITION_S + liquid_s);
            println!(
                "noise {noise} spikes {spikes} liquid {liquid_s}: error {err:+.3} s, confidence {}",
                d.confidence
            );
            assert!(err.abs() <= limit, "{err} {d:?}");
        }
    }
}

#[test]
fn missing_channels_lower_the_confidence_and_still_find_the_transition() {
    let s = Synth {
        p0: 600.0,
        liquid_s: 3.2,
        tau_s: 1.2,
        noise: 0.005,
        spikes: false,
    };
    let truth = IGNITION_S + 3.2;
    let all = run(&s, true, true, true);
    let no_chamber = run(&s, true, true, false);
    let tank_only = run(&s, false, true, false);
    let chamber_only = run(&s, false, false, true);
    let thrust_only = run(&s, true, false, false);
    for (name, d) in [
        ("all", &all),
        ("tank + thrust", &no_chamber),
        ("tank", &tank_only),
        ("chamber", &chamber_only),
        ("thrust", &thrust_only),
    ] {
        println!(
            "{name}: transition {:?} burnout {:?} confidence {} {} notes {:?}",
            d.transition_s, d.burnout_s, d.confidence, d.confidence_label, d.notes
        );
        assert!(
            (d.transition_s.unwrap() - truth).abs() <= 0.15,
            "{name}: {d:?}"
        );
    }
    assert!(all.confidence > no_chamber.confidence);
    assert!(no_chamber.confidence > tank_only.confidence || no_chamber.confidence == 1.0);
    assert!(tank_only.confidence > thrust_only.confidence);
    assert!(no_chamber.notes.iter().any(|n| n.contains("no chamber")));
    // Tank alone: no burnout, no impulse split, but the tank blow-down.
    assert!(tank_only.burnout_s.is_none() && tank_only.liquid_impulse_ns.is_none());
    assert!(tank_only.tank_empty_s.is_some());
    // Chamber alone: burnout from the chamber pressure.
    // (the slow vapour tail makes the 5 % crossing sensitive to noise)
    assert!((chamber_only.burnout_s.unwrap() - s.burnout()).abs() < 0.25);
    // Nothing at all: no phases, no panic.
    let none = phases::detect(&Channels::default(), &Params::default());
    assert!(none.transition_s.is_none() && none.confidence_label == "none");
    // A burn the liquid outlives (no knee in the window): no transition claimed.
    let flat: Vec<[f64; 2]> = (0..100)
        .map(|i| [i as f64 * 0.1, 500.0 - i as f64])
        .collect();
    let d = phases::detect(
        &Channels {
            tank: &flat,
            ..Default::default()
        },
        &Params::default(),
    );
    assert!(d.transition_s.is_none(), "{d:?}");
}
