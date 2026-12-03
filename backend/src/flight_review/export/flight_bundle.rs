//! The flight review bundle.

use super::*;

// ------------------------------------------------------------------ flight

pub(crate) async fn flight_bundle(
    data: &Data,
    summary: &FlightSummary,
    mut prov: Provenance,
    raster_too: bool,
) -> Vec<u8> {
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
        let _ = writeln!(
            gps,
            "{t},{},{lat:.7},{lon:.7},{}",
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
            &[("Events".into(), body)],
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
