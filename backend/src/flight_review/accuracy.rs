//! Prediction accuracy: the live predictor's stages (docs/live-prediction.md,
//! "History") against what the reviewed recording shows happened.
//!
//! - **Flight**: every history record of the recording's flight (matched by
//!   `flight_id`, the rolling segment or session file that was recording when
//!   the prediction ran, against the files the reviewed recording covers, then
//!   by time to the flight) compared with the flight summary's actuals: the
//!   apogee, the maximum speed and the landing point. A per-stage table (the
//!   standing pre-fill target and post-fill estimate at launch, the first and
//!   last in-flight refinement, the last post-landing area), every in-flight
//!   refinement by `seq`, the predicted apogee over time, the live apogee's
//!   convergence (every in-flight update's apogee and 90 % band against the
//!   actual apogee), and the predicted landing points around the actual one.
//! - **Motor** (a test fire, or no flight): the motor prediction against the
//!   measured burn, the burn report's own comparison (`BurnReport::comparison`),
//!   not recomputed here.
//!
//! An actual the summary does not have is `None` with the note "not recorded";
//! nothing is estimated in its place. Read only: the history file is read,
//! never written.
use super::flight::{FlightSummary, distance_bearing};
use super::motor::MotorView;
use crate::motor_prediction::ComparisonRow;
use crate::motor_prediction::measured::comparison_row;
use crate::recording_replay::sources::{self, Source};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

pub(crate) const NOT_RECORDED: &str = "not recorded";
pub(crate) const NOT_PREDICTED: &str = "not predicted by this stage";
/// In-flight records this long before the launch still belong to the flight.
const IN_FLIGHT_LEAD_MS: i64 = 5 * 60_000;
/// Post-landing records this long after the launch at the latest.
const POST_LANDING_SPAN_MS: i64 = 6 * 3_600_000;
/// Ground-stage records this long before the launch at the earliest.
const GROUND_SPAN_MS: i64 = 24 * 3_600_000;
/// Points the apogee chart carries at most (the newest ground records first dropped).
const MAX_CHART_POINTS: usize = 300;
/// Points the convergence trace carries at most (evenly thinned, the last kept).
const MAX_CONVERGENCE_POINTS: usize = 600;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictionAccuracy {
    /// `flight` (the stages against the flight) or `motor` (a test fire: the
    /// motor prediction against the measured burn).
    pub kind: String,
    pub title: String,
    /// `compared`, `no_history` (no prediction history on this station),
    /// `no_match` (history, none of it this recording's flight) or
    /// `no_prediction` (motor: no prediction to compare with).
    pub status: String,
    pub status_label: String,
    /// The recording files the history was matched against (`flight_id`).
    pub flight_ids: Vec<String>,
    pub records_matched: usize,
    /// The reference of `t_s`: the liftoff, else T-0, else Launch acceptance.
    pub time_zero_ms: Option<i64>,
    pub time_zero_label: String,
    pub actual: Actuals,
    /// The compared quantities, in column order (`Metric::id`).
    pub columns: Vec<Column>,
    /// One row per stage: the record standing at launch for the ground
    /// stages, the first and last in-flight refinement, the last post-landing.
    pub stages: Vec<StageRow>,
    /// Every in-flight refinement, by `seq`.
    pub refinements: Vec<StageRow>,
    pub apogee_chart: ApogeeChart,
    /// The live apogee per in-flight update against the actual apogee.
    pub apogee_convergence: ApogeeConvergence,
    pub landing_plot: LandingPlot,
    /// Every landing estimate as it came against the actual landing
    /// (`landing_trace::convergence`, docs/apogee-planner.md); left out when the records hold none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub landing_convergence: Option<Value>,
    pub motor: Option<MotorAccuracy>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Column {
    pub id: String,
    pub label: String,
    pub unit: String,
}

/// What happened, from the flight summary.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Actuals {
    pub apogee_m: Option<f64>,
    pub apogee_source: String,
    pub max_speed_mps: Option<f64>,
    pub max_speed_source: String,
    pub landing_lat_deg: Option<f64>,
    pub landing_lon_deg: Option<f64>,
    pub landing_source: String,
}

/// One compared quantity of a record: `error` = actual − predicted (the burn
/// report's convention, `comparison_row`), `error_pct` of the prediction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Metric {
    pub id: String,
    pub label: String,
    pub unit: String,
    pub predicted: Option<f64>,
    pub actual: Option<f64>,
    pub error: Option<f64>,
    pub error_pct: Option<f64>,
    /// Why there is no error: "not recorded" (no actual) or "not predicted by this stage".
    pub note: Option<String>,
}

/// The predicted landing against the actual one: `distance_m` and
/// `bearing_deg` from the predicted point to where the rocket came down.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LandingError {
    pub predicted_lat_deg: Option<f64>,
    pub predicted_lon_deg: Option<f64>,
    pub distance_m: Option<f64>,
    pub bearing_deg: Option<f64>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StageRow {
    pub record_id: String,
    /// The history stage id (`pre_fill_targets`, `post_fill_estimate`, `in_flight`, `post_landing`).
    pub stage: String,
    pub label: String,
    pub seq: Option<u64>,
    pub created_ms: i64,
    /// Seconds from `time_zero_ms` (negative before it).
    pub t_s: Option<f64>,
    /// What the stage predicted from (the fill, the landing source).
    pub detail: String,
    pub metrics: Vec<Metric>,
    pub landing: LandingError,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChartPoint {
    pub t_s: f64,
    pub value: f64,
    pub stage: String,
    pub label: String,
    /// Recorded before the time zero (the ground stages).
    pub before_launch: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApogeeChart {
    pub title: String,
    pub unit: String,
    pub x_label: String,
    pub points: Vec<ChartPoint>,
    /// The reference line (None: not recorded).
    pub actual: Option<f64>,
    pub actual_label: String,
}

/// One live apogee update: the prediction and its band, and its error.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConvergencePoint {
    pub seq: u64,
    /// Seconds from the time zero, at the prediction's run.
    pub t_s: f64,
    pub apogee_m: f64,
    pub low_m: f64,
    pub high_m: f64,
    /// `boost`, `coast` or `measured`.
    pub basis: String,
    /// actual − predicted (None: the actual is not recorded).
    pub error_m: Option<f64>,
    pub error_pct: Option<f64>,
    /// The band held the actual apogee.
    pub band_held: Option<bool>,
}

/// A milestone of the convergence: the error at a moment of the flight.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConvergenceMark {
    pub id: String,
    pub label: String,
    pub t_s: f64,
    pub apogee_m: f64,
    pub low_m: f64,
    pub high_m: f64,
    pub error_m: Option<f64>,
    pub error_pct: Option<f64>,
}

/// How the live apogee converged on the actual apogee.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApogeeConvergence {
    pub title: String,
    pub unit: String,
    pub x_label: String,
    /// The band's confidence (0.9).
    pub confidence: f64,
    pub points: Vec<ConvergencePoint>,
    pub actual: Option<f64>,
    pub actual_label: String,
    /// The first update, the last in the burn, the first in the coast, the
    /// first on the measured apogee and the last.
    pub marks: Vec<ConvergenceMark>,
    /// Seconds from the time zero from which every update stayed within 5 %
    /// and within 1 % of the actual apogee (None: never, or no actual).
    pub within_5pct_from_s: Option<f64>,
    pub within_1pct_from_s: Option<f64>,
    /// Share of the updates (0..1) whose band held the actual apogee.
    pub band_held_share: Option<f64>,
    /// Updates recorded (before thinning).
    pub updates: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlotPoint {
    pub label: String,
    pub stage: String,
    pub lat_deg: f64,
    pub lon_deg: f64,
    /// Metres east / north of the plot's reference.
    pub east_m: f64,
    pub north_m: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LandingPlot {
    pub title: String,
    /// What (0, 0) is: "actual landing", else "pad", else "" (nothing to plot).
    pub reference: String,
    pub actual: Option<PlotPoint>,
    pub pad: Option<PlotPoint>,
    pub predicted: Vec<PlotPoint>,
}

/// A test fire: the burn report's comparison of the motor prediction with the measured burn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotorAccuracy {
    pub prediction_label: String,
    pub measured_label: String,
    pub rows: Vec<ComparisonRow>,
}

// ------------------------------------------------------------------ matching

/// The recording files a source covers, as the history's `flight_id` names
/// them: a rolling segment or session file itself, an event capture's (and
/// its merged / fire-archive forms') `source_segments`, a range's segments.
pub(crate) async fn flight_ids(root: &Path, source: &Source, segments: &[String]) -> Vec<String> {
    use crate::recording_store::{self as store, RecordingId};
    let mut out: Vec<String> = segments.to_vec();
    match source {
        Source::File(id) => match RecordingId::parse(id) {
            Some(RecordingId::Segment(file)) => out.push(format!("{file}.db")),
            Some(RecordingId::Legacy(name)) => out.push(name),
            _ => {}
        },
        Source::Range { start_ms, end_ms } => out.extend(
            store::segments_for_window(
                &store::scan_segments(&store::rolling_dir(root)),
                *start_ms,
                *end_ms,
            )
            .into_iter()
            .map(|s| s.name),
        ),
        Source::Fire(fire) => {
            if let Some(capture) = crate::fire_archive::get(root, fire).and_then(|r| r.capture_id)
                && let Some(folder) = sources::capture_folder(root, &capture).await
                && let Some(m) = store::read_manifest(&folder)
            {
                out.extend(m.source_segments);
            }
        }
        _ => {}
    }
    out.sort();
    out.dedup();
    out
}

/// What the history file holds for these files: `None` when the station has
/// no history at all, else the records whose `flight_id` is one of them.
pub(crate) fn read_history(root: &Path, flight_ids: &[String]) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(crate::live_prediction::history_file(root)).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let needles: Vec<String> = flight_ids
        .iter()
        .map(|id| serde_json::to_string(id).unwrap_or_default())
        .collect();
    Some(
        text.lines()
            // A cheap filter before parsing: the records are large.
            .filter(|l| needles.iter().any(|n| l.contains(n.as_str())))
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|r| {
                r["flight_id"]
                    .as_str()
                    .is_some_and(|f| flight_ids.iter().any(|id| id == f))
            })
            .collect(),
    )
}

fn created(r: &Value) -> i64 {
    r["created_ms"].as_i64().unwrap_or_default()
}

fn stage(r: &Value) -> &str {
    r["stage"].as_str().unwrap_or_default()
}

fn ground(r: &Value) -> bool {
    matches!(stage(r), "pre_fill_targets" | "post_fill_estimate")
}

/// The records of the flight that starts at `launch_ms` (the earliest of
/// Launch acceptance, T-0 and liftoff): the ground stages after the previous
/// flight's last in-flight or post-landing record, the in-flight records from
/// shortly before the launch to after touchdown, the post-landing records
/// until the next ground stage. Without a launch time, every record in the
/// data's span (extended as the stages would be).
pub(crate) fn flight_records(
    records: &[Value],
    launch_ms: Option<i64>,
    landed_ms: Option<i64>,
    data_span: (Option<i64>, Option<i64>),
) -> Vec<Value> {
    let mut list: Vec<&Value> = records.iter().collect();
    list.sort_by_key(|r| (created(r), r["seq"].as_u64().unwrap_or_default()));
    let Some(launch) = launch_ms else {
        let from = data_span.0.map_or(i64::MIN, |t| t - GROUND_SPAN_MS);
        let to = data_span.1.map_or(i64::MAX, |t| t + POST_LANDING_SPAN_MS);
        return list
            .into_iter()
            .filter(|r| (from..=to).contains(&created(r)))
            .cloned()
            .collect();
    };
    let previous_flight_end = list
        .iter()
        .filter(|r| !ground(r) && created(r) < launch - IN_FLIGHT_LEAD_MS)
        .map(|r| created(r))
        .max()
        .unwrap_or(i64::MIN)
        .max(launch - GROUND_SPAN_MS);
    let next_ground = list
        .iter()
        .filter(|r| ground(r) && created(r) >= launch)
        .map(|r| created(r))
        .min()
        .unwrap_or(i64::MAX);
    let flight_end = landed_ms
        .map(|t| t + IN_FLIGHT_LEAD_MS)
        .unwrap_or(launch + POST_LANDING_SPAN_MS)
        .min(next_ground);
    let post_end = (launch + POST_LANDING_SPAN_MS).min(next_ground);
    list.into_iter()
        .filter(|r| {
            let t = created(r);
            match stage(r) {
                "pre_fill_targets" | "post_fill_estimate" => t > previous_flight_end && t < launch,
                "in_flight" => t >= launch - IN_FLIGHT_LEAD_MS && t <= flight_end,
                "post_landing" => t >= launch && t < post_end,
                _ => false,
            }
        })
        .cloned()
        .collect()
}

// ------------------------------------------------------------------ comparison

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite())
}

fn round(x: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (x * p).round() / p
}

/// The prediction a record carries: (apogee m, max speed m/s, landing lat/lon, detail).
fn predicted_of(r: &Value) -> (Option<f64>, Option<f64>, Option<(f64, f64)>, String) {
    let o = &r["output"];
    let flight = |f: &Value| {
        (
            num(&f["apogee_m"]),
            num(&f["max_speed_mps"]),
            num(&f["landing_lat_deg"]).zip(num(&f["landing_lon_deg"])),
        )
    };
    match stage(r) {
        "pre_fill_targets" => {
            let t = &o["targets"];
            let (a, s, l) = flight(&t["flight"]);
            let detail = num(&t["fill_mass_kg"])
                .map(|m| format!("for the target fill {m:.2} kg"))
                .unwrap_or_default();
            (a, s, l, detail)
        }
        "post_fill_estimate" => {
            let f = &o["current_fill"];
            let (a, s, l) = flight(f);
            let detail = num(&f["fill_kg"])
                .map(|m| format!("for the loaded fill {m:.2} kg"))
                .unwrap_or_default();
            (a, s, l, detail)
        }
        "in_flight" => (
            num(&o["apogee_m_agl"]),
            None,
            num(&o["landing"]["lat_deg"]).zip(num(&o["landing"]["lon_deg"])),
            String::new(),
        ),
        "post_landing" => {
            let a = &o["landing_area"];
            (
                None,
                None,
                num(&a["estimate"]["lat_deg"]).zip(num(&a["estimate"]["lon_deg"])),
                a["source_label"].as_str().unwrap_or_default().to_owned(),
            )
        }
        _ => (None, None, None, String::new()),
    }
}

fn stage_label(r: &Value) -> String {
    match stage(r) {
        "pre_fill_targets" => "Pre-fill targets".into(),
        "post_fill_estimate" => "Post-fill estimate".into(),
        "in_flight" => match r["seq"].as_u64() {
            Some(seq) => format!("In flight #{seq}"),
            None => "In flight".into(),
        },
        "post_landing" => "Post landing".into(),
        other => other.to_owned(),
    }
}

/// One quantity: the burn report's error math (`comparison_row`), with the
/// reason when there is no error.
pub(crate) fn metric(
    id: &str,
    label: &str,
    unit: &str,
    predicted: Option<f64>,
    actual: Option<f64>,
) -> Metric {
    let row = comparison_row(id, label, unit, predicted, actual);
    let note = if predicted.is_none() {
        Some(NOT_PREDICTED.to_owned())
    } else if actual.is_none() {
        Some(NOT_RECORDED.to_owned())
    } else {
        None
    };
    Metric {
        id: row.id,
        label: row.label,
        unit: row.unit,
        predicted: row.predicted,
        actual: row.measured,
        error: row.error,
        error_pct: row.error_pct,
        note,
    }
}

/// The predicted landing against the actual one.
pub(crate) fn landing_error(
    predicted: Option<(f64, f64)>,
    actual: Option<(f64, f64)>,
) -> LandingError {
    let mut out = LandingError {
        predicted_lat_deg: predicted.map(|p| round(p.0, 7)),
        predicted_lon_deg: predicted.map(|p| round(p.1, 7)),
        ..LandingError::default()
    };
    match (predicted, actual) {
        (Some(p), Some(a)) => {
            let (d, b) = distance_bearing(p, a);
            out.distance_m = Some(round(d, 0));
            out.bearing_deg = Some(round(b, 0) % 360.0);
        }
        (None, _) => out.note = Some(NOT_PREDICTED.into()),
        (Some(_), None) => out.note = Some(NOT_RECORDED.into()),
    }
    out
}

fn columns() -> Vec<Column> {
    vec![
        Column {
            id: "apogee_m".into(),
            label: "Apogee".into(),
            unit: "m".into(),
        },
        Column {
            id: "max_speed_mps".into(),
            label: "Max speed".into(),
            unit: "m/s".into(),
        },
    ]
}

pub(crate) fn actuals(f: &FlightSummary) -> Actuals {
    Actuals {
        apogee_m: f.apogee.as_ref().map(|p| p.value),
        apogee_source: f
            .apogee
            .as_ref()
            .map(|p| p.source.clone())
            .unwrap_or_default(),
        max_speed_mps: f.max_velocity.as_ref().map(|p| p.value),
        max_speed_source: f
            .max_velocity
            .as_ref()
            .map(|p| p.source.clone())
            .unwrap_or_default(),
        landing_lat_deg: f.landing.as_ref().map(|p| p.lat),
        landing_lon_deg: f.landing.as_ref().map(|p| p.lon),
        landing_source: f
            .landing
            .as_ref()
            .map(|p| p.source.clone())
            .unwrap_or_default(),
    }
}

fn row(r: &Value, actual: &Actuals, zero: Option<i64>) -> StageRow {
    let (apogee, speed, landing, detail) = predicted_of(r);
    let actual_landing = actual.landing_lat_deg.zip(actual.landing_lon_deg);
    StageRow {
        record_id: r["id"].as_str().unwrap_or_default().to_owned(),
        stage: stage(r).to_owned(),
        label: stage_label(r),
        seq: r["seq"].as_u64(),
        created_ms: created(r),
        t_s: zero.map(|z| round((created(r) - z) as f64 / 1000.0, 1)),
        detail,
        metrics: vec![
            metric("apogee_m", "Apogee", "m", apogee, actual.apogee_m),
            metric(
                "max_speed_mps",
                "Max speed",
                "m/s",
                speed,
                actual.max_speed_mps,
            ),
        ],
        landing: landing_error(landing, actual_landing),
    }
}

/// The time zero of `t_s` and the launch the history is matched to.
fn anchors(f: &FlightSummary) -> (Option<(i64, &'static str)>, Option<i64>) {
    let zero = f
        .liftoff_ms
        .map(|t| (t, "liftoff"))
        .or(f.t0_ms.map(|t| (t, "T-0")))
        .or(f.launch_accepted_ms.map(|t| (t, "Launch acceptance")));
    let launch = [f.launch_accepted_ms, f.t0_ms, f.liftoff_ms]
        .into_iter()
        .flatten()
        .min();
    (zero, launch)
}

fn status_label(status: &str) -> String {
    match status {
        "compared" => "The station's prediction stages for this flight against what it recorded.",
        "no_history" => {
            "No prediction history on this station (the live predictor has not recorded a run)."
        }
        "no_match" => "The station's prediction history has no record of this recording's flight.",
        "no_prediction" => "No motor prediction to compare with the measured burn.",
        _ => "",
    }
    .to_owned()
}

/// The flight comparison from the history records of the recording's files
/// (`None`: the station has no history).
pub(crate) fn flight(
    summary: &FlightSummary,
    history: Option<Vec<Value>>,
    flight_ids: Vec<String>,
    data_span: (Option<i64>, Option<i64>),
) -> PredictionAccuracy {
    let actual = actuals(summary);
    let (zero, launch) = anchors(summary);
    let mut out = PredictionAccuracy {
        kind: "flight".into(),
        title: "Prediction accuracy".into(),
        flight_ids,
        time_zero_ms: zero.map(|z| z.0),
        time_zero_label: zero.map(|z| z.1.to_owned()).unwrap_or_default(),
        columns: columns(),
        notes: vec![
            "Burnout is not in the prediction records, so it is not compared here; a measured burn is compared in the motor section.".into(),
            "Error = actual − predicted; the landing distance and bearing are from the predicted point to the actual landing.".into(),
        ],
        ..PredictionAccuracy::default()
    };
    let records = match history {
        None => {
            out.status = "no_history".into();
            Vec::new()
        }
        Some(all) => flight_records(&all, launch, summary.landed_ms, data_span),
    };
    if out.status.is_empty() {
        out.status = if records.is_empty() {
            "no_match"
        } else {
            "compared"
        }
        .into();
    }
    out.status_label = status_label(&out.status);
    out.records_matched = records.len();
    let z = zero.map(|z| z.0);
    let rows: Vec<StageRow> = records
        .iter()
        .filter(|r| r["output"]["trace_only"] != true)
        .map(|r| row(r, &actual, z))
        .collect();
    out.apogee_convergence = convergence(
        &records,
        actual.apogee_m,
        &actual.apogee_source,
        z,
        &out.time_zero_label,
    );
    out.landing_convergence = super::landing_trace::convergence(&records, z);
    let last = |s: &str| rows.iter().rfind(|r| r.stage == s).cloned();
    let in_flight: Vec<StageRow> = rows
        .iter()
        .filter(|r| r.stage == "in_flight")
        .cloned()
        .collect();
    out.stages = [last("pre_fill_targets"), last("post_fill_estimate")]
        .into_iter()
        .flatten()
        .collect();
    if let Some(first) = in_flight.first() {
        out.stages.push(first.clone());
    }
    if in_flight.len() > 1
        && let Some(l) = in_flight.last()
    {
        out.stages.push(l.clone());
    }
    out.stages.extend(last("post_landing"));
    out.refinements = in_flight;
    // The chart: every record with an apogee, the newest kept.
    let mut points: Vec<ChartPoint> = rows
        .iter()
        .filter_map(|r| {
            let v = r.metrics.first()?.predicted?;
            Some(ChartPoint {
                t_s: r.t_s?,
                value: v,
                stage: r.stage.clone(),
                label: r.label.clone(),
                before_launch: r.t_s? < 0.0,
            })
        })
        .collect();
    if points.len() > MAX_CHART_POINTS {
        points.drain(..points.len() - MAX_CHART_POINTS);
    }
    out.apogee_chart = ApogeeChart {
        title: "Predicted apogee per stage".into(),
        unit: "m".into(),
        x_label: format!("s from {}", out.time_zero_label),
        points,
        actual: actual.apogee_m,
        actual_label: match &actual.apogee_m {
            Some(_) => format!("actual apogee ({})", actual.apogee_source),
            None => format!("actual apogee: {NOT_RECORDED}"),
        },
    };
    out.landing_plot = landing_plot(summary, &actual, &out.stages, &out.refinements);
    out.actual = actual;
    out
}

/// The live apogee entries the in-flight records carry (`apogee_trace`), in
/// order, against the actual apogee.
pub(crate) fn convergence(
    records: &[Value],
    actual: Option<f64>,
    actual_source: &str,
    zero: Option<i64>,
    zero_label: &str,
) -> ApogeeConvergence {
    let mut entries: Vec<&Value> = records
        .iter()
        .filter(|r| stage(r) == "in_flight")
        .flat_map(|r| r["output"]["apogee_trace"].as_array().into_iter().flatten())
        .collect();
    // On the data's clock (the newest sample each update was made from),
    // which a replay keeps too; the wall clock only as a fallback.
    let at = |e: &Value| e["from_t_ms"].as_i64().or_else(|| e["created_ms"].as_i64());
    entries.sort_by_key(|e| (at(e).unwrap_or(0), e["seq"].as_u64().unwrap_or(0)));
    entries.dedup_by_key(|e| e["seq"].as_u64());
    // Updates from before liftoff (the pad) say nothing about convergence.
    if let Some(z) = zero {
        entries.retain(|e| at(e).is_some_and(|t| t >= z));
    }
    let z = zero.or_else(|| entries.first().and_then(|e| at(e)));
    let err = |p: f64| actual.map(|a| round(a - p, 1));
    let pct = |p: f64| {
        actual
            .filter(|a| *a != 0.0)
            .map(|a| round((a - p) / a * 100.0, 2))
    };
    let points: Vec<ConvergencePoint> = entries
        .iter()
        .filter_map(|e| {
            let (a, lo, hi) = (
                num(&e["apogee_m_agl"])?,
                num(&e["low_m"])?,
                num(&e["high_m"])?,
            );
            let t = at(e)?;
            Some(ConvergencePoint {
                seq: e["seq"].as_u64().unwrap_or(0),
                t_s: round((t - z.unwrap_or(t)) as f64 / 1000.0, 2),
                apogee_m: a,
                low_m: lo,
                high_m: hi,
                basis: e["basis"].as_str().unwrap_or_default().to_owned(),
                error_m: err(a),
                error_pct: pct(a),
                band_held: actual.map(|x| lo <= x && x <= hi),
            })
        })
        .collect();
    let within_from = |limit: f64| -> Option<f64> {
        actual?;
        let last_out = points
            .iter()
            .rposition(|p| p.error_pct.is_none_or(|e| e.abs() > limit));
        match last_out {
            None => points.first().map(|p| p.t_s),
            Some(i) => points.get(i + 1).map(|p| p.t_s),
        }
    };
    let mark = |id: &str, label: &str, p: &ConvergencePoint| ConvergenceMark {
        id: id.into(),
        label: label.into(),
        t_s: p.t_s,
        apogee_m: p.apogee_m,
        low_m: p.low_m,
        high_m: p.high_m,
        error_m: p.error_m,
        error_pct: p.error_pct,
    };
    let mut marks = Vec::new();
    if let Some(p) = points.first() {
        marks.push(mark("first", "First update", p));
    }
    if let Some(p) = points.iter().rfind(|p| p.basis == "boost") {
        marks.push(mark("last_boost", "Last update in the burn", p));
    }
    if let Some(p) = points.iter().find(|p| p.basis == "coast") {
        marks.push(mark("first_coast", "First update in the coast", p));
    }
    if let Some(p) = points.iter().find(|p| p.basis == "measured") {
        marks.push(mark("measured", "Apogee measured", p));
    }
    if points.len() > 1
        && let Some(p) = points.last()
    {
        marks.push(mark("last", "Last update", p));
    }
    let held: Vec<bool> = points.iter().filter_map(|p| p.band_held).collect();
    let band_held_share = (!held.is_empty()).then(|| {
        round(
            held.iter().filter(|h| **h).count() as f64 / held.len() as f64,
            3,
        )
    });
    let (within_5pct_from_s, within_1pct_from_s) = (within_from(5.0), within_from(1.0));
    let updates = points.len();
    let points = if updates > MAX_CONVERGENCE_POINTS {
        let step = updates as f64 / MAX_CONVERGENCE_POINTS as f64;
        let mut thin: Vec<ConvergencePoint> = (0..MAX_CONVERGENCE_POINTS - 1)
            .map(|i| points[(i as f64 * step) as usize].clone())
            .collect();
        thin.extend(points.last().cloned());
        thin
    } else {
        points
    };
    ApogeeConvergence {
        title: "Live apogee prediction against the actual apogee".into(),
        unit: "m".into(),
        x_label: format!(
            "s from {}",
            if zero.is_some() {
                zero_label
            } else {
                "the first update"
            }
        ),
        confidence: flight_predictor::band::CONFIDENCE,
        points,
        actual,
        actual_label: match actual {
            Some(_) => format!("actual apogee ({actual_source})"),
            None => format!("actual apogee: {NOT_RECORDED}"),
        },
        marks,
        within_5pct_from_s,
        within_1pct_from_s,
        band_held_share,
        updates,
    }
}

fn landing_plot(
    summary: &FlightSummary,
    actual: &Actuals,
    stages: &[StageRow],
    refinements: &[StageRow],
) -> LandingPlot {
    let actual_at = actual.landing_lat_deg.zip(actual.landing_lon_deg);
    let pad_at = summary.pad.as_ref().map(|p| (p.lat, p.lon));
    let (reference, origin) = match (actual_at, pad_at) {
        (Some(a), _) => ("actual landing", Some(a)),
        (None, Some(p)) => ("pad", Some(p)),
        _ => ("", None),
    };
    let mut out = LandingPlot {
        title: "Predicted landing points".into(),
        reference: reference.into(),
        ..LandingPlot::default()
    };
    let Some(origin) = origin else { return out };
    let point = |label: &str, stage: &str, at: (f64, f64)| {
        let (d, b) = distance_bearing(origin, at);
        let b = b.to_radians();
        PlotPoint {
            label: label.into(),
            stage: stage.into(),
            lat_deg: round(at.0, 7),
            lon_deg: round(at.1, 7),
            east_m: round(d * b.sin(), 1),
            north_m: round(d * b.cos(), 1),
        }
    };
    out.actual = actual_at.map(|a| point("actual landing", "actual", a));
    out.pad = pad_at.map(|p| point("pad", "pad", p));
    let mut seen = std::collections::BTreeSet::new();
    for r in stages.iter().chain(refinements) {
        if let (Some(lat), Some(lon)) = (r.landing.predicted_lat_deg, r.landing.predicted_lon_deg)
            && seen.insert(r.record_id.clone())
        {
            out.predicted.push(point(&r.label, &r.stage, (lat, lon)));
        }
    }
    out
}

/// A test fire: the burn report's comparison, as it is.
pub(crate) fn motor(view: Option<&MotorView>) -> PredictionAccuracy {
    let report = view.and_then(|m| m.report.as_ref());
    let rows = report.map(|r| r.comparison.clone()).unwrap_or_default();
    let status = if rows.is_empty() {
        "no_prediction"
    } else {
        "compared"
    };
    PredictionAccuracy {
        kind: "motor".into(),
        title: "Prediction accuracy: motor".into(),
        status: status.into(),
        status_label: if status == "compared" {
            "The motor prediction against the measured burn (the burn report's comparison).".into()
        } else {
            status_label(status)
        },
        motor: Some(MotorAccuracy {
            prediction_label: view
                .and_then(|m| m.predicted.as_ref())
                .map(|p| p.label.clone())
                .unwrap_or_default(),
            measured_label: report
                .map(|r| r.measured_thrust_label.clone())
                .unwrap_or_default(),
            rows,
        }),
        notes: vec!["Error = measured − predicted.".into()],
        ..PredictionAccuracy::default()
    }
}

/// The flight is compared (and the history read): a flight outside a test fire.
pub(crate) fn compares_flight(mode: Option<&str>, flight_summary: Option<&FlightSummary>) -> bool {
    flight_summary.is_some() && mode != Some("test_fire")
}

/// The review's comparison: the flight's when the recording has a flight
/// outside a test fire, else the motor's when it has a motor section.
pub(crate) fn review(
    mode: Option<&str>,
    flight_summary: Option<&FlightSummary>,
    motor_view: Option<&MotorView>,
    history: Option<Vec<Value>>,
    flight_ids: Vec<String>,
    data_span: (Option<i64>, Option<i64>),
) -> Option<PredictionAccuracy> {
    match flight_summary {
        Some(f) if compares_flight(mode, Some(f)) => {
            Some(flight(f, history, flight_ids, data_span))
        }
        _ => motor_view.map(|m| motor(Some(m))),
    }
}

#[cfg(test)]
#[path = "accuracy_tests.rs"]
pub(crate) mod tests;
