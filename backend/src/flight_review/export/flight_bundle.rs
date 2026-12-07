//! The flight review bundle.

use super::*;
use crate::flight_review::accuracy::{LandingError, Metric, PredictionAccuracy};

// ------------------------------------------------------------------ flight

pub(crate) async fn flight_bundle(
    data: &Data,
    summary: &FlightSummary,
    mut prov: Provenance,
    raster_too: bool,
    accuracy: Option<&PredictionAccuracy>,
) -> Vec<u8> {
    // The prediction stages compared with this flight (whole-recording
    // exports with matched history only).
    let accuracy = accuracy.filter(|a| a.kind == "flight" && a.status == "compared");
    let series = super::super::flight::export_series(data);
    if series.simulated {
        prov.notes.push("Replayed flight (SIM_SAMPLE): the altitude, velocity, acceleration and GPS files hold the FC's replayed series, not the stand's sensors.".into());
    }
    let zero = summary.curve_zero_ms.or(prov.from_ms).or(data.first_ms());
    let zero_name = if summary.t0_ms.is_some() && summary.curve_zero_ms == summary.t0_ms {
        "T-0"
    } else {
        "the first sample / liftoff"
    };
    let mut zip = Zip::new(prov.generated_ms);
    let mut listed: Vec<(&str, &str)> = Vec::new();
    let lines = flight_lines(summary);
    let mut text = format!(
        "Flight summary — {}\n{}\n\n",
        prov.label,
        if summary.simulated {
            "SIMULATED DATA\n"
        } else {
            ""
        }
    );
    for (k, v) in &lines {
        let _ = writeln!(text, "{k:<28} {v}");
    }
    for note in &summary.notes {
        let _ = writeln!(text, "\nNote: {note}");
    }
    zip.add(
        "flight_summary.json",
        &serde_json::to_vec_pretty(
            &serde_json::json!({"format": "seds-gs-flight-export", "version": 1, "provenance": prov, "flight": summary}),
        )
        .unwrap_or_default(),
    );
    if let Some(a) = accuracy {
        text += &accuracy_text(a);
    }
    zip.add("flight_summary.txt", text.as_bytes());
    listed.push(("flight_summary.json", "the flight summary (JSON)"));
    listed.push(("flight_summary.txt", "the same, readable"));
    let mut events =
        String::from("event,network_ms,utc,t_plus_s,t_from_launch_s,altitude_m,source\n");
    for e in &summary.events {
        let _ = writeln!(
            events,
            "{},{},{},{},{},{},{}",
            csv_cell(&e.name),
            e.t_ms,
            utc(e.t_ms),
            e.t_plus_s.map_or(String::new(), |v| format!("{v:.2}")),
            e.t_launch_s.map_or(String::new(), |v| format!("{v:.2}")),
            e.altitude_m.map_or(String::new(), |v| format!("{v:.1}")),
            csv_cell(&e.source)
        );
    }
    zip.add("events.csv", events.as_bytes());
    if let Some(a) = accuracy {
        zip.add(
            "prediction_accuracy.json",
            &serde_json::to_vec_pretty(
                &serde_json::json!({"format": "seds-gs-prediction-accuracy", "version": 1, "prediction_accuracy": a}),
            )
            .unwrap_or_default(),
        );
        zip.add("prediction_accuracy.csv", accuracy_csv(a).as_bytes());
        listed.push((
            "prediction_accuracy.json",
            "the prediction stages against the flight (apogee, max speed, landing)",
        ));
        listed.push((
            "prediction_accuracy.csv",
            "the same, one row per prediction record",
        ));
    }
    listed.push((
        "events.csv",
        "events with times from T-0 and from Launch acceptance",
    ));
    let multi = |list: &[(String, Vec<(i64, f64)>)], unit: &str| -> String {
        let mut out = format!("# t_s from {zero_name}\nnetwork_ms,t_s,source,value_{unit}\n");
        let mut all: Vec<(i64, &str, f64)> = list
            .iter()
            .flat_map(|(n, pts)| pts.iter().map(move |(t, v)| (*t, n.as_str(), *v)))
            .collect();
        all.sort_by_key(|r| r.0);
        for (t, n, v) in all {
            let _ = writeln!(out, "{t},{},{},{v}", rel(t, zero), csv_cell(n));
        }
        out
    };
    zip.add("altitude.csv", multi(&series.altitude, "m").as_bytes());
    zip.add("velocity.csv", multi(&series.velocity, "mps").as_bytes());
    zip.add(
        "acceleration.csv",
        multi(
            &[(
                "Raw accelerometer magnitude".into(),
                series.acceleration.clone(),
            )],
            "mps2",
        )
        .as_bytes(),
    );
    let mut gps = format!("# t_s from {zero_name}\nnetwork_ms,t_s,lat,lon,alt_msl_m\n");
    for (t, lat, lon, alt) in &series.gps {
        // A no-fix point is an empty field, never 0, 0.
        let (lat, lon) = crate::geo_valid::export_coord(Some((*lat, *lon)), 7);
        let _ = writeln!(
            gps,
            "{t},{},{lat},{lon},{}",
            rel(*t, zero),
            alt.map_or(String::new(), |a| format!("{a:.1}"))
        );
    }
    zip.add("gps_track.csv", gps.as_bytes());
    listed.push(("altitude.csv", "FC Kalman and barometer altitude"));
    listed.push(("velocity.csv", "FC Kalman velocity, GS vehicle speed"));
    listed.push(("acceleration.csv", "raw accelerometer magnitude"));
    listed.push(("gps_track.csv", "GPS fixes"));
    let to_rel = |pts: &[(i64, f64)]| -> Vec<[f64; 2]> {
        pts.iter()
            .filter_map(|(t, v)| zero.map(|z| [(t - z) as f64 / 1000.0, *v]))
            .collect()
    };
    let alt_lines: Vec<(String, Vec<[f64; 2]>)> = series
        .altitude
        .iter()
        .map(|(n, p)| (n.clone(), to_rel(p)))
        .collect();
    let vel_lines: Vec<(String, Vec<[f64; 2]>)> = series
        .velocity
        .iter()
        .map(|(n, p)| (n.clone(), to_rel(p)))
        .collect();
    let markers: Vec<(f64, String)> = summary
        .events
        .iter()
        .filter(|e| !e.name.starts_with("Max velocity"))
        .filter_map(|e| zero.map(|z| ((e.t_ms - z) as f64 / 1000.0, e.name.clone())))
        .collect();
    let colors = [plot::BLUE, plot::GREY, plot::GREEN];
    let xlabel = format!("t (s) from {zero_name}");
    let charts = vec![
        Chart {
            file: "altitude.svg",
            title: "Altitude",
            xlabel: &xlabel,
            ylabel: "Altitude (m)",
            lines: alt_lines
                .iter()
                .enumerate()
                .map(|(i, (n, p))| Line {
                    label: n,
                    points: p,
                    color: colors[i % 3],
                    dashed: i > 0,
                })
                .collect(),
            markers: markers.clone(),
        },
        Chart {
            file: "velocity.svg",
            title: "Velocity",
            xlabel: &xlabel,
            ylabel: "Velocity (m/s)",
            lines: vel_lines
                .iter()
                .enumerate()
                .map(|(i, (n, p))| Line {
                    label: n,
                    points: p,
                    color: colors[i % 3],
                    dashed: i > 0,
                })
                .collect(),
            markers,
        },
    ];
    let mut svgs = Vec::new();
    for c in &charts {
        let svg = plot::chart(c.title, c.xlabel, c.ylabel, &c.lines, &c.markers);
        zip.add(&format!("plots/{}", c.file), svg.as_bytes());
        svgs.push((c.file.to_string(), svg));
    }
    listed.push((
        "plots/*.svg",
        "altitude and velocity with the events marked",
    ));
    let title = format!("Flight summary — {}", prov.label);
    if raster_too {
        match raster(&charts, &title, &lines, &[]).await {
            Ok(files) => {
                for (name, bytes) in &files {
                    zip.add(name, bytes);
                }
                if !files.is_empty() {
                    listed.push((
                        "plots/*.png, report.pdf",
                        "the charts as PNG and the report as PDF",
                    ));
                }
            }
            Err(error) => prov.notes.push(format!(
                "PNG/PDF not generated ({error}); the SVG charts and report.html carry the same."
            )),
        }
    } else {
        prov.notes.push("PNG/PDF not requested.".into());
    }
    let mut body = String::from(
        "<table><tr><th>Event</th><th>UTC</th><th>T+ (s)</th><th>From Launch (s)</th><th>Altitude (m)</th><th>Source</th></tr>",
    );
    for e in &summary.events {
        let _ = write!(
            body,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            html_escape(&e.name),
            utc(e.t_ms),
            e.t_plus_s.map_or("—".into(), |v| format!("{v:.2}")),
            e.t_launch_s.map_or("—".into(), |v| format!("{v:.2}")),
            e.altitude_m.map_or("—".into(), |v| format!("{v:.1}")),
            html_escape(&e.source)
        );
    }
    body += "</table>";
    for note in &summary.notes {
        let _ = write!(body, "<p>{}</p>", html_escape(note));
    }
    let mut sections = vec![("Events".to_string(), body)];
    if let Some(a) = accuracy {
        sections.push(("Prediction accuracy".into(), accuracy_html(a)));
    }
    listed.push(("report.html", "everything above in one page"));
    listed.push(("provenance.json", "where the data came from"));
    let names: Vec<String> = listed.iter().map(|(n, _)| n.to_string()).collect();
    zip.add(
        "report.html",
        html_report(
            &title,
            summary.simulated || prov.simulated,
            &prov,
            &lines,
            &sections,
            &svgs,
            &names,
        )
        .as_bytes(),
    );
    zip.add(
        "provenance.json",
        &serde_json::to_vec_pretty(&prov).unwrap_or_default(),
    );
    zip.add(
        "README.txt",
        readme("flight summary", &prov, &listed).as_bytes(),
    );
    zip.finish()
}

// ------------------------------------------------------------------ prediction accuracy

fn metric_cells(m: &Metric) -> [String; 4] {
    let n = |v: Option<f64>| v.map_or(String::new(), |v| format!("{v}"));
    [n(m.predicted), n(m.actual), n(m.error), n(m.error_pct)]
}

/// One row per record: the per-stage rows, then every in-flight refinement.
pub(crate) fn accuracy_csv(a: &PredictionAccuracy) -> String {
    let mut out = format!(
        "# t_s from {}; error = actual - predicted; landing distance/bearing from the predicted point to the actual landing; empty: not predicted / not recorded\n\
         table,record_id,stage,seq,created_ms,utc,t_s,detail,apogee_predicted_m,apogee_actual_m,apogee_error_m,apogee_error_pct,\
         max_speed_predicted_mps,max_speed_actual_mps,max_speed_error_mps,max_speed_error_pct,\
         landing_predicted_lat,landing_predicted_lon,landing_distance_m,landing_bearing_deg\n",
        a.time_zero_label
    );
    let tables = [("stage", &a.stages), ("refinement", &a.refinements)];
    for (table, rows) in tables {
        for r in rows.iter() {
            let metric = |id: &str| {
                r.metrics
                    .iter()
                    .find(|m| m.id == id)
                    .map(metric_cells)
                    .unwrap_or_default()
            };
            let n = |v: Option<f64>| v.map_or(String::new(), |v| format!("{v}"));
            let _ = writeln!(
                out,
                "{table},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                csv_cell(&r.record_id),
                r.stage,
                r.seq.map_or(String::new(), |s| s.to_string()),
                r.created_ms,
                utc(r.created_ms),
                n(r.t_s),
                csv_cell(&r.detail),
                metric("apogee_m").join(","),
                metric("max_speed_mps").join(","),
                n(r.landing.predicted_lat_deg),
                n(r.landing.predicted_lon_deg),
                n(r.landing.distance_m),
                n(r.landing.bearing_deg),
            );
        }
    }
    out
}

fn shown(m: &Metric) -> String {
    match (m.predicted, m.actual, m.error) {
        (Some(p), Some(a), Some(e)) => format!(
            "{p} → {a} {} ({e:+} {}{})",
            m.unit,
            m.unit,
            m.error_pct
                .map_or(String::new(), |pct| format!(", {pct:+}%"))
        ),
        (Some(p), None, _) => format!(
            "{p} {} (actual {})",
            m.unit,
            m.note.as_deref().unwrap_or("")
        ),
        _ => m.note.clone().unwrap_or_default(),
    }
}

fn landing_shown(l: &LandingError) -> String {
    match (l.distance_m, l.bearing_deg) {
        (Some(d), Some(b)) => format!("{d} m at {b}°"),
        _ => l.note.clone().unwrap_or_default(),
    }
}

/// The readable lines appended to `flight_summary.txt`.
pub(crate) fn accuracy_text(a: &PredictionAccuracy) -> String {
    let mut out = format!("\n{}\n{}\n", a.title, a.status_label);
    for r in a.stages.iter().chain(a.refinements.iter()) {
        let t = r.t_s.map_or(String::new(), |t| format!(" (t {t:+.1} s)"));
        let _ = writeln!(out, "{}{}", r.label, t);
        for m in &r.metrics {
            let _ = writeln!(out, "  {:<26} {}", m.label, shown(m));
        }
        let _ = writeln!(
            out,
            "  {:<26} {}",
            "Landing miss",
            landing_shown(&r.landing)
        );
    }
    for note in &a.notes {
        let _ = writeln!(out, "Note: {note}");
    }
    out
}

/// The report's section: the per-stage table and the in-flight refinements.
pub(crate) fn accuracy_html(a: &PredictionAccuracy) -> String {
    let mut h = format!("<p>{}</p>", html_escape(&a.status_label));
    for (title, rows) in [
        ("Per stage", &a.stages),
        ("In-flight refinements", &a.refinements),
    ] {
        if rows.is_empty() {
            continue;
        }
        let _ = write!(
            h,
            "<h3>{title}</h3><table><tr><th>Stage</th><th>UTC</th><th>t (s from {})</th>",
            html_escape(&a.time_zero_label)
        );
        for c in &a.columns {
            let _ = write!(
                h,
                "<th>{} ({})</th>",
                html_escape(&c.label),
                html_escape(&c.unit)
            );
        }
        h += "<th>Landing miss</th></tr>";
        for r in rows.iter() {
            let _ = write!(
                h,
                "<tr><td>{}{}</td><td>{}</td><td>{}</td>",
                html_escape(&r.label),
                if r.detail.is_empty() {
                    String::new()
                } else {
                    format!("<br>{}", html_escape(&r.detail))
                },
                utc(r.created_ms),
                r.t_s.map_or("—".into(), |t| format!("{t:.1}"))
            );
            for c in &a.columns {
                let cell = r
                    .metrics
                    .iter()
                    .find(|m| m.id == c.id)
                    .map(shown)
                    .unwrap_or_default();
                let _ = write!(h, "<td>{}</td>", html_escape(&cell));
            }
            let _ = write!(
                h,
                "<td>{}</td></tr>",
                html_escape(&landing_shown(&r.landing))
            );
        }
        h += "</table>";
    }
    for note in &a.notes {
        let _ = write!(h, "<p>{}</p>", html_escape(note));
    }
    h
}
