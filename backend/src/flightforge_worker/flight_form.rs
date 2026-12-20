//! "New flight" in FlightForge from the station (docs/flightforge-worker.md,
//! "New flight"): the options of FlightForge's own New flight, in its words,
//! filled from the station (the planner's vehicle and rail, the refined
//! values, the launch weather or the station's weather now), checked here and
//! sent through `flight.submit` or `targets.solve`.
//!
//! `GET /api/flightforge/flight_form?run_id=` describes the form (fields with
//! labels, units, limits, values and where each value comes from; choices with
//! the reason when one is off), so the app draws it without knowing a value.
//! Simulation only: nothing here changes a fill target, a setting or a command.
use crate::launch_weather::open_meteo::{Conditions, Place, Source, Value as Cv};
use crate::state::AppState;
use flight_predictor::geo::{Origin, distance_bearing, round};
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// A number field: id (FlightForge's name), label, unit, [min, max].
pub(crate) type Field = (&'static str, &'static str, &'static str, [f64; 2]);

/// The Vehicle card (FlightForge's `vehicle`), in its New flight's words.
pub(crate) const VEHICLE: &[Field] = &[
    ("dry_mass_kg", "Dry mass", "kg", [0.5, 500.0]),
    ("diameter_m", "Diameter", "m", [0.02, 1.0]),
    ("cd", "Cd", "", [0.05, 3.0]),
    ("cd_scale", "Drag scale", "", [0.2, 5.0]),
    ("drogue_descent_m_s", "Under drogue", "m/s", [1.0, 100.0]),
    ("main_descent_m_s", "Under main", "m/s", [1.0, 50.0]),
    (
        "main_deploy_agl_m",
        "Main opens at",
        "m above the pad",
        [0.0, 5000.0],
    ),
    ("drogue_delay_s", "Drogue delay", "s", [0.0, 30.0]),
];
/// The Launch card's rail (FlightForge's `rail`).
pub(crate) const RAIL: &[Field] = &[
    ("length_m", "Rail", "m", [0.1, 30.0]),
    ("angle_deg", "Rail tilt", "°", [0.0, 45.0]),
    ("azimuth_deg", "Azimuth", "°", [0.0, 359.9]),
];
/// The Launch card's weather (FlightForge's `conditions`, its limits).
pub(crate) const WEATHER: &[Field] = &[
    ("altitude_m", "Ground", "m", [-500.0, 9000.0]),
    ("wind_m_s", "Wind", "m/s", [0.0, 120.0]),
    ("wind_from_deg", "Wind from", "°", [0.0, 360.0]),
    ("temperature_c", "Air", "°C", [-90.0, 60.0]),
    ("pressure_psia", "Pad", "psia", [1.0, 16.0]),
];
/// The target's limits (m) and the solve's choices.
const TARGET_M: [f64; 2] = [100.0, 30_000.0];
const TOLERANCE_M: [f64; 2] = [1.0, 1_000.0];
const PA_PER_PSI: f64 = 6_894.757;

/// What the app sends (`POST /api/flightforge/flights`). Every option may be
/// left out: the form's values then fly.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Request {
    pub run_id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `motor_package` (burnt in flight) or `saved_run` (the run's pad curve).
    #[serde(default)]
    pub thrust_from: Option<String>,
    /// `fly` (this fill) or `target` (reach a target apogee).
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub target_apogee_m: Option<f64>,
    #[serde(default)]
    pub tolerance_m: Option<f64>,
    /// `fill`, `nitrogen` or `both`.
    #[serde(default)]
    pub solve_for: Option<String>,
    /// `rocket` (the planner's vehicle) or `refined` (the kept refined values).
    #[serde(default)]
    pub refined_vehicle: Option<String>,
    #[serde(default)]
    pub vehicle: Map<String, Value>,
    #[serde(default)]
    pub rail: Map<String, Value>,
    /// `launch_weather`, `station` or `standard`.
    #[serde(default)]
    pub weather: Option<String>,
    /// Typed weather values (they win over the source's).
    #[serde(default)]
    pub typed: Map<String, Value>,
    #[serde(default)]
    pub nozzle_flow: Option<String>,
}

/// The checked request: what goes to FlightForge.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Checked {
    pub coupled: bool,
    pub goal: Goal,
    pub vehicle: Value,
    pub rail: Value,
    pub conditions: Option<Value>,
    pub wind_profile: Vec<Value>,
    pub weather: String,
    pub weather_label: String,
    pub nozzle_flow: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Goal {
    Fly,
    Target {
        apogee_m: f64,
        tolerance_m: Option<f64>,
        vary: String,
    },
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

/// Checks typed numbers against their fields: unknown names and values out of
/// range are refused with the field's label.
pub(crate) fn checked_numbers(
    typed: &Map<String, Value>,
    fields: &[Field],
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for (k, v) in typed {
        if v.is_null() {
            continue;
        }
        let Some((_, label, unit, [lo, hi])) = fields.iter().find(|f| f.0 == k) else {
            return Err(format!("{k} is not an option here."));
        };
        let Some(x) = num(v).filter(|x| *x >= *lo && *x <= *hi) else {
            return Err(format!("{label} must be {lo} to {hi} {unit}.").replace("  ", " "));
        };
        out.insert(k.clone(), json!(x));
    }
    Ok(out)
}

/// The planner's vehicle and rail, FlightForge's names, each with its source.
pub(crate) struct Craft {
    pub vehicle: Map<String, Value>,
    pub rail: Map<String, Value>,
}

pub(crate) fn craft_of(state: &AppState) -> Result<Craft, String> {
    let p = crate::apogee_planner::compute::prepare_without_motor(state).map_err(|(_, why)| why)?;
    let cfg = &p.input.cfg;
    let r = &cfg.recovery;
    let mut vehicle = Map::new();
    for (k, v) in [
        ("dry_mass_kg", cfg.vehicle.dry_mass_kg),
        ("diameter_m", cfg.vehicle.diameter_m),
        ("cd_scale", cfg.aero.cd_scale),
        ("drogue_descent_m_s", r.drogue_descent_mps),
        ("main_descent_m_s", r.main_descent_mps),
        ("main_deploy_agl_m", r.main_deploy_alt_agl_m),
        ("drogue_delay_s", r.drogue_delay_after_apogee_s),
    ] {
        vehicle.insert(k.into(), json!(v));
    }
    let mut rail = Map::new();
    rail.insert("length_m".into(), json!(cfg.launch.rail_length_m));
    rail.insert("angle_deg".into(), json!(cfg.launch.tilt_deg));
    rail.insert("azimuth_deg".into(), json!(cfg.launch.azimuth_deg));
    Ok(Craft { vehicle, rail })
}

/// Clamps a value into its field's range (the planner may hold one outside
/// FlightForge's limits).
fn within(fields: &[Field], m: &mut Map<String, Value>) {
    for (k, v) in m.iter_mut() {
        if let (Some((_, _, _, [lo, hi])), Some(x)) = (fields.iter().find(|f| f.0 == k), num(v)) {
            *v = json!(x.clamp(*lo, *hi));
        }
    }
}

fn utc(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

fn value(v: f64, source: Source, time: &str, from: Option<&str>) -> Cv {
    Cv {
        value: v,
        source,
        from: from.map(str::to_owned),
        time: time.to_owned(),
        fetched: None,
    }
}

/// FlightForge's `conditions` without the station's additions (humidity, gusts).
fn for_flightforge(mut c: Conditions) -> Value {
    c.relative_humidity_pct = None;
    c.wind_gust_m_s = None;
    serde_json::to_value(c).unwrap_or(Value::Null)
}

/// The weather a source gives: (conditions, wind profile, label), or why not.
pub(crate) fn weather_of(
    state: &AppState,
    source: &str,
    now: i64,
) -> Result<(Option<Conditions>, Vec<Value>, String), String> {
    match source {
        "standard" => Ok((
            None,
            Vec::new(),
            "Standard air at the pad, no wind (FlightForge's own)".into(),
        )),
        "launch_weather" => {
            let w = crate::launch_weather::current(state).ok_or(
                "No launch weather is set: choose a date, time and place on the Launch weather card.",
            )?;
            let profile = w
                .wind_profile
                .iter()
                .map(|l| json!({"altitude_agl_m": l.height_agl_m, "speed_m_s": l.speed_m_s, "from_deg": l.from_deg}))
                .collect();
            Ok((Some(w.conditions.clone()), profile, w.label(now)))
        }
        "station" => {
            let r =
                crate::sim_weather::resolve(state, &crate::sim_weather::FlightExtras::default());
            let s = &r.snapshot;
            let t = utc(if s.fetched_ms > 0 { s.fetched_ms } else { now });
            let from = Some(s.provider.as_str());
            let c = Conditions {
                place: Some(Place {
                    latitude: s.site.lat_deg,
                    longitude: s.site.lon_deg,
                    name: None,
                    source: Source::LaunchSite,
                    from: None,
                    accuracy_m: None,
                    time: utc(now),
                    fetched: None,
                }),
                altitude_m: Some(value(s.site.alt_msl_m, Source::LaunchSite, &utc(now), None)),
                pressure_psia: s.surface_pressure_pa.map(|pa| {
                    value(
                        round(pa / PA_PER_PSI, 3),
                        Source::Station,
                        &t,
                        s.pressure_source.as_deref().or(from),
                    )
                }),
                temperature_c: Some(value(s.surface_temp_c, Source::Station, &t, from)),
                wind_m_s: Some(value(s.wind_mps, Source::Station, &t, from)),
                wind_from_deg: Some(value(s.wind_from_deg, Source::Station, &t, from)),
                relative_humidity_pct: None,
                wind_gust_m_s: None,
            };
            let profile = s
                .levels
                .iter()
                .map(|l| json!({"altitude_agl_m": l.h_agl_m, "speed_m_s": l.speed_mps, "from_deg": l.from_deg}))
                .collect();
            Ok((
                Some(c),
                profile,
                format!("The station's weather now ({})", s.provider),
            ))
        }
        other => Err(format!("{other} is not a weather source.")),
    }
}

/// Puts typed values over the source's. A typed wind drops the wind profile
/// (as in FlightForge's own New flight).
pub(crate) fn with_typed(
    c: Option<Conditions>,
    profile: Vec<Value>,
    typed: &Map<String, Value>,
    now: i64,
) -> (Option<Conditions>, Vec<Value>, Vec<String>) {
    if typed.is_empty() {
        return (c, profile, Vec::new());
    }
    let mut c = c.unwrap_or_default();
    let t = utc(now);
    let mut notes = Vec::new();
    for (k, v) in typed {
        let Some(x) = num(v) else { continue };
        let slot = match k.as_str() {
            "altitude_m" => &mut c.altitude_m,
            "wind_m_s" => &mut c.wind_m_s,
            "wind_from_deg" => &mut c.wind_from_deg,
            "temperature_c" => &mut c.temperature_c,
            "pressure_psia" => &mut c.pressure_psia,
            _ => continue,
        };
        *slot = Some(value(x, Source::Typed, &t, None));
    }
    let wind_typed = typed.contains_key("wind_m_s") || typed.contains_key("wind_from_deg");
    let profile = if wind_typed && !profile.is_empty() {
        notes.push("A typed wind flies at every height: the wind profile is not sent.".into());
        Vec::new()
    } else {
        profile
    };
    (Some(c), profile, notes)
}

/// The default weather source: the launch weather when one is set, else the station's.
pub(crate) fn default_weather(state: &AppState) -> &'static str {
    if crate::launch_weather::current(state).is_some() {
        "launch_weather"
    } else {
        "station"
    }
}

/// Checks a request against the run, the worker and the station's values.
pub(crate) fn check(
    state: &AppState,
    req: &Request,
    can_couple: Result<(), String>,
    craft: Craft,
    targets: Result<(), String>,
    vary_more: Result<(), String>,
    now: i64,
) -> Result<Checked, String> {
    let coupled = match req.thrust_from.as_deref() {
        None => can_couple.is_ok(),
        Some("motor_package") => {
            can_couple.clone()?;
            true
        }
        Some("saved_run") => false,
        Some(other) => return Err(format!("{other} is not a thrust source.")),
    };
    let goal = match req.goal.as_deref().unwrap_or("fly") {
        "fly" => Goal::Fly,
        "target" => {
            if !coupled {
                return Err("Reaching a target apogee burns the motor package: choose Thrust from Motor package.".into());
            }
            targets?;
            let apogee_m = req
                .target_apogee_m
                .filter(|x| x.is_finite() && *x >= TARGET_M[0] && *x <= TARGET_M[1])
                .ok_or(format!(
                    "Target apogee must be {} to {} m.",
                    TARGET_M[0], TARGET_M[1]
                ))?;
            if req
                .tolerance_m
                .is_some_and(|t| !(t.is_finite() && t >= TOLERANCE_M[0] && t <= TOLERANCE_M[1]))
            {
                return Err(format!(
                    "Tolerance must be {} to {} m.",
                    TOLERANCE_M[0], TOLERANCE_M[1]
                ));
            }
            let vary = req.solve_for.clone().unwrap_or_else(|| "fill".into());
            match vary.as_str() {
                "fill" => {}
                "nitrogen" | "both" => vary_more?,
                other => return Err(format!("{other} is not something to solve for.")),
            }
            Goal::Target {
                apogee_m,
                tolerance_m: req.tolerance_m,
                vary,
            }
        }
        other => return Err(format!("{other} is not a goal.")),
    };
    let Craft {
        mut vehicle,
        mut rail,
    } = craft;
    within(VEHICLE, &mut vehicle);
    within(RAIL, &mut rail);
    match req.refined_vehicle.as_deref().unwrap_or("rocket") {
        "rocket" => {}
        "refined" => {
            let r = super::refine::refined_values(state).ok_or(
                "No refined values are kept: refine a flight on the Refine page and keep its values.",
            )?;
            if let Some(v) = r.cd_scale {
                vehicle.insert("cd_scale".into(), json!(v));
            }
            if let Some(v) = r.dry_mass_kg {
                vehicle.insert("dry_mass_kg".into(), json!(v));
            }
        }
        other => return Err(format!("{other} is not a vehicle.")),
    }
    vehicle.extend(checked_numbers(&req.vehicle, VEHICLE)?);
    rail.extend(checked_numbers(&req.rail, RAIL)?);
    let typed = checked_numbers(&req.typed, WEATHER)?;
    let weather = req
        .weather
        .clone()
        .unwrap_or_else(|| default_weather(state).to_owned());
    let (c, profile, label) = weather_of(state, &weather, now)?;
    let (c, wind_profile, notes) = with_typed(c, profile, &typed, now);
    let nozzle_flow = match req.nozzle_flow.as_deref() {
        None => None,
        Some(n @ ("attached" | "separated")) if coupled => Some(n.to_owned()),
        Some("attached" | "separated") => None,
        Some(_) => return Err("Nozzle flow is attached or separated.".into()),
    };
    Ok(Checked {
        coupled,
        goal,
        vehicle: Value::Object(vehicle),
        rail: Value::Object(rail),
        conditions: c.map(for_flightforge),
        wind_profile,
        weather,
        weather_label: label,
        nozzle_flow,
        notes,
    })
}

/// What the record keeps of the request, for its Inputs card.
pub(crate) fn request_doc(c: &Checked, req: &Request) -> Value {
    json!({
        "thrust_from": if c.coupled { "motor_package" } else { "saved_run" },
        "goal": match &c.goal { Goal::Fly => json!({"kind": "fly"}),
            Goal::Target { apogee_m, tolerance_m, vary } => json!({"kind": "target", "target_apogee_m": apogee_m, "tolerance_m": tolerance_m, "solve_for": vary}) },
        "refined_vehicle": req.refined_vehicle.as_deref().unwrap_or("rocket"),
        "vehicle": c.vehicle, "rail": c.rail, "weather": c.weather, "weather_label": c.weather_label,
        "conditions": c.conditions, "wind_profile_levels": c.wind_profile.len(),
        "nozzle_flow": c.nozzle_flow, "notes": c.notes,
    })
}

/// The flight's landing: its predicted point east/north of the pad as a
/// position, with the distance and bearing from the pad.
pub(crate) fn landing_of(flight: &Value) -> Value {
    let pad = &flight["pad"];
    let p = &flight["landing"]["predicted"];
    let (Some(lat), Some(lon), Some(e), Some(n)) = (
        num(&pad["lat"]),
        num(&pad["lon"]),
        num(&p["east_m"]),
        num(&p["north_m"]),
    ) else {
        return Value::Null;
    };
    let o = Origin {
        lat_deg: lat,
        lon_deg: lon,
        alt_msl_m: num(&pad["altitude_m"]).unwrap_or(0.0),
    };
    let (llat, llon) = o.lat_lon(e, n);
    let (d, b) = distance_bearing(lat, lon, llat, llon);
    json!({"lat_deg": round(llat, 7), "lon_deg": round(llon, 7), "east_m": round(e, 1), "north_m": round(n, 1),
        "distance_m": round(d, 0), "bearing_deg": round(b, 1), "pad": {"lat_deg": lat, "lon_deg": lon}})
}

/// The flight's ground track as positions (at most `points`), for the map.
pub(crate) fn ground_track(flight: &Value, points: usize) -> Vec<[f64; 2]> {
    let t = &flight["track"];
    let col = |k: &str| t[k].as_array().cloned().unwrap_or_default();
    let (lat, lon) = (col("lat_deg"), col("lon_deg"));
    let pairs: Vec<[f64; 2]> = if !lat.is_empty() && lat.len() == lon.len() {
        lat.iter()
            .zip(&lon)
            .filter_map(|(a, b)| Some([num(a)?, num(b)?]))
            .collect()
    } else {
        let pad = &flight["pad"];
        let (Some(la), Some(lo)) = (num(&pad["lat"]), num(&pad["lon"])) else {
            return Vec::new();
        };
        let o = Origin {
            lat_deg: la,
            lon_deg: lo,
            alt_msl_m: 0.0,
        };
        col("east_m")
            .iter()
            .zip(&col("north_m"))
            .filter_map(|(e, n)| {
                let (a, b) = o.lat_lon(num(e)?, num(n)?);
                Some([a, b])
            })
            .collect()
    };
    let step = pairs.len().div_ceil(points.max(1)).max(1);
    let mut out: Vec<[f64; 2]> = pairs.iter().step_by(step).copied().collect();
    if let Some(last) = pairs.last()
        && out.last() != Some(last)
    {
        out.push(*last);
    }
    out.iter()
        .map(|p| [round(p[0], 7), round(p[1], 7)])
        .collect()
}

/// A choice: id, label, and the reason when it is off.
fn choice(id: &str, label: &str, off: Option<String>) -> Value {
    json!({"id": id, "label": label, "available": off.is_none(), "reason": off})
}

fn fields(fields: &[Field], values: &Map<String, Value>, source: &Map<String, Value>) -> Value {
    Value::Array(
        fields
            .iter()
            .map(|(id, label, unit, [lo, hi])| {
                json!({"id": id, "label": label, "unit": unit, "min": lo, "max": hi,
                    "value": values.get(*id).cloned().unwrap_or(Value::Null),
                    "source": source.get(*id).cloned().unwrap_or(Value::Null)})
            })
            .collect(),
    )
}

/// What the form's availability rests on (from the worker and the run).
pub(crate) struct Offer {
    pub run: Value,
    pub can_couple: Result<(), String>,
    pub targets: Result<(), String>,
    pub vary_more: Result<(), String>,
}

/// `GET /api/flightforge/flight_form`: the New flight form for a run, in
/// FlightForge's structure (Thrust from, Goal, Rocket and Motor, Target
/// apogee, Vehicle, Launch), every value with its source.
pub(crate) fn describe(state: &AppState, offer: Offer, now: i64) -> Value {
    let Offer {
        run,
        can_couple,
        targets,
        vary_more,
    } = offer;
    let craft = craft_of(state);
    let refined = super::refine::refined_values(state);
    let (mut vehicle, mut rail, craft_error) = match craft {
        Ok(c) => (c.vehicle, c.rail, None),
        Err(e) => (Map::new(), Map::new(), Some(e)),
    };
    within(VEHICLE, &mut vehicle);
    within(RAIL, &mut rail);
    let planner = |m: &Map<String, Value>| -> Map<String, Value> {
        m.keys()
            .map(|k| (k.clone(), json!("The apogee planner's vehicle")))
            .collect()
    };
    let (vsrc, rsrc) = (planner(&vehicle), planner(&rail));
    let mut refined_vehicle = vehicle.clone();
    let mut refined_src = vsrc.clone();
    if let Some(r) = &refined {
        for (k, v) in [("cd_scale", r.cd_scale), ("dry_mass_kg", r.dry_mass_kg)] {
            if let Some(v) = v {
                refined_vehicle.insert(k.into(), json!(v));
                refined_src.insert(k.into(), json!(format!("Refined ({})", r.method)));
            }
        }
    }
    let weather_default = default_weather(state);
    let weather: Vec<Value> = [
        ("launch_weather", "Launch weather"),
        ("station", "The station's weather now"),
        ("standard", "Standard air"),
    ]
    .iter()
    .map(|(id, label)| match weather_of(state, id, now) {
        Ok((c, profile, text)) => {
            let mut v = choice(id, label, None);
            let c = c.unwrap_or_default();
            let mut values = Map::new();
            let mut src = Map::new();
            for (k, x) in [
                ("altitude_m", &c.altitude_m),
                ("wind_m_s", &c.wind_m_s),
                ("wind_from_deg", &c.wind_from_deg),
                ("temperature_c", &c.temperature_c),
                ("pressure_psia", &c.pressure_psia),
            ] {
                if let Some(x) = x {
                    values.insert(k.into(), json!(x.value));
                    src.insert(k.into(), serde_json::to_value(x.source).unwrap_or_default());
                }
            }
            v["label_detail"] = json!(text);
            v["place"] = c
                .place
                .as_ref()
                .map(|p| json!({"lat_deg": p.latitude, "lon_deg": p.longitude, "name": p.name}))
                .unwrap_or(Value::Null);
            v["fields"] = fields(WEATHER, &values, &src);
            v["wind_profile_levels"] = json!(profile.len());
            v
        }
        Err(why) => choice(id, label, Some(why)),
    })
    .collect();
    let package = super::coupled::package_of(&run);
    json!({
        "format": "gs26.flightforge_flight_form", "label": "SIMULATION",
        "run": {"id": run["id"], "name": run["name"], "motor": package.as_ref().map(|p| p.0.clone()), "inputs": package.map(|p| p.1)},
        "error": craft_error,
        "thrust_from": {"label": "Thrust from", "default": if can_couple.is_ok() { "motor_package" } else { "saved_run" },
            "choices": [choice("motor_package", "Motor package", can_couple.clone().err()), choice("saved_run", "Saved run", None)]},
        "goal": {"label": "Goal", "default": "fly",
            "choices": [choice("fly", "Fly this fill", None), choice("target", "Reach a target apogee",
                can_couple.clone().err().or(targets.clone().err()))]},
        "target": {"label": "Target apogee",
            "fields": [{"id": "target_apogee_m", "label": "Target apogee", "unit": "m", "min": TARGET_M[0], "max": TARGET_M[1], "value": 3048.0, "source": "10,000 ft above the pad"},
                {"id": "tolerance_m", "label": "Tolerance", "unit": "m", "min": TOLERANCE_M[0], "max": TOLERANCE_M[1], "value": null, "source": "1 %, at least 10"}],
            "solve_for": {"label": "Solve for", "default": "fill", "choices": [choice("fill", "N2O fill", None),
                choice("nitrogen", "Nitrogen", vary_more.clone().err()), choice("both", "Both", vary_more.err())]}},
        "vehicle": {"label": "Vehicle",
            "refined": {"label": "Refined vehicle", "default": "rocket", "choices": [choice("rocket", "The rocket's", None),
                choice("refined", "Refined", refined.is_none().then(|| "No refined values are kept: refine a flight on the Refine page and keep its values.".to_owned()))]},
            "fields": fields(VEHICLE, &vehicle, &vsrc), "refined_fields": fields(VEHICLE, &refined_vehicle, &refined_src),
            "blank": "Blank: FlightForge's own value (its warnings say which)."},
        "launch": {"label": "Launch", "rail": fields(RAIL, &rail, &rsrc),
            "weather": {"label": "Weather", "default": weather_default, "choices": weather},
            "typed_rule": "A typed value wins over the source's; a typed wind flies at every height."},
        "nozzle_flow": {"label": "Nozzle flow", "default": "attached", "choices": [choice("attached", "Attached", can_couple.clone().err()),
            choice("separated", "Separated", can_couple.err())]},
        "advisory": "Simulation only: nothing here changes a fill target, a setting or a command.",
    })
}

#[cfg(test)]
#[path = "flight_form_tests.rs"]
mod tests;
