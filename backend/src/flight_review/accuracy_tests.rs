use super::*;
use crate::burn_report::tests::{T0, temp_root};
use crate::flight_review::flight::{Point, Position};
use serde_json::json;

pub(crate) const SEG: &str = "segment_2027-01-15_07-00-00_000.db";
const OTHER: &str = "segment_2027-01-14_07-00-00_000.db";

fn summary() -> FlightSummary {
    FlightSummary {
        launch_accepted_ms: Some(T0 - 3_000),
        t0_ms: Some(T0),
        liftoff_ms: Some(T0 + 300),
        apogee: Some(Point {
            t_ms: T0 + 25_000,
            value: 2100.0,
            source: "FC Kalman".into(),
        }),
        max_velocity: Some(Point {
            t_ms: T0 + 4_300,
            value: 210.0,
            source: "FC Kalman".into(),
        }),
        pad: Some(Position {
            lat: 43.0,
            lon: -78.8,
            alt_msl_m: None,
            source: "launch site".into(),
        }),
        landing: Some(Position {
            lat: 43.01,
            lon: -78.8,
            alt_msl_m: None,
            source: "GPS".into(),
        }),
        landed_ms: Some(T0 + 140_000),
        ..FlightSummary::default()
    }
}

fn targets(t: i64, flight_id: &str, apogee: f64) -> Value {
    json!({"id": format!("lp-{t}-pre_fill_targets-0"), "stage": "pre_fill_targets", "seq": null, "created_ms": t,
        "flight_id": flight_id, "predicted": true,
        "output": {"targets": {"fill_mass_kg": 6.2, "flight": {"apogee_m": apogee, "max_speed_mps": 200.0,
            "landing_lat_deg": 43.0, "landing_lon_deg": -78.8}}}})
}

fn estimate(t: i64, flight_id: &str, apogee: f64) -> Value {
    json!({"id": format!("lp-{t}-post_fill_estimate-0"), "stage": "post_fill_estimate", "seq": null, "created_ms": t,
        "flight_id": flight_id, "predicted": true,
        "output": {"current_fill": {"fill_kg": 6.05, "apogee_m": apogee, "max_speed_mps": 205.0,
            "landing_lat_deg": 43.005, "landing_lon_deg": -78.8}}})
}

fn in_flight(t: i64, seq: u64, flight_id: &str, apogee: f64) -> Value {
    json!({"id": format!("lp-{t}-in_flight-{seq}"), "stage": "in_flight", "seq": seq, "created_ms": t,
        "flight_id": flight_id, "predicted": true,
        "output": {"apogee_m_agl": apogee, "landing": {"kind": "landing", "t_ms": t + 100_000, "lat_deg": 43.009, "lon_deg": -78.8, "alt_msl_m": 200.0}}})
}

fn post_landing(t: i64, flight_id: &str) -> Value {
    json!({"id": format!("lp-{t}-post_landing-0"), "stage": "post_landing", "seq": null, "created_ms": t,
        "flight_id": flight_id, "predicted": true,
        "output": {"landing_area": {"source": "gps_fix", "source_label": "rocket GPS fix",
            "estimate": {"lat_deg": 43.0101, "lon_deg": -78.8, "radius_m": 10.0}, "polygon": []}}})
}

/// One flight's history (T-0 at `burn_report::tests::T0`): two pre-fill
/// targets, a post-fill estimate, three in-flight refinements, a post-landing area.
pub(crate) fn sample_history(flight_id: &str) -> Vec<Value> {
    vec![
        targets(T0 - 3_600_000, flight_id, 2000.0),
        targets(T0 - 1_800_000, flight_id, 2050.0),
        estimate(T0 - 600_000, flight_id, 2000.0),
        with_trace(in_flight(T0 + 2_000, 1, flight_id, 1900.0), 1, 1),
        with_trace(in_flight(T0 + 12_000, 21, flight_id, 2080.0), 2, 21),
        with_trace(in_flight(T0 + 22_000, 41, flight_id, 2098.0), 22, 41),
        post_landing(T0 + 150_000, flight_id),
    ]
}

/// Invented live apogee entries `from..=to` (an update every 0.5 s from
/// T-0 + 2 s, the burn until #6, converging on 2430 m).
fn with_trace(mut r: Value, from: u64, to: u64) -> Value {
    let trace: Vec<Value> = (from..=to)
        .map(|seq| {
            let t = T0 + 2_000 + (seq as i64 - 1) * 500;
            let k = (seq as f64 - 1.0) / 40.0;
            let apogee = (2430.0 - 500.0 * (1.0 - k).powi(3)).round();
            let half = (300.0 * (1.0 - k).powi(2) + 6.0).round();
            let basis = if seq <= 6 {
                "boost"
            } else if seq < 40 {
                "coast"
            } else {
                "measured"
            };
            json!({"seq": seq, "created_ms": t, "from_t_ms": t - 40, "apogee_m_agl": apogee,
                "low_m": apogee - half, "high_m": apogee + half, "basis": basis})
        })
        .collect();
    r["output"]["apogee_trace"] = Value::Array(trace);
    r
}

fn history() -> Vec<Value> {
    sample_history(SEG)
}

fn span() -> (Option<i64>, Option<i64>) {
    (Some(T0 - 60_000), Some(T0 + 200_000))
}

#[test]
fn error_math_follows_the_burn_report() {
    let m = metric("apogee_m", "Apogee", "m", Some(2000.0), Some(2100.0));
    assert_eq!(
        (m.error, m.error_pct, m.note),
        (Some(100.0), Some(5.0), None)
    );
    let m = metric("apogee_m", "Apogee", "m", Some(2000.0), None);
    assert_eq!((m.error, m.error_pct), (None, None));
    assert_eq!(m.note.as_deref(), Some(NOT_RECORDED));
    let m = metric("max_speed_mps", "Max speed", "m/s", None, Some(210.0));
    assert_eq!(m.note.as_deref(), Some(NOT_PREDICTED));
    let l = landing_error(Some((43.0, -78.8)), Some((43.01, -78.8)));
    assert!((l.distance_m.unwrap() - 1112.0).abs() <= 1.0, "{l:?}");
    assert_eq!(
        l.bearing_deg,
        Some(0.0),
        "the actual landing is north of the prediction"
    );
    let l = landing_error(Some((43.01, -78.8)), Some((43.0, -78.8)));
    assert_eq!(l.bearing_deg, Some(180.0));
    let l = landing_error(Some((43.0, -78.8)), None);
    assert_eq!(
        (l.distance_m, l.note.as_deref()),
        (None, Some(NOT_RECORDED))
    );
}

#[test]
fn stages_of_the_flight_against_its_actuals() {
    let a = flight(&summary(), Some(history()), vec![SEG.into()], span());
    assert_eq!((a.kind.as_str(), a.status.as_str()), ("flight", "compared"));
    assert_eq!(a.records_matched, 7);
    assert_eq!(a.time_zero_ms, Some(T0 + 300));
    assert_eq!(a.time_zero_label, "liftoff");
    let labels: Vec<&str> = a.stages.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "Pre-fill targets",
            "Post-fill estimate",
            "In flight #1",
            "In flight #41",
            "Post landing"
        ]
    );
    // The standing pre-fill target at launch is the newest one.
    let pre = &a.stages[0];
    assert_eq!(pre.created_ms, T0 - 1_800_000);
    assert_eq!(pre.metrics[0].error, Some(50.0));
    assert_eq!(pre.metrics[1].error, Some(10.0), "max speed 200 vs 210");
    assert_eq!(pre.detail, "for the target fill 6.20 kg");
    // In flight the error shrinks with seq; no speed is predicted there.
    let errors: Vec<f64> = a
        .refinements
        .iter()
        .map(|r| r.metrics[0].error.unwrap().abs())
        .collect();
    assert_eq!(errors, [200.0, 20.0, 2.0]);
    assert_eq!(a.refinements[0].t_s, Some(1.7));
    assert_eq!(
        a.refinements[0].metrics[1].note.as_deref(),
        Some(NOT_PREDICTED)
    );
    let post = a.stages.last().unwrap();
    assert_eq!(post.metrics[0].note.as_deref(), Some(NOT_PREDICTED));
    assert!(post.landing.distance_m.unwrap() < 15.0);
    assert_eq!(post.detail, "rocket GPS fix");
    // The chart: every record with an apogee; the actual is the reference.
    assert_eq!(a.apogee_chart.points.len(), 6);
    assert_eq!(a.apogee_chart.actual, Some(2100.0));
    assert!(a.apogee_chart.points[0].before_launch);
    assert!(!a.apogee_chart.points[5].before_launch);
    // The landing plot is around the actual landing.
    assert_eq!(a.landing_plot.reference, "actual landing");
    let actual = a.landing_plot.actual.as_ref().unwrap();
    assert_eq!((actual.east_m, actual.north_m), (0.0, 0.0));
    let pad = a.landing_plot.pad.as_ref().unwrap();
    assert!((pad.north_m + 1112.0).abs() < 2.0, "{pad:?}");
    assert_eq!(
        a.landing_plot.predicted.len(),
        6,
        "5 stages + 1 more refinement"
    );
}

#[test]
fn no_history_and_history_of_other_flights() {
    let a = flight(&summary(), None, vec![SEG.into()], span());
    assert_eq!(a.status, "no_history");
    assert!(a.stages.is_empty() && a.apogee_chart.points.is_empty());
    assert_eq!(
        a.actual.apogee_m,
        Some(2100.0),
        "the actuals are still shown"
    );
    let a = flight(&summary(), Some(Vec::new()), vec![SEG.into()], span());
    assert_eq!(a.status, "no_match");

    // History only of another recording file: nothing read for this one.
    let root = temp_root("accuracy-other");
    let path = crate::live_prediction::history_file(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: Vec<String> = [
        targets(T0 - 600_000, OTHER, 2000.0),
        in_flight(T0 + 2_000, 1, OTHER, 1900.0),
    ]
    .iter()
    .map(|r| r.to_string())
    .collect();
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    assert_eq!(read_history(&root, &[SEG.into()]), Some(Vec::new()));
    assert_eq!(read_history(&root, &[OTHER.into()]).unwrap().len(), 2);
    assert_eq!(
        read_history(&temp_root("accuracy-none"), &[SEG.into()]),
        None
    );

    // The same file, an earlier flight: its records stay out.
    let mut records = history();
    records.push(targets(T0 - 7_200_000, SEG, 1500.0));
    records.push(in_flight(T0 - 5_400_000, 1, SEG, 1400.0));
    records.push(post_landing(T0 - 5_000_000, SEG));
    // ... and the next flight's ground stage ends this one's post-landing.
    records.push(targets(T0 + 3_600_000, SEG, 2500.0));
    records.push(post_landing(T0 + 3_700_000, SEG));
    let a = flight(&summary(), Some(records), vec![SEG.into()], span());
    assert_eq!(a.records_matched, 7);
    assert!(
        a.stages
            .iter()
            .all(|r| r.metrics[0].predicted != Some(1500.0))
    );
}

#[test]
fn missing_actuals_are_not_recorded() {
    let mut s = summary();
    s.apogee = None;
    s.max_velocity = None;
    s.landing = None;
    let a = flight(&s, Some(history()), vec![SEG.into()], span());
    assert_eq!(a.status, "compared");
    for r in a.stages.iter().chain(&a.refinements) {
        for m in &r.metrics {
            assert_eq!(m.actual, None);
            assert_eq!(m.error, None);
            assert!(m.note.is_some(), "{m:?}");
        }
        assert_eq!(r.landing.distance_m, None);
    }
    assert_eq!(a.stages[0].metrics[0].note.as_deref(), Some(NOT_RECORDED));
    assert_eq!(a.apogee_chart.actual, None);
    assert_eq!(a.apogee_chart.actual_label, "actual apogee: not recorded");
    assert_eq!(
        a.landing_plot.reference, "pad",
        "no landing: around the pad"
    );
    assert!(a.landing_plot.actual.is_none());
    // No launch time at all: the records in the data's span, without t_s.
    s.launch_accepted_ms = None;
    s.t0_ms = None;
    s.liftoff_ms = None;
    let a = flight(&s, Some(history()), vec![SEG.into()], span());
    assert_eq!(a.records_matched, 7);
    assert!(a.stages.iter().all(|r| r.t_s.is_none()));
    assert!(a.apogee_chart.points.is_empty());
}

#[test]
fn a_test_fire_compares_the_motor() {
    let mut report = crate::burn_report::tests::real_fire_report();
    report.comparison = vec![comparison_row(
        "total_impulse_ns",
        "Total impulse",
        "N·s",
        Some(10_000.0),
        Some(9_500.0),
    )];
    report.measured_thrust_label = "Measured: load cells".into();
    let view = MotorView {
        report: Some(report),
        ..Default::default()
    };
    let a = review(
        Some("test_fire"),
        Some(&summary()),
        Some(&view),
        None,
        vec![],
        span(),
    )
    .unwrap();
    assert_eq!((a.kind.as_str(), a.status.as_str()), ("motor", "compared"));
    let m = a.motor.unwrap();
    assert_eq!(m.rows[0].error, Some(-500.0));
    assert_eq!(m.measured_label, "Measured: load cells");
    let a = review(
        Some("test_fire"),
        None,
        Some(&MotorView::default()),
        None,
        vec![],
        span(),
    )
    .unwrap();
    assert_eq!(a.status, "no_prediction");
    assert!(review(Some("normal"), None, None, None, vec![], span()).is_none());
    assert!(!compares_flight(Some("test_fire"), Some(&summary())));
}

#[tokio::test]
async fn flight_ids_of_each_source() {
    let root = temp_root("accuracy-ids");
    let rolling = Source::parse("rolling.segment_2027-01-15_07-00-00_000.db").unwrap();
    assert_eq!(flight_ids(&root, &rolling, &[]).await, [SEG]);
    let legacy = "groundstation_recording_2026-01-01_00-00-00_000.db";
    let source = Source::parse(legacy).unwrap();
    assert_eq!(flight_ids(&root, &source, &[]).await, [legacy]);
    let capture = Source::parse("event.launch.2027-01-15_08-00-00_flight.db").unwrap();
    assert_eq!(
        flight_ids(&root, &capture, &[OTHER.into(), SEG.into(), SEG.into()]).await,
        [OTHER, SEG],
        "a capture's source segments"
    );
}

/// A whole-recording review of a capture reads the history of its segments;
/// a custom window has none; the flight export carries it.
#[tokio::test]
async fn review_of_a_capture_reads_its_history() {
    let root = temp_root("accuracy-review");
    let name = "2027-01-15_08-00-00_flight";
    let folder = crate::flight_review::tests::sample_flight_capture(&root, name, "normal").await;
    let manifest_path = folder.join(crate::recording_store::MANIFEST_FILE);
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["source_segments"] = json!([SEG]);
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let path = crate::live_prediction::history_file(&root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: Vec<String> = history().iter().map(|r| r.to_string()).collect();
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let id = crate::recording_store::RecordingId::event_id(
        crate::recording_store::EventKind::Launch,
        name,
    );
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(folder.join(crate::recording_store::CAPTURE_FILE))
                .read_only(true),
        )
        .await
        .unwrap();
    let whole = super::super::load(&root, &id, &pool, &super::super::Range::default(), T0)
        .await
        .unwrap();
    let a = whole.review.prediction_accuracy.clone().unwrap();
    assert_eq!(a.status, "compared", "{a:?}");
    assert_eq!(a.flight_ids, [SEG]);
    assert_eq!(a.stages.len(), 5);
    assert!(a.actual.apogee_m.is_some() && a.actual.landing_lat_deg.is_some());
    let range = super::super::Range {
        from_ms: Some(T0 - 5_000),
        to_ms: Some(T0 + 60_000),
        raster: None,
    };
    let window = super::super::load(&root, &id, &pool, &range, T0)
        .await
        .unwrap();
    pool.close().await;
    assert!(window.review.prediction_accuracy.is_none());
    let json = serde_json::to_value(&window.review).unwrap();
    assert!(
        json.get("prediction_accuracy").is_none(),
        "left out, not null"
    );
    let (_, bytes) = super::super::flight_export_bytes(whole, T0, false)
        .await
        .unwrap();
    let files = super::super::zip::read(&bytes);
    let file = |n: &str| {
        files
            .iter()
            .find(|(f, _)| f == n)
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
    };
    assert!(
        file("prediction_accuracy.json")
            .unwrap()
            .contains("\"compared\"")
    );
    let csv = file("prediction_accuracy.csv").unwrap();
    assert_eq!(
        csv.lines().filter(|l| l.starts_with("refinement,")).count(),
        3
    );
    assert!(file("report.html").unwrap().contains("Prediction accuracy"));
    assert!(
        file("flight_summary.txt")
            .unwrap()
            .contains("In flight #41")
    );
    let window_bytes = super::super::flight_export_bytes(window, T0, false)
        .await
        .unwrap()
        .1;
    assert!(
        !super::super::zip::read(&window_bytes)
            .iter()
            .any(|(f, _)| f.starts_with("prediction_accuracy")),
        "a custom window's export is unchanged"
    );
}

fn trace_entry(seq: u64, t: i64, apogee: f64, half: f64, basis: &str) -> Value {
    json!({"seq": seq, "created_ms": t, "from_t_ms": t - 50, "apogee_m_agl": apogee,
        "low_m": apogee - half, "high_m": apogee + half, "basis": basis})
}

/// The live apogee per update (the records' `apogee_trace`, the last batch
/// in a trace-only record) against the actual 2100 m: the points, the
/// milestones, when it stayed within 5 % and 1 %, and how often the band held.
#[test]
fn the_live_apogee_convergence_against_the_actual_apogee() {
    let mut h = history();
    let mut first = in_flight(T0 + 1_000, 1, SEG, 2600.0);
    first["output"]["apogee_trace"] = json!([
        // On the pad, before liftoff: left out.
        trace_entry(0, T0 - 5_000, 2.0, 5.0, "measured"),
        trace_entry(1, T0 + 1_000, 2600.0, 400.0, "boost"),
        trace_entry(2, T0 + 2_000, 2300.0, 250.0, "boost"),
        trace_entry(3, T0 + 5_000, 2160.0, 120.0, "coast"),
    ]);
    let mut second = in_flight(T0 + 15_000, 20, SEG, 2120.0);
    second["output"]["apogee_trace"] = json!([
        trace_entry(4, T0 + 15_000, 2120.0, 30.0, "coast"),
        trace_entry(5, T0 + 22_000, 2105.0, 10.0, "coast"),
    ]);
    let tail = json!({"id": format!("lp-{}-in_flight-6", T0 + 40_000), "stage": "in_flight", "seq": 6,
        "created_ms": T0 + 40_000, "flight_id": SEG, "predicted": true,
        "output": {"trace_only": true, "apogee_trace": [trace_entry(6, T0 + 30_000, 2098.0, 6.0, "measured")]}});
    h.retain(|r| r["stage"] != "in_flight");
    h.extend([first, second, tail]);
    let a = flight(&summary(), Some(h), vec![SEG.into()], span());
    let c = &a.apogee_convergence;
    assert_eq!(c.updates, 6);
    assert_eq!(c.actual, Some(2100.0));
    assert!((c.confidence - 0.9).abs() < 1e-9);
    assert_eq!(c.x_label, "s from liftoff");
    let p = &c.points[0];
    assert_eq!((p.seq, p.t_s, p.basis.as_str()), (1, 0.65, "boost"));
    assert_eq!(
        (p.error_m, p.error_pct, p.band_held),
        (Some(-500.0), Some(-23.81), Some(false))
    );
    let ids: Vec<&str> = c.marks.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        ["first", "last_boost", "first_coast", "measured", "last"]
    );
    assert_eq!(c.marks[1].apogee_m, 2300.0);
    assert_eq!(c.marks[3].error_m, Some(2.0));
    // Within 5 % from the first coast update (2160 m, 2.9 %); within 1 % from
    // 2120 m (0.95 %); times on the data clock (from_t_ms).
    assert_eq!(c.within_5pct_from_s, Some(4.65));
    assert_eq!(c.within_1pct_from_s, Some(14.65));
    assert_eq!(c.band_held_share, Some(round(5.0 / 6.0, 3)));
    // The trace-only record is no refinement row.
    assert_eq!(a.refinements.len(), 2);
    // Without the actual: no errors, the line says why.
    let mut s = summary();
    s.apogee = None;
    let mut h2 = history();
    let mut only = in_flight(T0 + 1_000, 1, SEG, 2600.0);
    only["output"]["apogee_trace"] = json!([trace_entry(1, T0 + 1_000, 2600.0, 400.0, "boost")]);
    h2.retain(|r| r["stage"] != "in_flight");
    h2.push(only);
    let b = flight(&s, Some(h2), vec![SEG.into()], span());
    let c = &b.apogee_convergence;
    assert_eq!(c.points[0].error_m, None);
    assert_eq!((c.within_5pct_from_s, c.band_held_share), (None, None));
    assert!(c.actual_label.contains(NOT_RECORDED));
}
