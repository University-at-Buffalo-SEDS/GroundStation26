//! Mission Live's trajectory: the flight's position track, its events and
//! the predictor's path, delayed with the programme
//! (docs/backend/program-trajectory.md).
//!
//! The capture loop (`observe`, every programme sample) records one launch
//! cycle: the rocket's live fixes (time-stamped at the fix, so a repeated fix
//! is one point), each separated stage's own fixes when its stage names a
//! `position_sender`, and the events the station observed (liftoff, apogee,
//! each recovery device of the vehicle geometry, stage separations, landing).
//! `program_state` hands the page what it has not seen yet up to the
//! programme's delayed time (`trajectory_after` cursor), so a poll carries a
//! few points, not the whole flight.
use super::*;
use crate::types::FlightState;
use std::collections::VecDeque;

/// Height above the pad from which the page treats the rocket as off the
/// ground while the station still says Launch.
pub(in crate::media) const LIFTOFF_ALTITUDE_M: f64 = 30.0;
const MAX_POINTS: usize = 20_000;
const MAX_PREDICTIONS: usize = 64;
/// A fix older than this is not the rocket's position now.
const FIX_FRESH_MS: u64 = 3_000;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(in crate::media) struct Point {
    #[serde(skip)]
    seq: u64,
    pub(in crate::media) t_ms: u64,
    pub(in crate::media) lat: f64,
    pub(in crate::media) lon: f64,
    pub(in crate::media) alt_m: Option<f64>,
    /// The stage whose track this point is on: the primary (last) stage
    /// until a stage separates and reports its own position.
    pub(in crate::media) track: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(in crate::media) struct Event {
    pub(in crate::media) id: String,
    pub(in crate::media) kind: String,
    pub(in crate::media) label: String,
    pub(in crate::media) stage_id: String,
    pub(in crate::media) t_ms: u64,
    pub(in crate::media) lat: Option<f64>,
    pub(in crate::media) lon: Option<f64>,
    pub(in crate::media) alt_m: Option<f64>,
}

/// One launch cycle's record.
#[derive(Default)]
pub(in crate::media) struct Store {
    /// Increments at each liftoff; a page holding another cycle starts over.
    cycle: u64,
    active: bool,
    /// When this cycle began (its predictions are those made since).
    started_ms: u64,
    next_seq: u64,
    points: VecDeque<Point>,
    events: Vec<Event>,
    /// (computed_ms, PredictedPath) newest last.
    predictions: VecDeque<(u64, serde_json::Value)>,
}

/// The station's trajectory configuration: stages (presentation
/// `vehicle.stages`), recovery events (the vehicle geometry's `recovery[]`).
#[derive(Clone, Debug, Serialize)]
pub(in crate::media) struct Config {
    liftoff_altitude_m: f64,
    stages: Vec<StageConfig>,
    events: Vec<EventConfig>,
}

#[derive(Clone, Debug, Serialize)]
struct StageConfig {
    id: String,
    label: String,
    /// Whether the stage separates (it has a separation binding).
    separates: bool,
    /// Whether it reports its own position after separating.
    tracked: bool,
}

#[derive(Clone, Debug, Serialize)]
struct EventConfig {
    id: String,
    kind: String,
    label: String,
    stage_id: String,
    /// What a prediction knows of it: deploy height above the pad for an
    /// altitude deployment, else null.
    deploy_altitude_m: Option<f64>,
}

fn rank(phase: FlightState) -> u8 {
    if phase == FlightState::InFlight {
        FlightState::Launch as u8
    } else {
        phase as u8
    }
}

fn in_cycle(phase: FlightState) -> bool {
    phase == FlightState::InFlight
        || (FlightState::Launch as u8..=FlightState::Recovery as u8).contains(&(phase as u8))
}

fn stages(presentation: &Presentation) -> Vec<&Stage> {
    presentation.vehicle.stages.iter().collect()
}

fn primary_stage(presentation: &Presentation) -> String {
    stages(presentation)
        .last()
        .map(|s| s.id.clone())
        .unwrap_or_else(|| "stage-1".into())
}

pub(in crate::media) fn config(app: &AppState, presentation: &Presentation) -> Config {
    let mut stage_list: Vec<StageConfig> = stages(presentation)
        .into_iter()
        .map(|s| StageConfig {
            id: s.id.clone(),
            label: s.label.clone(),
            separates: s.separation.is_some(),
            tracked: s.position_sender.is_some(),
        })
        .collect();
    if stage_list.is_empty() {
        stage_list.push(StageConfig {
            id: "stage-1".into(),
            label: "Single stage".into(),
            separates: false,
            tracked: false,
        });
    }
    let primary = stage_list.last().map(|s| s.id.clone()).unwrap_or_default();
    let geometry = crate::vehicle_geometry::current(app);
    let mut events = Vec::new();
    for (i, device) in geometry.recovery.iter().enumerate() {
        let kind = if device.role == "drogue" {
            "drogue"
        } else {
            "main"
        };
        // One entry per role: the FC reports one drogue and one main deployment.
        if events.iter().any(|e: &EventConfig| e.kind == kind) {
            continue;
        }
        events.push(EventConfig {
            id: format!("recovery-{i}"),
            kind: kind.into(),
            label: if device.name.trim().is_empty() {
                kind.into()
            } else {
                device.name.clone()
            },
            stage_id: primary.clone(),
            deploy_altitude_m: (device.deploy_event == "altitude")
                .then_some(device.deploy_altitude_m)
                .flatten(),
        });
    }
    Config {
        liftoff_altitude_m: LIFTOFF_ALTITUDE_M,
        stages: stage_list,
        events,
    }
}

fn binding_value(app: &AppState, binding: &Binding, now: u64) -> Option<f64> {
    let rows = app.recent_telemetry_cache.lock().unwrap();
    rows.iter()
        .rev()
        .find(|r| {
            r.data_type == binding.data_type
                && binding.sender_id.as_ref().is_none_or(|s| s == &r.sender_id)
        })
        .filter(|r| {
            u64::try_from(r.timestamp_ms)
                .ok()
                .and_then(|at| now.checked_sub(at))
                .is_some_and(|age| age < 5000)
        })
        .and_then(|r| r.values.get(binding.index).copied().flatten())
        .map(|v| f64::from(v * binding.scale + binding.offset))
        .filter(|v| v.is_finite())
}

/// A stage's own position rows: the station's one list of rocket GPS types
/// (`live_prediction::ROCKET_GPS_TYPES`, latitude, longitude and altitude first).
fn is_rocket_gps(data_type: &str) -> bool {
    crate::live_prediction::ROCKET_GPS_TYPES.contains(&data_type)
}

/// The newest rocket GPS fix from `sender` (lat, lon, alt) and its time.
fn sender_fix(app: &AppState, sender: &str, now: u64) -> Option<(u64, f64, f64, Option<f64>)> {
    let rows = app.recent_telemetry_cache.lock().unwrap();
    let row = rows
        .iter()
        .rev()
        .find(|r| is_rocket_gps(&r.data_type) && r.sender_id == sender)?;
    let at = u64::try_from(row.timestamp_ms).ok()?;
    if now.checked_sub(at)? > FIX_FRESH_MS {
        return None;
    }
    let v = |i: usize| row.values.get(i).copied().flatten().map(f64::from);
    let (lat, lon) = (v(0)?, v(1)?);
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then_some((
        at,
        lat,
        lon,
        v(2).filter(|a| a.is_finite()),
    ))
}

impl Store {
    fn latest(&self, track: &str) -> Option<&Point> {
        self.points.iter().rev().find(|p| p.track == track)
    }

    /// Adds a fix in time order; a repeated or older-than-its-track fix is
    /// dropped only when the same instant is already there.
    fn push(&mut self, t_ms: u64, lat: f64, lon: f64, alt_m: Option<f64>, track: &str) -> bool {
        if self
            .points
            .iter()
            .rev()
            .take(64)
            .any(|p| p.track == track && p.t_ms == t_ms)
        {
            return false;
        }
        // A rocket on the ground keeps sending the same place: no point for
        // standing still under 1 m within 5 s.
        if let Some(last) = self.latest(track)
            && t_ms > last.t_ms
            && t_ms - last.t_ms < 5_000
            && (last.lat - lat).abs() < 1e-5
            && (last.lon - lon).abs() < 1e-5
            && match (last.alt_m, alt_m) {
                (Some(a), Some(b)) => (a - b).abs() < 1.0,
                (None, None) => true,
                _ => false,
            }
        {
            return false;
        }
        self.next_seq += 1;
        self.points.push_back(Point {
            seq: self.next_seq,
            t_ms,
            lat,
            lon,
            alt_m,
            track: track.into(),
        });
        while self.points.len() > MAX_POINTS {
            self.points.pop_front();
        }
        true
    }

    fn seen(&self, id: &str) -> bool {
        self.events.iter().any(|e| e.id == id)
    }

    fn event(
        &mut self,
        id: String,
        kind: &str,
        label: String,
        stage_id: String,
        t_ms: u64,
        at: Option<&Point>,
    ) {
        if self.seen(&id) {
            return;
        }
        self.events.push(Event {
            id,
            kind: kind.into(),
            label,
            stage_id,
            t_ms,
            lat: at.map(|p| p.lat),
            lon: at.map(|p| p.lon),
            alt_m: at.and_then(|p| p.alt_m),
        });
    }

    /// Keeps a predictor path (`PredictedPath`) by the time it was computed.
    fn predicted(&mut self, computed_ms: u64, path: serde_json::Value) {
        if self
            .predictions
            .back()
            .is_some_and(|(at, _)| *at >= computed_ms)
        {
            return;
        }
        self.predictions.push_back((computed_ms, path));
        while self.predictions.len() > MAX_PREDICTIONS {
            self.predictions.pop_front();
        }
    }
}

/// The live predictor's in-flight prediction (`live_prediction`, the status's
/// `in_flight`: `{created_ms, prediction: {path: [{t_ms, lat_deg, lon_deg,
/// alt_msl_m, phase}], events: [{kind, t_ms, lat_deg, lon_deg, alt_msl_m}],
/// landing}}`, its path starting at the rocket's state) adapted to
/// `PredictedPath {points:[{t_ms,lat,lon,alt_m}], events:[{kind,t_ms,lat,lon,alt_m}]}`
/// (an optional `stage_id` is kept). Points out of time order or without a
/// position are dropped; the landing joins the events once. Returns
/// (created_ms, path).
pub(in crate::media) fn adapt_prediction(
    view: &serde_json::Value,
) -> Option<(u64, serde_json::Value)> {
    let source = &view["prediction"];
    let number = |v: &serde_json::Value| v.as_f64().filter(|x| x.is_finite());
    let point = |p: &serde_json::Value| -> Option<serde_json::Value> {
        let t = p["t_ms"].as_u64()?;
        let (lat, lon) = (number(&p["lat_deg"])?, number(&p["lon_deg"])?);
        ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)).then(|| {
            let mut v = serde_json::json!({"t_ms": t, "lat": lat, "lon": lon, "alt_m": number(&p["alt_msl_m"])});
            if let Some(stage) = p["stage_id"].as_str() {
                v["stage_id"] = stage.into();
            }
            v
        })
    };
    let mut last = 0;
    let points: Vec<_> = source["path"]
        .as_array()?
        .iter()
        .filter_map(point)
        .filter(|p| {
            let t = p["t_ms"].as_u64().unwrap_or(0);
            let ok = t > last;
            if ok {
                last = t;
            }
            ok
        })
        .collect();
    if points.len() < 2 {
        return None;
    }
    let mut events: Vec<_> = source["events"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(source["landing"].is_object().then_some(&source["landing"]))
        .filter_map(|e| {
            let kind = e["kind"]
                .as_str()
                .filter(|k| !k.is_empty() && k.len() <= 32)?;
            let mut v = point(e)?;
            v["kind"] = kind.into();
            Some(v)
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    events.retain(|e| seen.insert((e["kind"].to_string(), e["t_ms"].to_string())));
    let computed = view["created_ms"]
        .as_u64()
        .unwrap_or_else(|| points[0]["t_ms"].as_u64().unwrap_or(0));
    Some((
        computed,
        serde_json::json!({"points": points, "events": events}),
    ))
}

/// One capture tick: starts a cycle at liftoff, records fixes, events and
/// the predictor's path.
pub(in crate::media) fn observe(
    store: &mut Store,
    app: &AppState,
    presentation: &Presentation,
    now: u64,
) {
    let phase = *app.state.lock().unwrap();
    let fc = app.fc_phase.snapshot().map(|seen| seen.phase);
    observe_with(
        store,
        app,
        presentation,
        now,
        phase,
        fc,
        crate::antenna::snapshot().rocket,
    );
    // This flight's predictions only (one made before the cycle began is the last flight's).
    if store.active
        && let Some((at, path)) = crate::live_prediction::in_flight_view()
            .as_ref()
            .and_then(adapt_prediction)
            .filter(|(at, _)| *at >= store.started_ms)
    {
        store.predicted(at, path);
    }
}

fn observe_with(
    store: &mut Store,
    app: &AppState,
    presentation: &Presentation,
    now: u64,
    phase: FlightState,
    fc: Option<FlightState>,
    rocket: Option<crate::antenna::Fix>,
) {
    if crate::runtime_mode::is_test_fire() {
        return;
    }
    if !in_cycle(phase) {
        store.active = false;
        return;
    }
    let primary = primary_stage(presentation);
    if !store.active {
        store.active = true;
        store.started_ms = now;
        store.cycle += 1;
        store.points.clear();
        store.events.clear();
        store.predictions.clear();
    }
    if let Some(fix) = rocket.filter(|f| !f.manual && f.age_ms <= FIX_FRESH_MS) {
        store.push(
            now.saturating_sub(fix.age_ms),
            fix.latitude,
            fix.longitude,
            fix.altitude_m,
            &primary,
        );
    }
    let latest = store.latest(&primary).cloned();
    if !store.seen("liftoff") {
        store.event(
            "liftoff".into(),
            "liftoff",
            "Liftoff".into(),
            primary.clone(),
            now,
            latest.as_ref(),
        );
    }
    let fc_rank = fc.map(rank).unwrap_or(0).max(rank(phase));
    if fc_rank >= FlightState::Apogee as u8
        && fc_rank <= FlightState::Recovery as u8
        && !store.seen("apogee")
    {
        // The highest point recorded is the apogee; its time, not the report's.
        let top = store
            .points
            .iter()
            .filter(|p| p.track == primary && p.alt_m.is_some())
            .max_by(|a, b| {
                a.alt_m
                    .partial_cmp(&b.alt_m)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .cloned();
        let at = top.as_ref().map_or(now, |p| p.t_ms);
        store.event(
            "apogee".into(),
            "apogee",
            "Apogee".into(),
            primary.clone(),
            at,
            top.as_ref().or(latest.as_ref()),
        );
    }
    for event in config(app, presentation).events {
        let deployment = if event.kind == "drogue" {
            crate::recovery_events::Deployment::Drogue
        } else {
            crate::recovery_events::Deployment::Main
        };
        let edge = if event.kind == "drogue" {
            FlightState::Descent
        } else {
            FlightState::Reefing
        };
        let by_phase = fc_rank >= edge as u8 && fc_rank <= FlightState::Recovery as u8;
        if by_phase || crate::recovery_events::already_deployed(app, deployment) {
            store.event(
                event.id,
                &event.kind,
                event.label,
                event.stage_id,
                now,
                latest.as_ref(),
            );
        }
    }
    for stage in stages(presentation) {
        if let Some(binding) = &stage.separation
            && binding_value(app, binding, now).is_some_and(|v| v >= 0.5)
        {
            let id = format!("separation:{}", stage.id);
            if !store.seen(&id) {
                store.event(
                    id,
                    "separation",
                    format!("{} separation", stage.label),
                    stage.id.clone(),
                    now,
                    latest.as_ref(),
                );
            }
        }
        // A separated stage with its own position sender gets its own track.
        if let Some(sender) = &stage.position_sender
            && stage.id != primary
            && store.seen(&format!("separation:{}", stage.id))
            && let Some((at, lat, lon, alt)) = sender_fix(app, sender, now)
        {
            store.push(at, lat, lon, alt, &stage.id);
        }
    }
    if matches!(phase, FlightState::Landed | FlightState::Recovery) {
        store.event(
            "landing".into(),
            "landing",
            "Landed".into(),
            primary,
            now,
            latest.as_ref(),
        );
    }
}

/// `trajectory_after`: "<cycle>.<seq>" from the page's last reply.
fn parse_cursor(cursor: Option<&str>) -> Option<(u64, u64)> {
    let (cycle, seq) = cursor?.split_once('.')?;
    Some((cycle.parse().ok()?, seq.parse().ok()?))
}

/// The page's trajectory: what it has not seen of this cycle up to the
/// programme's delayed time `target`; null before the first liftoff.
pub(in crate::media) fn reply(
    store: &Store,
    config: Config,
    pad: Option<crate::antenna::Fix>,
    target: u64,
    cursor: Option<&str>,
) -> serde_json::Value {
    if store.cycle == 0 {
        return serde_json::Value::Null;
    }
    let from = parse_cursor(cursor)
        .filter(|(cycle, _)| *cycle == store.cycle)
        .map(|(_, seq)| seq);
    let after = from.unwrap_or(0);
    // In arrival order, up to the first point the programme has not reached:
    // a later-arriving earlier fix is then still handed over.
    let mut next = after;
    let mut points = Vec::new();
    for p in store.points.iter().filter(|p| p.seq > after) {
        if p.t_ms > target {
            break;
        }
        next = p.seq;
        points.push(p);
    }
    let events: Vec<_> = store.events.iter().filter(|e| e.t_ms <= target).collect();
    let predicted = store
        .predictions
        .iter()
        .rev()
        .find(|(at, _)| *at <= target)
        .map(|(at, path)| {
            let mut path = path.clone();
            path["computed_ms"] = (*at).into();
            path
        });
    serde_json::json!({
        "schema": "gs26.program_trajectory",
        "version": 1,
        "cycle": store.cycle,
        "reset": from.is_none(),
        "cursor": format!("{}.{}", store.cycle, next),
        "config": config,
        "pad": pad.map(|p| serde_json::json!({"lat": p.latitude, "lon": p.longitude, "alt_m": p.altitude_m})),
        "points": points,
        "events": events,
        "predicted": predicted,
    })
}

/// The contract fixtures `program/trajectory` (one stage: a climb to apogee, the
/// drogue, a prediction, the programme 1 s behind the last fix) and
/// `program/trajectory-two-stage` (a booster separating and tracked on its own).
#[cfg(test)]
pub(in crate::media) fn contract_fixture(app: &AppState, two_stage: bool) -> serde_json::Value {
    use crate::antenna::{AltitudeReference, Fix};
    const T0: u64 = 1_767_225_600_000;
    let fix = |lat: f64, lon: f64, alt: f64| Fix {
        latitude: lat,
        longitude: lon,
        altitude_m: Some(alt),
        altitude_reference: AltitudeReference::MeanSeaLevel,
        accuracy_m: None,
        geoid_separation_m: None,
        age_ms: 0,
        stale: false,
        source: "RF".into(),
        manual: false,
    };
    let mut presentation = Presentation::default();
    if two_stage {
        presentation.vehicle.stages = vec![
            Stage {
                id: "booster".into(),
                label: "Booster".into(),
                separation: Some(Binding {
                    data_type: "STAGE_SEPARATION".into(),
                    sender_id: Some("FC".into()),
                    index: 0,
                    scale: 1.0,
                    offset: 0.0,
                }),
                position_sender: Some("BOOSTER".into()),
                components: vec![],
            },
            Stage {
                id: "sustainer".into(),
                label: "Sustainer".into(),
                separation: None,
                position_sender: None,
                components: vec![],
            },
        ];
    }
    let mut store = Store::default();
    let ground = 180.0;
    for i in 0..=24u64 {
        let s = i as f64 * 0.5;
        let alt = ground + (98.1 * s - 4.905 * s * s).max(0.0);
        let now = T0 + i * 500;
        let fc = if i < 8 {
            FlightState::Ascent
        } else if i < 20 {
            FlightState::Coast
        } else if i < 22 {
            FlightState::Apogee
        } else {
            FlightState::Descent
        };
        if two_stage && i == 6 {
            app.recent_telemetry_cache
                .lock()
                .unwrap()
                .push_back(crate::types::TelemetryRow {
                    timestamp_ms: now as i64,
                    data_type: "STAGE_SEPARATION".into(),
                    sender_id: "FC".into(),
                    values: vec![Some(1.0)],
                    over_range: 0,
                    over_range_low: 0,
                });
        }
        if two_stage && i >= 7 {
            let fall = (i - 6) as f64;
            app.recent_telemetry_cache
                .lock()
                .unwrap()
                .push_back(crate::types::TelemetryRow {
                    timestamp_ms: now as i64 - 100,
                    data_type: "GPS_DATA".into(),
                    sender_id: "BOOSTER".into(),
                    values: vec![
                        Some(43.0 + 0.00027),
                        Some((-78.8 + 0.00012 - fall * 0.00004) as f32),
                        Some((ground + 290.0 - fall * fall * 6.0) as f32),
                    ],
                    over_range: 0,
                    over_range_low: 0,
                });
        }
        let phase = if i == 0 {
            FlightState::Launch
        } else {
            FlightState::InFlight
        };
        observe_with(
            &mut store,
            app,
            &presentation,
            now,
            phase,
            Some(fc),
            Some(fix(43.0 + s * 0.00009, -78.8 + s * 0.00004, alt)),
        );
    }
    // The live predictor's in-flight view as `live_prediction` keeps it (path from the rocket on).
    let view = serde_json::json!({"created_ms": T0 + 11_000, "prediction": {
        "from_t_ms": T0 + 11_000, "predicted": true, "apogee_m_agl": 490.0,
        "path": (0..6).map(|k| serde_json::json!({"t_ms": T0 + 11_000 + k * 10_000, "lat_deg": 43.001 + k as f64 * 0.0004, "lon_deg": -78.7995, "alt_msl_m": ground + 490.0 - k as f64 * 60.0, "phase": "drogue"})).collect::<Vec<_>>(),
        "events": [{"kind": "main", "t_ms": T0 + 60_000, "lat_deg": 43.003, "lon_deg": -78.7995, "alt_msl_m": ground + 457.2}],
        "landing": {"kind": "landing", "t_ms": T0 + 120_000, "lat_deg": 43.004, "lon_deg": -78.7995, "alt_msl_m": ground},
    }});
    if let Some((at, path)) = adapt_prediction(&view) {
        store.predicted(at, path);
    }
    let pad = Some(fix(43.0, -78.8, ground));
    reply(&store, config(app, &presentation), pad, T0 + 11_000, None)
}

#[cfg(test)]
#[path = "trajectory_tests.rs"]
mod tests;
