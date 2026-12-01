//! What an OpenRocket file says about flight beyond its geometry: its recovery
//! devices (the descent rates and deployment the planner flies) and its stored
//! simulations, flown again by the station's model for a like-for-like check
//! (the Rust counterpart of tools/flight_profile/ork_sims.py).
use super::flight::{self, Config, Environment, Motor, RecoveryCfg, WindProfile};
use super::ork::Element;
use serde::{Deserialize, Serialize};

// ------------------------------------------------------------ recovery

/// One parachute or streamer of the design.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct RecoveryDevice {
    pub name: String,
    /// `parachute` or `streamer`.
    pub kind: String,
    pub cd: f64,
    pub area_m2: f64,
    /// OpenRocket's deploy event: `apogee`, `altitude`, `ejection`, `launch`, ...
    pub deploy_event: String,
    pub deploy_altitude_agl_m: Option<f64>,
    pub deploy_delay_s: f64,
}

impl RecoveryDevice {
    pub fn cda_m2(&self) -> f64 {
        self.cd * self.area_m2
    }
}

/// The design's recovery and the descent the planner flies from it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Recovery {
    pub devices: Vec<RecoveryDevice>,
    /// None when the file has no device deployed at apogee (the reference
    /// recovery is flown then).
    pub config: Option<RecoveryCfg>,
    pub notes: Vec<String>,
}

fn walk<'a>(el: &'a Element, out: &mut Vec<&'a Element>) {
    if matches!(el.name.as_str(), "parachute" | "streamer") {
        out.push(el);
    }
    for c in &el.children {
        walk(c, out);
    }
}

/// The recovery devices under `<rocket>` and the drogue/main descent they give
/// a vehicle of `descent_mass_kg` at a site `site_msl_m` (standard air): the
/// first device deployed at apogee is the drogue (its rate at the reference
/// height), the first deployed at an altitude the main (both stay out under
/// the main, as OpenRocket flies them).
pub fn recovery(rocket: &Element, descent_mass_kg: f64, site_msl_m: f64) -> Recovery {
    let reference = Config::reference().recovery;
    let mut els = Vec::new();
    walk(rocket, &mut els);
    let devices: Vec<RecoveryDevice> = els
        .iter()
        .map(|el| {
            let kind = el.name.clone();
            let area = if kind == "parachute" {
                std::f64::consts::PI * (el.num("diameter").unwrap_or(0.0) / 2.0).powi(2)
            } else {
                el.num("striplength").unwrap_or(0.0) * el.num("stripwidth").unwrap_or(0.0)
            };
            // "auto" Cd: OpenRocket's defaults (0.8 parachute, computed for streamers, ~0.6).
            let cd = el
                .num("cd")
                .unwrap_or(if kind == "parachute" { 0.8 } else { 0.6 });
            RecoveryDevice {
                name: el
                    .child("name")
                    .map(|n| n.text.trim().to_string())
                    .unwrap_or_else(|| kind.clone()),
                kind,
                cd,
                area_m2: area,
                deploy_event: el
                    .child("deployevent")
                    .map(|n| n.text.trim().to_string())
                    .unwrap_or_else(|| "apogee".into()),
                deploy_altitude_agl_m: el.num("deployaltitude"),
                deploy_delay_s: el.num("deploydelay").unwrap_or(0.0),
            }
        })
        .collect();
    let mut notes = Vec::new();
    let drogue = devices
        .iter()
        .find(|d| d.deploy_event == "apogee" && d.cda_m2() > 0.0);
    let main = devices
        .iter()
        .find(|d| d.deploy_event == "altitude" && d.cda_m2() > 0.0);
    let Some(drogue) = drogue else {
        if !devices.is_empty() {
            notes.push(
                "No recovery device deploys at apogee: the reference descent rates are flown."
                    .into(),
            );
        }
        return Recovery {
            devices,
            config: None,
            notes,
        };
    };
    let g = flight::G0;
    let rate = |cda: f64, h_msl: f64| {
        let rho = flight::atmosphere(h_msl, 0.0, 101_325.0).2;
        (2.0 * descent_mass_kg * g / (rho * cda)).sqrt()
    };
    let mut cfg = reference.clone();
    cfg.drogue_descent_mps = rate(
        drogue.cda_m2(),
        site_msl_m + reference.drogue_rate_ref_alt_agl_m,
    );
    // The flight computer needs about a second to call apogee; the file's delay adds to nothing less.
    cfg.drogue_delay_after_apogee_s = reference
        .drogue_delay_after_apogee_s
        .max(drogue.deploy_delay_s);
    notes.push(format!(
        "Drogue: {} (Cd·A {:.2} m²) at apogee, {:.1} m/s at {:.0} m AGL.",
        drogue.name,
        drogue.cda_m2(),
        cfg.drogue_descent_mps,
        reference.drogue_rate_ref_alt_agl_m
    ));
    match main {
        Some(m) => {
            cfg.main_deploy_alt_agl_m = m
                .deploy_altitude_agl_m
                .unwrap_or(reference.main_deploy_alt_agl_m);
            cfg.main_descent_mps = rate(drogue.cda_m2() + m.cda_m2(), site_msl_m);
            notes.push(format!(
                "Main: {} (Cd·A {:.2} m², with the drogue still out) at {:.0} m AGL, {:.1} m/s at the pad.",
                m.name,
                m.cda_m2(),
                cfg.main_deploy_alt_agl_m,
                cfg.main_descent_mps
            ));
        }
        None => {
            cfg.main_descent_mps = cfg.drogue_descent_mps
                * (flight::atmosphere(
                    site_msl_m + reference.drogue_rate_ref_alt_agl_m,
                    0.0,
                    101_325.0,
                )
                .2 / flight::atmosphere(site_msl_m, 0.0, 101_325.0).2)
                    .sqrt();
            notes.push(
                "No main (no device deployed at an altitude): the drogue rides to the ground."
                    .into(),
            );
        }
    }
    Recovery {
        devices,
        config: Some(cfg),
        notes,
    }
}

// ------------------------------------------------------------ stored simulations

/// One stored simulation's numbers (OpenRocket's or ours).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Summary {
    pub apogee_m: f64,
    pub max_velocity_mps: f64,
    pub time_to_apogee_s: f64,
    pub rail_exit_mps: f64,
    pub max_mach: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Comparison {
    pub name: String,
    /// OpenRocket's status: `uptodate`, `outdated`, `cantrun`, ...
    pub status: String,
    pub dry_mass_kg: f64,
    pub propellant_kg: f64,
    pub rod_length_m: f64,
    pub rod_angle_deg: f64,
    pub wind_mps: f64,
    pub site_msl_m: f64,
    pub openrocket: Summary,
    pub station: Summary,
    pub apogee_error_pct: f64,
}

struct Stored {
    name: String,
    status: String,
    rod_length_m: f64,
    rod_angle_deg: f64,
    rod_direction_deg: f64,
    into_wind: bool,
    wind_mps: f64,
    wind_from_deg: f64,
    site_msl_m: f64,
    lat_deg: f64,
    result: Summary,
    t: Vec<f64>,
    thrust: Vec<f64>,
    motor_mass: Vec<f64>,
    mass0: f64,
}

fn num_text(el: &Element, name: &str) -> Option<f64> {
    el.num(name)
}

fn attr_num(el: &Element, name: &str) -> f64 {
    el.attr(name)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(f64::NAN)
}

fn stored(root: &Element) -> Vec<Stored> {
    let Some(sims) = root.child("simulations") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in sims.children.iter().filter(|c| c.name == "simulation") {
        let (Some(c), Some(fd)) = (s.child("conditions"), s.child("flightdata")) else {
            continue;
        };
        let Some(br) = fd.child("databranch") else {
            continue;
        };
        let types: Vec<&str> = br.attr("types").unwrap_or("").split(',').collect();
        let col = |name: &str| types.iter().position(|t| t.trim() == name);
        let (Some(it), Some(ifr), Some(imm), Some(im)) =
            (col("Time"), col("Thrust"), col("Motor mass"), col("Mass"))
        else {
            continue;
        };
        let rows: Vec<Vec<f64>> = br
            .children
            .iter()
            .filter(|d| d.name == "datapoint")
            .map(|d| {
                d.text
                    .split(',')
                    .map(|x| x.trim().parse::<f64>().unwrap_or(f64::NAN))
                    .collect()
            })
            .collect();
        let get = |r: &Vec<f64>, i: usize| r.get(i).copied().unwrap_or(f64::NAN);
        let t: Vec<f64> = rows.iter().map(|r| get(r, it)).collect();
        let f: Vec<f64> = rows.iter().map(|r| get(r, ifr)).collect();
        let mm: Vec<f64> = rows.iter().map(|r| get(r, imm)).collect();
        if t.len() < 3 || t.iter().any(|x| !x.is_finite()) {
            continue;
        }
        // Ignition to the first zero after the burn.
        let end = (1..t.len())
            .find(|&i| f[i] <= 0.0 && t[i] > 0.5)
            .unwrap_or(t.len() - 1);
        let wind_speed = num_text(c, "windaverage")
            .or_else(|| {
                c.children
                    .iter()
                    .find(|w| w.name == "wind" && w.attr("model") == Some("average"))
                    .and_then(|w| w.num("speed"))
            })
            .unwrap_or(0.0);
        out.push(Stored {
            name: s
                .child("name")
                .map(|n| n.text.trim().to_string())
                .unwrap_or_default(),
            status: s.attr("status").unwrap_or("").to_string(),
            rod_length_m: num_text(c, "launchrodlength").unwrap_or(1.0),
            rod_angle_deg: num_text(c, "launchrodangle").unwrap_or(0.0),
            rod_direction_deg: num_text(c, "launchroddirection").unwrap_or(0.0),
            into_wind: c
                .child("launchintowind")
                .is_some_and(|x| x.text.trim() == "true"),
            wind_mps: wind_speed,
            wind_from_deg: num_text(c, "winddirection").unwrap_or(0.0).to_degrees(),
            site_msl_m: num_text(c, "launchaltitude").unwrap_or(0.0),
            lat_deg: num_text(c, "launchlatitude").unwrap_or(0.0),
            result: Summary {
                apogee_m: attr_num(fd, "maxaltitude"),
                max_velocity_mps: attr_num(fd, "maxvelocity"),
                time_to_apogee_s: attr_num(fd, "timetoapogee"),
                rail_exit_mps: attr_num(fd, "launchrodvelocity"),
                max_mach: attr_num(fd, "maxmach"),
            },
            t: t[..=end].to_vec(),
            thrust: f[..=end].iter().map(|x| x.max(0.0)).collect(),
            motor_mass: mm[..=end].to_vec(),
            mass0: rows.first().map(|r| get(r, im)).unwrap_or(f64::NAN),
        });
    }
    out
}

/// The first stored simulation's launch altitude (the design's site), if any.
pub fn design_site_msl_m(root: &Element) -> Option<f64> {
    stored(root).first().map(|s| s.site_msl_m)
}

/// Every stored simulation of the file flown by the station's model with that
/// simulation's own rail, site, uniform wind, masses and thrust curve (no rail
/// friction and no exhaust base-drag relief, as OpenRocket flies it). `base`
/// carries the vehicle geometry and aero.
pub fn compare(root: &Element, base: &Config) -> Vec<Comparison> {
    let mut rows = Vec::new();
    for s in stored(root) {
        let prop = s.motor_mass.first().copied().unwrap_or(0.0);
        let dry = s.mass0 - prop;
        if !(dry.is_finite() && dry > 0.1 && prop.is_finite() && prop >= 0.0)
            || !s.result.apogee_m.is_finite()
            || s.thrust.iter().all(|f| *f <= 0.0)
        {
            continue;
        }
        let mut cfg = base.clone();
        cfg.vehicle.dry_mass_kg = dry;
        cfg.motor.residual_fraction = 0.0;
        cfg.motor.oscillation_amplitude = 0.0;
        cfg.launch.rail_length_m = s.rod_length_m;
        cfg.launch.tilt_deg = s.rod_angle_deg;
        cfg.launch.rail_friction = 0.0;
        cfg.launch.azimuth_deg = if s.into_wind {
            s.wind_from_deg
        } else {
            s.rod_direction_deg
        };
        let env = Environment {
            site_msl_m: s.site_msl_m,
            site_lat_deg: s.lat_deg,
            temp_offset_k: 0.0,
            p_sl_pa: 101_325.0,
            wind: WindProfile::power_law(s.wind_mps, s.wind_from_deg, 0.0, 1.0),
            gusts: None,
        };
        let motor = Motor::new(s.t.clone(), s.thrust.clone(), prop, 0.0, 0.0, 0.0);
        let r = flight::fly(&cfg, &env, &motor, 0.002);
        let ours = Summary {
            apogee_m: r.apogee_m,
            max_velocity_mps: r.max_speed_mps,
            time_to_apogee_s: r.apogee_s,
            rail_exit_mps: r.rail_exit_mps,
            max_mach: r.max_mach,
        };
        rows.push(Comparison {
            apogee_error_pct: 100.0 * (ours.apogee_m - s.result.apogee_m) / s.result.apogee_m,
            name: s.name,
            status: s.status,
            dry_mass_kg: dry,
            propellant_kg: prop,
            rod_length_m: s.rod_length_m,
            rod_angle_deg: s.rod_angle_deg,
            wind_mps: s.wind_mps,
            site_msl_m: s.site_msl_m,
            openrocket: s.result,
            station: ours,
        });
    }
    rows
}
