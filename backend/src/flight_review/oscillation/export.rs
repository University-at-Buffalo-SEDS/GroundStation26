//! The analysis export ZIP (docs/loadcell-oscillation.md section 5): the
//! full-resolution FFT, the readings used per sensor (as read, with their
//! source, and as resampled), the cleaned and filtered thrust with the
//! filter settings, the report JSON, the burn curve, the saved custom runs,
//! the spectrograms and a README. Built from recorded data only.
use super::*;
use crate::flight_review::export::csv_cell as cell;
use crate::flight_review::zip::Zip;
use std::fmt::Write as _;

/// The ZIP's files, in order.
#[cfg(test)]
pub(crate) const FILES: &[&str] = &[
    "README.txt",
    "report.json",
    "fft.csv",
    "thrust.csv",
    "burn-curve.csv",
];

fn source_text(s: Source) -> &'static str {
    match s {
        Source::DaqSd | Source::DaqSdVolts => "board SD (DAQ)",
        Source::HtfpSd => "board SD (HTFP)",
        Source::GsTelemetry => "network telemetry",
        Source::HtfpLive => "network (HTFP live)",
    }
}

fn readings_csv(a: &Analysis, d: &ChannelData) -> String {
    let (key, label, unit) = channel_names(d.channel);
    let mut s = format!(
        "# {label} readings as read, s from ignition ({} ms on network time), with their source\n# recording,{}\nt_s,{key}_{unit},source,source_id\n",
        a.ignition_ms,
        cell(&a.source_id)
    );
    for (t, v, src) in &d.read {
        let _ = writeln!(
            s,
            "{},{v},{},{}",
            round_to(*t, 6),
            source_text(*src),
            src.label(d.channel)
        );
    }
    s
}

fn resampled_csv(a: &Analysis, d: &ChannelData) -> Option<String> {
    let g = d.grid.as_ref()?;
    let (key, label, unit) = channel_names(d.channel);
    let mut s = format!(
        "# {label} on a uniform grid: {} Hz from {} s, {}\n# filter,{}\nt_s,{key}_{unit},filtered_{key}_{unit}\n",
        g.sample_rate_hz(),
        round_to(g.start_s, 6),
        if g.resampled {
            "resampled by straight lines between the readings"
        } else {
            "the readings as recorded (even steps)"
        },
        cell(if a.applied { &a.filter_label } else { "none" })
    );
    let filtered = d.filtered.len() == g.values.len() && a.applied;
    for (i, v) in g.values.iter().enumerate() {
        let f = if filtered {
            d.filtered[i].to_string()
        } else {
            String::new()
        };
        let _ = writeln!(s, "{},{v},{f}", round_to(g.time(i), 6));
    }
    Some(s)
}

fn filter_header(a: &Analysis) -> String {
    let mut s = format!(
        "# filter_mode,{}\n# filter,{}\n",
        a.mode_label,
        cell(if a.applied { &a.filter_label } else { "none" })
    );
    for n in if a.mode == FilterMode::Manual {
        &a.settings.notches
    } else {
        &a.recommended.notches
    } {
        let _ = writeln!(s, "# notch_hz,{},q,{}", n.freq_hz, n.q);
    }
    let lp = if a.mode == FilterMode::Manual {
        a.settings.lowpass_hz
    } else {
        a.recommended.lowpass_hz
    };
    if let Some(f) = lp.filter(|_| a.mode != FilterMode::Off) {
        let _ = writeln!(
            s,
            "# lowpass_hz,{f},butterworth 2nd order run forward and backward (zero phase)"
        );
    }
    if let Some(p) = a.impulse_change_pct {
        let _ = writeln!(s, "# impulse_change_pct,{p}");
    }
    s
}

/// The thrust from the unfiltered (cleaned) and the filtered load cells,
/// computed as the burn report computes it.
fn thrust_csv(c: &Computed) -> String {
    let a = &c.analysis;
    let mut s = format!(
        "# thrust from the load cells, the burn report's computation (cleaned: over-range bridged, binned and smoothed), raw and filtered\n{}",
        filter_header(a)
    );
    let pick = |ch: Channel, filtered: bool| -> Vec<(f64, f64)> {
        c.channels
            .iter()
            .find(|d| d.channel == ch)
            .and_then(|d| {
                d.grid.as_ref().map(|g| {
                    g.points(if filtered && d.filtered.len() == g.values.len() {
                        &d.filtered
                    } else {
                        &g.values
                    })
                })
            })
            .unwrap_or_default()
    };
    let cfg = thrust::Config::default();
    let raw = thrust::extract(
        &pick(Channel::Kg1000, false),
        &pick(Channel::Kg50, false),
        &cfg,
    );
    let fil = thrust::extract(
        &pick(Channel::Kg1000, true),
        &pick(Channel::Kg50, true),
        &cfg,
    );
    s += "t_s,thrust_cleaned_n,thrust_filtered_n\n";
    match (raw, fil) {
        (Ok(r), Ok(f)) => {
            for (i, (t, v)) in r.curve.iter().enumerate() {
                let fv = f
                    .curve
                    .get(i)
                    .filter(|p| (p.0 - t).abs() < 1e-9)
                    .map_or(String::new(), |p| p.1.to_string());
                let _ = writeln!(s, "{t},{v},{fv}");
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            let _ = writeln!(s, "# no thrust: {}", cell(&e));
        }
    }
    s
}

/// The burn curve in effect: filtered when the filter is applied.
fn burn_curve_csv(a: &Analysis) -> String {
    let (curve, which) = if a.applied && !a.thrust_filtered.is_empty() {
        (&a.thrust_filtered, "filtered")
    } else {
        (&a.thrust_raw, "unfiltered")
    };
    let mut s = format!(
        "# burn curve ({which}), s from ignition, N\n{}t_s,thrust_n\n",
        filter_header(a)
    );
    if curve.is_empty() {
        s += "# the unfiltered curve is the burn report's own thrust curve (GET /api/burn_reports/{id})\n";
    }
    for [t, v] in curve {
        let _ = writeln!(s, "{t},{v}");
    }
    s
}

fn spectrogram_csv(key: &str, sg: &Spectrogram) -> String {
    let mut s = format!(
        "# {key} spectrogram: amplitude dB (20 log10 of the sine amplitude), window {}, {} s segments, {} % overlap, resolution {} Hz, ENBW {} bins\ntime_s",
        cell(&sg.window),
        sg.segment_s,
        round_to(sg.overlap * 100.0, 1),
        sg.resolution_hz,
        round_to(sg.enbw_bins, 4)
    );
    for f in &sg.freqs_hz {
        let _ = write!(s, ",{f}");
    }
    s.push('\n');
    for (t, col) in sg.times_s.iter().zip(&sg.db) {
        let _ = write!(s, "{t}");
        for v in col {
            let _ = write!(s, ",{v}");
        }
        s.push('\n');
    }
    s
}

fn readme(c: &Computed, runs: &[(String, String)]) -> String {
    let a = &c.analysis;
    let mut s = format!(
        "Load-cell FFT analysis: {}\nRecording: {}\nIgnition reference: {} ms (network time), {}\nFilter: {} ({})\n{}\n\nFiles\n",
        a.label,
        a.source_id,
        a.ignition_ms,
        a.ignition_source,
        a.mode_label,
        if a.applied {
            a.filter_label.as_str()
        } else {
            "nothing filtered"
        },
        if a.simulated {
            "SIMULATED DATA: not a measurement of the stand.\n"
        } else {
            ""
        }
    );
    let lines = [
        (
            "report.json",
            "the analysis as the station serves it (GET /api/flight_review/recording/{id}/oscillation)",
        ),
        (
            "fft.csv",
            "every bin of each load cell's analysis spectrum, raw and filtered, amplitude and one-sided PSD; the header gives n, rate, FFT size, window, detrend, step and resolution",
        ),
        (
            "readings-<sensor>.csv",
            "the readings used, s from ignition, with their source (board SD file or network telemetry), as read",
        ),
        (
            "readings-<sensor>-resampled.csv",
            "the same on the uniform grid the FFT used, with the filtered copy",
        ),
        (
            "thrust.csv",
            "thrust from the cleaned and from the filtered load cells (the burn report's computation), with the filter settings",
        ),
        (
            "burn-curve.csv",
            "the burn curve in effect (filtered when the filter is applied)",
        ),
        (
            "spectrogram-<sensor>.csv",
            "the spectrogram over the burn, dB per time and frequency",
        ),
        (
            "runs/<n>.csv",
            "the custom FFT runs saved with this recording, every bin, settings in the header",
        ),
    ];
    for (f, what) in lines {
        let _ = writeln!(s, "- {f}: {what}");
    }
    if !runs.is_empty() {
        s += "\nSaved runs\n";
        for (file, label) in runs {
            let _ = writeln!(s, "- {file}: {label}");
        }
    }
    s += "\nScaling: amplitude is the amplitude of a steady sine (2|X|/sum(w)); PSD is one-sided, 2|X|^2/(fs sum(w^2)), so it sums to the mean square (Parseval). The recorded samples are never changed; filtered series are derived copies.\nMethod: docs/loadcell-oscillation.md and docs/fft-analysis.md in GroundStation26.\n";
    s
}

/// The ZIP bytes. `runs`: the saved runs, computed.
pub(crate) fn zip(c: &Computed, runs: &[custom::RunData], now_ms: i64) -> Vec<u8> {
    let a = &c.analysis;
    let mut z = Zip::new(now_ms);
    let run_files: Vec<(String, String)> = runs
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (
                format!(
                    "runs/{:02}-{}.csv",
                    i + 1,
                    crate::flight_review::export::file_stem(&r.result.label)
                ),
                r.result.label.clone(),
            )
        })
        .collect();
    z.add("README.txt", readme(c, &run_files).as_bytes());
    z.add(
        "report.json",
        &serde_json::to_vec_pretty(a).unwrap_or_default(),
    );
    z.add("fft.csv", report::fft_csv(c).as_bytes());
    for d in &c.channels {
        let (key, _, _) = channel_names(d.channel);
        if d.read.is_empty() {
            continue;
        }
        z.add(
            &format!("readings-{key}.csv"),
            readings_csv(a, d).as_bytes(),
        );
        if let Some(r) = resampled_csv(a, d) {
            z.add(&format!("readings-{key}-resampled.csv"), r.as_bytes());
        }
    }
    z.add("thrust.csv", thrust_csv(c).as_bytes());
    z.add("burn-curve.csv", burn_curve_csv(a).as_bytes());
    for ch in &a.channels {
        if let Some(sg) = &ch.spectrogram {
            z.add(
                &format!("spectrogram-{}.csv", ch.key),
                spectrogram_csv(&ch.key, sg).as_bytes(),
            );
        }
    }
    for ((file, _), r) in run_files.iter().zip(runs) {
        z.add(file, custom::csv(r, &a.source_id).as_bytes());
    }
    z.finish()
}
