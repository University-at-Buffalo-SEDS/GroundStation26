//! HTML report, README, merged rows and motor bundles.

use super::*;

// ------------------------------------------------------------------ HTML

pub(super) fn html_report(
    title: &str,
    simulated: bool,
    prov: &Provenance,
    lines: &[(String, String)],
    sections: &[(String, String)],
    charts: &[(String, String)],
    files: &[String],
) -> String {
    let mut h = String::new();
    let _ = write!(
        h,
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title><style>\
         body{{font-family:sans-serif;margin:24px;color:#111827;max-width:1000px}}\
         table{{border-collapse:collapse;margin:8px 0 16px}}td,th{{border:1px solid #d1d5db;padding:4px 8px;text-align:left;vertical-align:top}}\
         th{{background:#f3f4f6}}.sim{{background:#7f1d1d;color:#fff;padding:8px 12px;font-weight:bold;border-radius:6px}}\
         svg{{max-width:100%;height:auto;border:1px solid #e5e7eb;margin:8px 0}}code{{background:#f3f4f6;padding:1px 4px}}</style></head><body>\
         <h1>{}</h1>",
        html_escape(title),
        html_escape(title)
    );
    if simulated {
        h += "<p class=\"sim\">SIMULATED DATA: a simulated data source (simulated firmware or flight sim) or the integrated ground test's replayed flight. Not a measurement.</p>";
    }
    h += "<h2>Summary</h2><table>";
    for (k, v) in lines {
        let _ = write!(
            h,
            "<tr><th>{}</th><td>{}</td></tr>",
            html_escape(k),
            html_escape(v)
        );
    }
    h += "</table>";
    for (heading, body) in sections {
        let _ = write!(h, "<h2>{}</h2>{body}", html_escape(heading));
    }
    h += "<h2>Charts</h2>";
    for (name, svg) in charts {
        let _ = write!(
            h,
            "<figure>{svg}<figcaption><code>plots/{}</code></figcaption></figure>",
            html_escape(name)
        );
    }
    h += "<h2>Provenance</h2><table>";
    let p = serde_json::to_value(prov).unwrap_or_default();
    if let Some(map) = p.as_object() {
        for (k, v) in map {
            let text = match v {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let text = if (k == "from_ms" || k == "to_ms" || k == "generated_ms") && v.is_i64() {
                format!("{text} ({})", utc(v.as_i64().unwrap_or_default()))
            } else {
                text
            };
            let _ = write!(
                h,
                "<tr><th>{}</th><td>{}</td></tr>",
                html_escape(k),
                html_escape(&text)
            );
        }
    }
    h += "</table><h2>Files</h2><ul>";
    for f in files {
        let _ = write!(h, "<li><code>{}</code></li>", html_escape(f));
    }
    h += "</ul></body></html>\n";
    h
}
pub(super) fn readme(kind: &str, prov: &Provenance, files: &[(&str, &str)]) -> String {
    let mut s = format!(
        "UB SEDS ground station — {kind} export\n\nSource: {} ({})\nLabel: {}\nMode: {}{}\nRange: {} .. {}\nGenerated: {}\n\n",
        prov.source_id,
        prov.source_kind,
        prov.label,
        prov.mode.as_deref().unwrap_or("unknown"),
        if prov.simulated {
            " — SIMULATED DATA"
        } else {
            ""
        },
        prov.from_ms.map_or("start".into(), utc),
        prov.to_ms.map_or("end".into(), utc),
        utc(prov.generated_ms),
    );
    s += "Times: network_ms is UTC milliseconds on network time (the DAQ SD file's network-time rows and the station's source timestamps share it); t_s is seconds from the reference named in each file's header comment.\n\nFiles:\n";
    for (name, what) in files {
        let _ = writeln!(s, "  {name:<28} {what}");
    }
    for note in &prov.notes {
        let _ = writeln!(s, "\nNote: {note}");
    }
    s
}
pub(super) fn row_values_csv(row: &Row) -> String {
    row.values
        .iter()
        .map(|v| match v {
            Some(v) if v.is_infinite() => crate::over_range::csv_marker(*v < 0.0).to_string(),
            Some(v) => format!("{v}"),
            None => String::new(),
        })
        .collect::<Vec<_>>()
        .join(",")
}
// ------------------------------------------------------------------ motor

pub(super) fn merged(data: &Data, extra_daq: &[(Channel, Sample)]) -> crate::burn_report::Inputs {
    super::super::motor::inputs(data, extra_daq.to_vec())
}
pub(super) fn source_name(source: Source) -> &'static str {
    match source {
        Source::DaqSd | Source::DaqSdVolts => "daq_sd",
        Source::GsTelemetry => "gs_telemetry",
        Source::HtfpSd => "htfp_sd",
        Source::HtfpLive => "htfp_live",
    }
}
pub(crate) async fn motor_bundle(
    data: &Data,
    extra_daq: &[(Channel, Sample)],
    view: &MotorView,
    mut prov: Provenance,
    raster_too: bool,
    oscillation: Option<&crate::flight_review::oscillation::Analysis>,
) -> Vec<u8> {
    let zero = view.ignition_ms.or(prov.from_ms).or(data.first_ms());
    let zero_name = if view.ignition_ms.is_some() {
        "the ignition reference"
    } else {
        "the range start"
    };
    let inputs = merged(data, extra_daq);
    prov.daq_sd_rows = inputs
        .channels
        .values()
        .flatten()
        .filter(|s| s.source == Source::DaqSd)
        .count()
        + data
            .rows
            .iter()
            .filter(|r| r.sender == "DAQ_SD" || r.data_type.starts_with("DAQ_SD_"))
            .filter(|r| Channel::ALL.iter().all(|c| c.gs_type().0 != r.data_type))
            .count();
    let mut zip = Zip::new(prov.generated_ms);
    let mut listed: Vec<(&str, &str)> = Vec::new();
    let header = |what: &str| {
        format!(
            "# {what}; t_s from {zero_name}{}\n",
            zero.map_or(String::new(), |z| format!(" ({})", utc(z)))
        )
    };
    // Calibrated, merged channels.
    let channel_csv = |channels: &[Channel], unit: &str| -> String {
        let mut rows: Vec<(i64, &'static str, f64, Source)> = Vec::new();
        for c in channels {
            for s in inputs.channels.get(c).map(Vec::as_slice).unwrap_or(&[]) {
                rows.push((s.t_ms, channel_key(*c), s.value, s.source));
            }
        }
        rows.sort_by_key(|r| r.0);
        let mut out = format!("network_ms,t_s,channel,value_{unit},source\n");
        for (t, c, v, s) in rows {
            let _ = writeln!(out, "{t},{},{c},{v},{}", rel(t, zero), source_name(s));
        }
        out
    };
    let raw_csv = |types: &[&str]| -> String {
        let mut out = String::from("network_ms,t_s,sender,data_type,values...\n");
        for r in data
            .rows
            .iter()
            .filter(|r| types.contains(&r.data_type.as_str()) && r.sender != "DAQ_SD")
        {
            let _ = writeln!(
                out,
                "{},{},{},{},{}",
                r.t_ms,
                rel(r.t_ms, zero),
                csv_cell(&r.sender),
                r.data_type,
                row_values_csv(r)
            );
        }
        out
    };
    let summary = motor_lines(view);
    let mut text = format!(
        "Motor summary — {}\n{}\n\n",
        prov.label,
        if view.simulated {
            "SIMULATED DATA\n"
        } else {
            ""
        }
    );
    for (k, v) in &summary {
        let _ = writeln!(text, "{k:<28} {v}");
    }
    if let Some(r) = &view.report
        && !r.quality_flags.is_empty()
    {
        text += "\nQuality flags:\n";
        for f in &r.quality_flags {
            let _ = writeln!(text, "  [{}] {}: {}", f.severity, f.code, f.message);
        }
    }
    let json = serde_json::json!({
        "format": "seds-gs-motor-export", "version": 1,
        "provenance": prov, "motor": view,
    });
    zip.add(
        "motor_summary.json",
        &serde_json::to_vec_pretty(&json).unwrap_or_default(),
    );
    zip.add("motor_summary.txt", text.as_bytes());
    listed.push((
        "motor_summary.json",
        "burn report values, prediction, window, sources (JSON)",
    ));
    listed.push(("motor_summary.txt", "the same, readable"));
    let curve: &[[f64; 2]] = view.report.as_ref().map_or(&[], |r| r.curve.as_slice());
    let mut thrust = header("thrust = KG1000 + KG50 unloading, burn report curve");
    thrust += "t_s,thrust_n\n";
    for [t, f] in curve {
        let _ = writeln!(thrust, "{t:.3},{f:.1}");
    }
    zip.add("thrust_curve.csv", thrust.as_bytes());
    listed.push(("thrust_curve.csv", "thrust curve (t from ignition, N)"));
    // The live 1000 kg + KG50 unloading load, from the merged cells (DAQ SD
    // preferred), with the same definition as the live derived row.
    let cell = |c: Channel| -> Vec<(i64, f64)> {
        inputs
            .channels
            .get(&c)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .map(|s| (s.t_ms, s.value))
            .collect()
    };
    let mut load = header(
        "load_kg = KG1000 + max(0, KG50_ref - KG50); KG50_ref = median KG50 over T0-3.0..T0-0.2 s \
         from T0-0.2 s to T0+20 s, else 0 (tare); T0 = the ignition reference",
    );
    load += "network_ms,t_s,load_kg\n";
    for (t, v) in crate::thrust_load::series(
        &cell(Channel::Kg1000),
        &cell(Channel::Kg50),
        view.ignition_ms,
    ) {
        let _ = writeln!(load, "{t},{},{v}", rel(t, zero));
    }
    zip.add("load_with_kg50_unloading.csv", load.as_bytes());
    listed.push((
        "load_with_kg50_unloading.csv",
        "1000 kg load including the KG50 unloading (kg), as shown live",
    ));
    if let Some(p) = view.predicted.as_ref().filter(|p| !p.curve.is_empty()) {
        let with_pressures =
            p.tank_psi.len() == p.curve.len() && p.chamber_psi.len() == p.curve.len();
        let mut csv = if with_pressures {
            format!(
                "# predicted: {}\nt_s,thrust_n,tank_psig,chamber_psig\n",
                p.label
            )
        } else {
            format!("# predicted: {}\nt_s,thrust_n\n", p.label)
        };
        for (i, [t, f]) in p.curve.iter().enumerate() {
            if with_pressures {
                let _ = writeln!(
                    csv,
                    "{t:.3},{f:.1},{:.1},{:.1}",
                    p.tank_psi[i][1], p.chamber_psi[i][1]
                );
            } else {
                let _ = writeln!(csv, "{t:.3},{f:.1}");
            }
        }
        zip.add("predicted_thrust_curve.csv", csv.as_bytes());
        listed.push(("predicted_thrust_curve.csv", "predicted thrust curve"));
    }
    let files: [(&str, String, &str); 9] = [
        (
            "loadcells_calibrated.csv",
            header("KG1000/KG50 calibrated (station calibration as recorded), DAQ SD preferred")
                + &channel_csv(&[Channel::Kg1000, Channel::Kg50], "kg"),
            "KG1000 + KG50 kg, DAQ SD merged, source per sample",
        ),
        (
            "loadcells_raw.csv",
            header("load-cell pin volts as recorded")
                + &raw_csv(&[
                    "KG1000",
                    "KG50",
                    "DAQ_KG50_SELECTED",
                    "DAQ_LOADCELL_CHAMBER",
                    "DAQ_KG1000_SELECTED",
                ]),
            "KG1000/KG50 raw pin volts",
        ),
        (
            "chamber_pt.csv",
            header("chamber pressure psig, DAQ SD preferred")
                + &channel_csv(&[Channel::Chamber], "psi"),
            "chamber PT psi, merged",
        ),
        (
            "chamber_pt_raw.csv",
            header("chamber PT connector volts") + &raw_csv(&["COMBUSTION_CHAMBER_VOLTAGE"]),
            "chamber PT volts",
        ),
        (
            "tank_pt.csv",
            header("ox tank pressure psi (station calibration)")
                + &channel_csv(&[Channel::Tank], "psi"),
            "ox tank PT psi, merged",
        ),
        (
            "tank_pt_raw.csv",
            header("ox tank PT as sent by the valve board") + &raw_csv(&["OX_TANK_PRESSURE"]),
            "ox tank PT raw",
        ),
        (
            "temperatures.csv",
            header("every temperature type in the range")
                + &{
                    let types: Vec<&str> = {
                        let mut t: Vec<&str> = data
                            .rows
                            .iter()
                            .filter(|r| r.data_type.contains("TEMP"))
                            .map(|r| r.data_type.as_str())
                            .collect();
                        t.sort();
                        t.dedup();
                        t
                    };
                    raw_csv(&types)
                },
            "temperatures",
        ),
        (
            "valve_events.csv",
            header("valve state changes")
                + &{
                    let names = crate::raw_stream::schema("VALVE_STATE").0;
                    let mut out = String::from("network_ms,t_s,sender,valve,state\n");
                    let mut last: std::collections::HashMap<(String, usize), Option<f64>> =
                        Default::default();
                    for r in data.rows.iter().filter(|r| r.data_type == "VALVE_STATE") {
                        for (i, v) in r.values.iter().enumerate() {
                            let key = (r.sender.clone(), i);
                            if last.get(&key) != Some(v) {
                                if last.contains_key(&key) || v.is_some_and(|v| v != 0.0) {
                                    let state = v.map_or("unknown".to_string(), |v| {
                                        if v != 0.0 {
                                            "on/open".into()
                                        } else {
                                            "off/closed".into()
                                        }
                                    });
                                    let _ = writeln!(
                                        out,
                                        "{},{},{},{},{state}",
                                        r.t_ms,
                                        rel(r.t_ms, zero),
                                        csv_cell(&r.sender),
                                        names.get(i).copied().unwrap_or("valve")
                                    );
                                }
                                last.insert(key, *v);
                            }
                        }
                    }
                    out
                },
            "valve open/close events",
        ),
        (
            "daq_sd.csv",
            header("DAQ SD rows of a merged source (sender DAQ_SD / DAQ_SD_* types)")
                + &{
                    let mut out = String::from("network_ms,t_s,data_type,values...\n");
                    for r in data
                        .rows
                        .iter()
                        .filter(|r| r.sender == "DAQ_SD" || r.data_type.starts_with("DAQ_SD_"))
                    {
                        let _ = writeln!(
                            out,
                            "{},{},{},{}",
                            r.t_ms,
                            rel(r.t_ms, zero),
                            r.data_type,
                            row_values_csv(r)
                        );
                    }
                    out
                },
            "every DAQ SD row in the range (merged sources)",
        ),
    ];
    for (name, body, what) in &files {
        zip.add(name, body.as_bytes());
        listed.push((name, what));
    }
    if let Some(a) = oscillation {
        zip.add(
            "loadcell_oscillation.csv",
            crate::flight_review::oscillation::csv(a).as_bytes(),
        );
        zip.add(
            "loadcell_oscillation.json",
            &serde_json::to_vec_pretty(a).unwrap_or_default(),
        );
        listed.push((
            "loadcell_oscillation.csv",
            "load-cell spectrum, peaks, the saved filter, raw vs filtered (filtered is derived; raw is unchanged)",
        ));
        listed.push((
            "loadcell_oscillation.json",
            "the same oscillation review as the station serves it",
        ));
    }
    // Charts.
    let rel_series = |c: Channel| -> Vec<[f64; 2]> {
        inputs
            .channels
            .get(&c)
            .map(|v| {
                let mut v: Vec<[f64; 2]> = v
                    .iter()
                    .filter_map(|s| zero.map(|z| [(s.t_ms - z) as f64 / 1000.0, s.value]))
                    .collect();
                v.sort_by(|a, b| a[0].total_cmp(&b[0]));
                v
            })
            .unwrap_or_default()
    };
    let (kg1000, kg50, chamber, tank) = (
        rel_series(Channel::Kg1000),
        rel_series(Channel::Kg50),
        rel_series(Channel::Chamber),
        rel_series(Channel::Tank),
    );
    let predicted: &[[f64; 2]] = view.predicted.as_ref().map_or(&[], |p| p.curve.as_slice());
    let mut markers: Vec<(f64, String)> = vec![(0.0, "ignition".into())];
    if let Some(r) = &view.report {
        markers.push((r.burn_end_s, "burn end".into()));
        if let Some(t) = r.phases.as_ref().and_then(|p| p.transition_s) {
            markers.push((t, "liquid → vapour".into()));
        }
    }
    let xlabel = format!("t (s) from {zero_name}");
    let charts = vec![
        Chart {
            file: "thrust.svg",
            title: "Thrust (KG1000 + KG50 unloading)",
            xlabel: &xlabel,
            ylabel: "Thrust (N)",
            lines: vec![
                Line {
                    label: "measured",
                    points: curve,
                    color: plot::BLUE,
                    dashed: false,
                },
                Line {
                    label: "predicted",
                    points: predicted,
                    color: plot::ORANGE,
                    dashed: true,
                },
            ],
            markers: markers.clone(),
        },
        Chart {
            file: "chamber_pressure.svg",
            title: "Chamber pressure",
            xlabel: &xlabel,
            ylabel: "Pc (psig)",
            lines: vec![Line {
                label: "chamber PT",
                points: &chamber,
                color: plot::RED,
                dashed: false,
            }],
            markers: markers.clone(),
        },
        Chart {
            file: "tank_pressure.svg",
            title: "Ox tank pressure",
            xlabel: &xlabel,
            ylabel: "Tank P (psi)",
            lines: vec![Line {
                label: "tank PT",
                points: &tank,
                color: plot::GREEN,
                dashed: false,
            }],
            markers: markers.clone(),
        },
        Chart {
            file: "mass.svg",
            title: "Load cells",
            xlabel: &xlabel,
            ylabel: "Mass (kg)",
            lines: vec![
                Line {
                    label: "KG1000",
                    points: &kg1000,
                    color: plot::BLUE,
                    dashed: false,
                },
                Line {
                    label: "KG50",
                    points: &kg50,
                    color: plot::ORANGE,
                    dashed: false,
                },
            ],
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
        "thrust, chamber pressure, tank pressure, load cells",
    ));
    let title = format!("Motor data — {}", prov.label);
    let flags: Vec<(String, String)> = view
        .report
        .iter()
        .flat_map(|r| {
            r.quality_flags
                .iter()
                .map(|f| (format!("[{}] {}", f.severity, f.code), f.message.clone()))
        })
        .collect();
    if raster_too {
        match raster(&charts, &title, &summary, &flags).await {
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
    let mut sections = Vec::new();
    if !flags.is_empty() {
        let mut body = String::from("<table><tr><th>Flag</th><th>Meaning</th></tr>");
        for (k, v) in &flags {
            let _ = write!(
                body,
                "<tr><td>{}</td><td>{}</td></tr>",
                html_escape(k),
                html_escape(v)
            );
        }
        body += "</table>";
        sections.push(("Quality flags".to_string(), body));
    }
    if let Some(a) = oscillation {
        sections.push((
            "Load-cell oscillation".to_string(),
            crate::flight_review::oscillation::html_section(a),
        ));
    }
    listed.push(("report.html", "everything above in one page"));
    listed.push(("provenance.json", "where the data came from"));
    let names: Vec<String> = listed.iter().map(|(n, _)| n.to_string()).collect();
    zip.add(
        "report.html",
        html_report(
            &title,
            view.simulated || prov.simulated,
            &prov,
            &summary,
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
        readme("motor data", &prov, &listed).as_bytes(),
    );
    zip.finish()
}
