//! Motor and flight export bundles (one ZIP each).
//!
//! Motor bundle (`motor-<label>.zip`):
//! - `README.txt`, `provenance.json`;
//! - `motor_summary.json` (the burn report, the prediction, the window) and
//!   `motor_summary.txt` (the same, readable);
//! - `thrust_curve.csv` (+ `predicted_thrust_curve.csv`),
//!   `load_with_kg50_unloading.csv`;
//! - `loadcells_calibrated.csv` (KG1000/KG50 kg, DAQ SD merged in, source per
//!   sample), `loadcells_raw.csv` (pin volts), `chamber_pt.csv`,
//!   `chamber_pt_raw.csv`, `tank_pt.csv`, `tank_pt_raw.csv`,
//!   `temperatures.csv`, `valve_events.csv`, `daq_sd.csv` (every DAQ SD row a
//!   merged source holds);
//! - `plots/*.svg` (thrust, chamber pressure, tank pressure, mass), and
//!   `plots/*.png` + `report.pdf` when the report Python has matplotlib;
//! - `report.html`: everything above in one page, the charts inline.
//!
//! Flight bundle (`flight-<label>.zip`): `flight_summary.json/.txt`,
//! `events.csv`, `altitude.csv`, `velocity.csv`, `acceleration.csv`,
//! `gps_track.csv`, `plots/altitude.svg`, `plots/velocity.svg` (+ PNG/PDF),
//! `report.html`, `README.txt`, `provenance.json`.
//!
//! Times: `network_ms` (UTC ms on network time) and `t_s` (seconds from the
//! ignition reference / T-0, else from the range start).
use super::data::{Data, Row};
use super::flight::FlightSummary;
use super::motor::{MotorView, channel_key};
use super::plot::{self, Line};
use super::zip::Zip;
use crate::burn_report::merge::{Channel, Sample, Source};
use serde::Serialize;
use std::fmt::Write as _;

mod flight_bundle;
mod report;
pub(crate) use flight_bundle::*;
pub(crate) use report::*;

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Provenance {
    pub source_id: String,
    pub source_kind: String,
    pub label: String,
    pub mode: Option<String>,
    pub data_provenance: Option<String>,
    pub simulated: bool,
    pub integrated_ground_test: bool,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub generated_ms: i64,
    pub station_software: String,
    pub telemetry_rows: usize,
    pub daq_sd_rows: usize,
    pub notes: Vec<String>,
}

fn utc(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| ms.to_string())
}

fn opt(v: Option<f64>, digits: usize, unit: &str) -> String {
    v.map_or("—".into(), |v| {
        format!("{v:.digits$} {unit}").trim_end().to_owned()
    })
}

pub(crate) fn csv_cell(text: &str) -> String {
    if text.contains([',', '"', '\n']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The file-name-safe stem of a label.
pub(crate) fn file_stem(label: &str) -> String {
    let s: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let s = s
        .split('_')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if s.is_empty() {
        "export".into()
    } else {
        s.chars().take(80).collect()
    }
}

// ------------------------------------------------------------------ summaries

/// Readable rows of the motor values (the dashboard section shows the same).
/// The burn phase rows (`burn_report/phases.rs`).
pub(crate) fn phase_lines(r: &crate::burn_report::BurnReport) -> Vec<(String, String)> {
    let Some(p) = &r.phases else {
        return vec![("Burn phases".into(), "not computed".into())];
    };
    let Some(tr) = p.transition_s else {
        return vec![(
            "Burn phases".into(),
            format!("no liquid→vapour transition found ({})", p.notes.join("; ")),
        )];
    };
    let mut rows = vec![
        (
            "Liquid → vapour".into(),
            format!(
                "T{tr:+.2} s ± {:.2} s, {} confidence ({}){}",
                p.transition_sigma_s.unwrap_or_default(),
                p.confidence_label,
                p.evidence
                    .iter()
                    .filter(|e| e.used)
                    .map(|e| e.channel.as_str())
                    .collect::<Vec<_>>()
                    .join(" + "),
                p.tank_psi_at_transition
                    .map_or(String::new(), |v| format!(", tank {v:.0} psi"))
            ),
        ),
        (
            "Burn time total / liquid / vapour".into(),
            format!(
                "{} / {} / {}",
                opt(p.total_burn_s, 2, "s"),
                opt(p.liquid_burn_s, 2, "s"),
                opt(p.vapor_burn_s, 2, "s")
            ),
        ),
    ];
    if p.liquid_impulse_ns.is_some() {
        rows.push((
            "Impulse liquid / vapour".into(),
            format!(
                "{} / {}{}",
                opt(p.liquid_impulse_ns, 0, "N·s"),
                opt(p.vapor_impulse_ns, 0, "N·s"),
                p.liquid_impulse_fraction
                    .map_or(String::new(), |f| format!(" ({:.0} % liquid)", f * 100.0))
            ),
        ));
        rows.push((
            "Average thrust liquid / vapour".into(),
            format!(
                "{} / {}",
                opt(p.liquid_avg_thrust_n, 0, "N"),
                opt(p.vapor_avg_thrust_n, 0, "N")
            ),
        ));
    }
    if let Some(t) = p.tank_empty_s {
        rows.push(("Tank empty".into(), format!("T{t:+.2} s")));
    }
    rows
}

pub(crate) fn motor_lines(view: &MotorView) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let Some(r) = &view.report else {
        rows.push((
            "Burn report".into(),
            view.reason.clone().unwrap_or_else(|| "none".into()),
        ));
        return rows;
    };
    let status = format!("{:?}", r.status).to_uppercase();
    rows.push((
        "Report".into(),
        format!(
            "{status}{} ({})",
            if view.simulated { ", SIMULATED" } else { "" },
            view.report_origin
        ),
    ));
    rows.push((
        "Ignition reference".into(),
        format!(
            "{} ({})",
            utc(r.ignition_ms),
            r.ignition_source.replace('_', " ")
        ),
    ));
    rows.push((
        "Total impulse".into(),
        format!("{:.0} ± {:.0} N·s", r.total_impulse_ns, r.impulse_sigma_ns),
    ));
    rows.push((
        "Burn time (5 % of peak)".into(),
        format!("{:.2} s", r.burn_time_s),
    ));
    rows.push((
        "Peak / average thrust".into(),
        format!("{:.0} N / {:.0} N", r.peak_thrust_n, r.average_thrust_n),
    ));
    rows.push(("Effective Isp".into(), opt(r.isp_s, 0, "s")));
    rows.push((
        "Fill at ignition (KG50)".into(),
        opt(r.fill_at_ignition_kg, 2, "kg"),
    ));
    rows.push((
        "Propellant consumed".into(),
        opt(r.propellant_consumed_kg, 2, "kg"),
    ));
    rows.push((
        "Oxidizer (N2O) / fuel".into(),
        format!(
            "{} / {}",
            opt(r.oxidizer_kg, 2, "kg"),
            opt(r.fuel_kg, 2, "kg")
        ),
    ));
    rows.push((
        "O/F".into(),
        r.of_ratio.map_or("not derivable".into(), |v| {
            format!("{v:.2} (all loaded N2O taken as expelled)")
        }),
    ));
    rows.push((
        "Chamber pressure".into(),
        match &r.chamber {
            Some(c) if c.valid => {
                format!("peak {:.0} psi, average {:.0} psi", c.peak_psi, c.mean_psi)
            }
            Some(_) => "not valid (no pressure rise)".into(),
            None => "no chamber PT data".into(),
        },
    ));
    rows.push((
        "Tank pressure start / end / max".into(),
        format!(
            "{} / {} / {}",
            opt(r.tank_psi_at_ignition, 0, "psi"),
            opt(r.tank_psi_end, 0, "psi"),
            opt(r.tank_psi_max, 0, "psi")
        ),
    ));
    rows.extend(phase_lines(r));
    let e = &r.environment;
    rows.push((
        "N2O at ignition".into(),
        format!(
            "{}{}",
            opt(e.n2o_temp_c, 1, "°C"),
            e.n2o_temp_source
                .as_deref()
                .map_or(String::new(), |s| format!(" ({s})"))
        ),
    ));
    rows.push((
        "Ambient".into(),
        if e.ambient_c.is_none() && e.ambient_pa.is_none() {
            "not recorded".into()
        } else {
            format!(
                "{}, {}{}",
                opt(e.ambient_c, 1, "°C"),
                opt(e.ambient_pa.map(|p| p / 1000.0), 1, "kPa"),
                e.ambient_source
                    .as_deref()
                    .map_or(String::new(), |s| format!(" ({s})"))
            )
        },
    ));
    rows.push((
        "Impulse terms".into(),
        format!(
            "KG1000 {:.0} N·s, KG50 unloading {:.0} N·s, startup bridge {:.0} N·s",
            r.kg1000_impulse_ns, r.kg50_term_ns, r.startup_fill_impulse_ns
        ),
    ));
    rows.push((
        "Data".into(),
        format!(
            "DAQ SD {} ({} rows), GS telemetry {} ({} rows)",
            if r.coverage.daq_sd { "yes" } else { "no" },
            r.coverage.daq_rows,
            if r.coverage.gs_telemetry { "yes" } else { "no" },
            r.coverage.gs_rows
        ),
    ));
    if let Some(p) = &view.predicted {
        rows.push((
            "Predicted".into(),
            format!(
                "{}: {} ± {}",
                p.label,
                opt(p.total_impulse_ns, 0, "N·s"),
                opt(p.impulse_sigma_ns, 0, "N·s")
            ),
        ));
    }
    rows
}

fn rel(t: i64, zero: Option<i64>) -> String {
    zero.map_or(String::new(), |z| format!("{:.2}", (t - z) as f64 / 1000.0))
}

/// Readable rows of the flight summary (the dashboard section shows the same).
pub(crate) fn flight_lines(f: &FlightSummary) -> Vec<(String, String)> {
    let mut rows = vec![("Data".to_string(), f.data_label.clone())];
    let since = |t: i64| -> String {
        let mut parts = Vec::new();
        if let Some(z) = f.t0_ms {
            parts.push(format!("T{:+.2} s", (t - z) as f64 / 1000.0));
        }
        if let Some(l) = f.launch_accepted_ms {
            parts.push(format!("Launch{:+.2} s", (t - l) as f64 / 1000.0));
        }
        parts.join(", ")
    };
    if let Some(p) = &f.apogee {
        rows.push((
            "Apogee".into(),
            format!("{:.1} m AGL ({}) at {}", p.value, p.source, since(p.t_ms)),
        ));
    }
    for p in &f.altitude_maxima {
        rows.push((
            format!("Max {}", p.source),
            format!("{:.1} m at {}", p.value, since(p.t_ms)),
        ));
    }
    if let Some(v) = f.fc_reported_apogee_m {
        rows.push(("FC-reported apogee".into(), format!("{v:.1} m")));
    }
    if let Some(t) = f.time_to_apogee_s {
        rows.push((
            "Time to apogee".into(),
            format!("{t:.2} s from {}", f.time_to_apogee_from),
        ));
    }
    for (name, d) in [("Drogue", &f.drogue), ("Main / reefing", &f.main)] {
        rows.push((
            format!("{name} deploy"),
            match d {
                Some(d) => format!(
                    "{} at {}, {}{}",
                    opt(d.altitude_m, 1, "m"),
                    since(d.t_ms),
                    d.evidence,
                    if d.dry_run {
                        " (DRY-RUN, not fired)"
                    } else {
                        ""
                    }
                ),
                None => "not seen".into(),
            },
        ));
    }
    rows.push((
        "Touchdown / Landed".into(),
        f.landed_ms.map_or("not seen".into(), |t| {
            format!("{} ({})", since(t), f.landed_source)
        }),
    ));
    rows.push(("Flight time".into(), opt(f.flight_time_s, 2, "s")));
    if let Some(v) = &f.max_velocity {
        rows.push((
            "Max velocity".into(),
            format!(
                "{:.1} m/s (Mach {}) at {} ({})",
                v.value,
                f.max_mach.map_or("—".into(), |m| format!("{m:.2}")),
                since(v.t_ms),
                v.source
            ),
        ));
    }
    if let Some(v) = f.fc_reported_max_velocity_mps {
        rows.push(("FC-reported max velocity".into(), format!("{v:.1} m/s")));
    }
    if let Some(a) = &f.max_acceleration {
        rows.push((
            "Max acceleration".into(),
            format!(
                "{:.1} m/s² ({:.2} g) at {}",
                a.value,
                f.max_acceleration_g.unwrap_or_default(),
                since(a.t_ms)
            ),
        ));
    }
    rows.push((
        "Descent rate under drogue".into(),
        opt(f.descent_rate_drogue_mps, 1, "m/s"),
    ));
    rows.push((
        "Descent rate under main".into(),
        opt(f.descent_rate_main_mps, 1, "m/s"),
    ));
    if let Some(p) = &f.pad {
        rows.push((
            "Pad".into(),
            format!(
                "{} ({})",
                crate::geo_valid::format_lat_lon(Some((p.lat, p.lon))),
                p.source
            ),
        ));
    }
    if let Some(l) = &f.landing {
        rows.push((
            "Landing".into(),
            format!(
                "{} ({}){}",
                crate::geo_valid::format_lat_lon(Some((l.lat, l.lon))),
                l.source,
                f.landing_distance_m.map_or(String::new(), |d| format!(
                    ", {d:.0} m from the pad at {:.0}°",
                    f.landing_bearing_deg.unwrap_or_default()
                ))
            ),
        ));
    }
    rows
}

// ------------------------------------------------------------------ raster

#[derive(Serialize)]
struct RasterLine<'a> {
    label: &'a str,
    points: &'a [[f64; 2]],
    dashed: bool,
    color: &'a str,
}

#[derive(Serialize)]
struct RasterChart<'a> {
    file: &'a str,
    title: &'a str,
    xlabel: &'a str,
    ylabel: &'a str,
    lines: Vec<RasterLine<'a>>,
    markers: &'a [(f64, String)],
}

struct Chart<'a> {
    file: &'a str,
    title: &'a str,
    xlabel: &'a str,
    ylabel: &'a str,
    lines: Vec<Line<'a>>,
    markers: Vec<(f64, String)>,
}

/// PNG charts and a PDF report from the report studio's Python
/// (matplotlib, as the PDF export uses). Optional: without it the bundle
/// keeps its SVG charts and HTML report and says so.
async fn raster(
    charts: &[Chart<'_>],
    title: &str,
    lines: &[(String, String)],
    extra: &[(String, String)],
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let dir = std::env::temp_dir().join(format!(
        "gs-review-{}-{}",
        std::process::id(),
        crate::telemetry_task::get_current_timestamp_ms()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let request = serde_json::json!({
        "out_dir": dir.to_string_lossy(),
        "title": title,
        "summary": lines,
        "extra": extra,
        "charts": charts.iter().map(|c| RasterChart {
            file: c.file, title: c.title, xlabel: c.xlabel, ylabel: c.ylabel, markers: &c.markers,
            lines: c.lines.iter().map(|l| RasterLine { label: l.label, points: l.points, dashed: l.dashed, color: l.color }).collect(),
        }).collect::<Vec<_>>(),
    });
    let result = async {
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new(crate::recording_report::report_python())
            .args(["-c", include_str!("plots.py")])
            .env("MPLBACKEND", "Agg")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("report Python unavailable: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        stdin
            .write_all(request.to_string().as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        drop(stdin);
        let out =
            tokio::time::timeout(std::time::Duration::from_secs(90), child.wait_with_output())
                .await
                .map_err(|_| "PNG/PDF rendering exceeded 90 s".to_string())?
                .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("PNG/PDF rendering failed")
                .chars()
                .take(300)
                .collect());
        }
        let mut files = Vec::new();
        for c in charts {
            let png = c.file.replace(".svg", ".png");
            if let Ok(bytes) = std::fs::read(dir.join(&png)) {
                files.push((format!("plots/{png}"), bytes));
            }
        }
        if let Ok(bytes) = std::fs::read(dir.join("report.pdf")) {
            files.push(("report.pdf".into(), bytes));
        }
        Ok(files)
    }
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}
