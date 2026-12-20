//! The analysis as CSV and as a section of the motor export's report.html
//! (docs/loadcell-oscillation.md section 5), and the full-resolution FFT
//! CSV of the export ZIP.
use super::*;

/// The review as CSV: settings, derived values, peaks, spectra and the raw
/// and filtered window series (docs/loadcell-oscillation.md section 5).
pub(crate) fn csv(a: &Analysis) -> String {
    use crate::flight_review::export::csv_cell as cell;
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "# {FORMAT} v{}", a.version);
    let _ = writeln!(s, "# source,{}", cell(&a.source_id));
    let _ = writeln!(s, "# label,{}", cell(&a.label));
    if a.simulated {
        let _ = writeln!(s, "# SIMULATED DATA");
    }
    let _ = writeln!(s, "# ignition_ms,{},{}", a.ignition_ms, a.ignition_source);
    let _ = writeln!(
        s,
        "# window,{},{},{}",
        a.window.id, a.window.from_s, a.window.to_s
    );
    let _ = writeln!(
        s,
        "# settings,{}",
        cell(&serde_json::to_string(&a.settings).unwrap_or_default())
    );
    if let Some(saved) = &a.saved {
        let _ = writeln!(s, "# saved_by,{},{}", cell(&saved.saved_by), saved.saved_ms);
    }
    let _ = writeln!(s, "# filter_mode,{}", a.mode_label);
    let _ = writeln!(s, "# filter,{}", cell(&a.filter_label));
    if let Some(p) = a.impulse_change_pct {
        let _ = writeln!(s, "# impulse_change_pct,{p}");
    }
    for c in &a.channels {
        let _ = writeln!(
            s,
            "# spectrum,{},n,{},rate_hz,{},fft_size,{},window,{},detrend,{},step_hz,{},resolution_hz,{},enbw_bins,{},effective_resolution_hz,{}",
            c.key,
            c.samples,
            c.sample_rate_hz.unwrap_or_default(),
            c.fft_size.unwrap_or_default(),
            cell(&c.window_name),
            c.detrend,
            c.step_hz.unwrap_or_default(),
            c.resolution_hz.unwrap_or_default(),
            c.enbw_bins.unwrap_or_default(),
            c.effective_resolution_hz.unwrap_or_default()
        );
    }
    for n in &a.notes {
        let _ = writeln!(s, "# note,{}", cell(n));
    }
    if !a.derived.is_empty() {
        s += "\nsection,value,unit,raw,filtered,change,change_pct,flag\n";
        for d in &a.derived {
            let _ = writeln!(
                s,
                "derived,{},{},{},{},{},{},{}",
                d.key,
                cell(&d.unit),
                d.raw,
                d.filtered,
                d.change,
                d.change_pct.map_or(String::new(), |p| p.to_string()),
                cell(d.flag.as_deref().unwrap_or(""))
            );
        }
    }
    s += "\nsection,channel,freq_hz,amplitude,floor,prominence_db,width_hz,q,narrow,in_reference_window,likely_stand_resonance,notched,q_lower_bound\n";
    for c in &a.channels {
        for p in &c.peaks {
            let _ = writeln!(
                s,
                "peak,{},{},{},{},{},{},{},{},{},{},{},{}",
                c.key,
                p.freq_hz,
                p.amplitude,
                p.floor,
                p.prominence_db,
                p.width_hz.map_or(String::new(), |v| v.to_string()),
                p.q.map_or(String::new(), |v| v.to_string()),
                p.narrow,
                p.in_reference_window
                    .map_or(String::new(), |v| v.to_string()),
                p.likely_stand_resonance,
                p.notched,
                p.q_lower_bound
            );
        }
    }
    s += "\nsection,channel,freq_hz,amplitude_kg,filtered_amplitude_kg\n";
    for c in &a.channels {
        let filtered = c.spectrum_filtered.len() == c.spectrum.len();
        for (i, [f, amp]) in c.spectrum.iter().enumerate() {
            let fa = if filtered {
                c.spectrum_filtered[i][1].to_string()
            } else {
                String::new()
            };
            let _ = writeln!(s, "spectrum,{},{f},{amp},{fa}", c.key);
        }
    }
    s += "\nsection,channel,t_s,raw_kg,filtered_kg\n";
    for c in &a.channels {
        let filtered = c.filtered.len() == c.raw.len();
        for (i, [t, v]) in c.raw.iter().enumerate() {
            let f = if filtered {
                c.filtered[i][1].to_string()
            } else {
                String::new()
            };
            let _ = writeln!(s, "series,{},{t},{v},{f}", c.key);
        }
    }
    s
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The review's section of the motor export's report.html: window, filter,
/// derived values and peaks (the spectra are in the CSV).
pub(crate) fn html_section(a: &Analysis) -> String {
    use std::fmt::Write as _;
    let mut s = format!(
        "<p>Window: {} ({} s to {} s from ignition). Filter ({}): {}. The filtered series is derived; the recorded samples are unchanged.</p>",
        escape(&a.window.label),
        a.window.from_s,
        a.window.to_s,
        escape(&a.mode_label),
        if a.filter_label.is_empty() {
            "none".to_owned()
        } else {
            escape(&a.filter_label)
        }
    );
    if !a.derived.is_empty() {
        s += "<table><tr><th>Value</th><th>Raw</th><th>Filtered</th><th>Change</th></tr>";
        for d in &a.derived {
            let _ = write!(
                s,
                "<tr><td>{}</td><td>{} {}</td><td>{} {}</td><td>{}{}</td></tr>",
                escape(&d.label),
                d.raw,
                escape(&d.unit),
                d.filtered,
                escape(&d.unit),
                d.change_pct.map_or(String::new(), |p| format!("{p:+.3} %")),
                d.flag
                    .as_deref()
                    .map_or(String::new(), |f| format!(" — {}", escape(f)))
            );
        }
        s += "</table>";
    }
    for c in &a.channels {
        let _ = write!(s, "<h4>{}</h4>", escape(&c.label));
        if let Some(e) = &c.error {
            let _ = write!(s, "<p>{}</p>", escape(e));
            continue;
        }
        let _ = write!(
            s,
            "<p>{} samples at {:.1} Hz, {} window, resolution {:.3} Hz (effective {:.3} Hz, ENBW {:.2} bins){}.</p>",
            c.samples,
            c.sample_rate_hz.unwrap_or_default(),
            escape(&c.window_name),
            c.resolution_hz.unwrap_or_default(),
            c.effective_resolution_hz.unwrap_or_default(),
            c.enbw_bins.unwrap_or_default(),
            if c.resampled { ", resampled" } else { "" }
        );
        if c.peaks.is_empty() {
            s += "<p>No peaks above the noise floor.</p>";
            continue;
        }
        s += "<table><tr><th>Frequency (Hz)</th><th>Amplitude (kg)</th><th>Above floor (dB)</th><th>Q</th><th>Likely stand resonance</th></tr>";
        for p in &c.peaks {
            let _ = write!(
                s,
                "<tr><td>{:.2}</td><td>{:.4}</td><td>{:.1}</td><td>{}</td><td>{}</td></tr>",
                p.freq_hz,
                p.amplitude,
                p.prominence_db,
                p.q.map_or(String::new(), |q| format!("{q:.1}")),
                if p.likely_stand_resonance {
                    "yes"
                } else {
                    "no"
                }
            );
        }
        s += "</table>";
    }
    s
}

/// Every bin of each load cell's analysis spectrum, raw and filtered, as
/// amplitude and PSD, with a header giving what made it.
pub(crate) fn fft_csv(c: &Computed) -> String {
    use crate::flight_review::export::csv_cell as cell;
    use std::fmt::Write as _;
    let a = &c.analysis;
    let mut s = String::new();
    let _ = writeln!(s, "# {FORMAT} full-resolution FFT v{}", a.version);
    let _ = writeln!(s, "# recording,{}", cell(&a.source_id));
    let _ = writeln!(
        s,
        "# window_s,{},{},{}",
        a.window.id, a.window.from_s, a.window.to_s
    );
    let _ = writeln!(s, "# filter_mode,{}", a.mode_label);
    let _ = writeln!(s, "# filter,{}", cell(&a.filter_label));
    let _ = writeln!(s, "# amplitude_scaling,sine amplitude (2|X|/sum(w))");
    let _ = writeln!(s, "# psd_scaling,one-sided (2|X|^2/(fs*sum(w^2))) per Hz");
    for d in &c.channels {
        let Some(e) = &d.spectrum else { continue };
        let p = &e.plan;
        let (key, _, unit) = channel_names(d.channel);
        let _ = writeln!(
            s,
            "# channel,{key},unit,{unit},n,{},rate_hz,{},fft_size,{},window,{},detrend,{},step_hz,{},resolution_hz,{},enbw_bins,{},effective_resolution_hz,{},coherent_gain,{}",
            p.samples,
            round_to(p.sample_rate_hz, 6),
            p.fft_size,
            cell(&p.window),
            p.detrend,
            sig(p.step_hz, 10),
            sig(p.resolution_hz, 10),
            sig(p.enbw_bins, 10),
            sig(p.effective_resolution_hz, 10),
            sig(p.coherent_gain, 10)
        );
    }
    s += "channel,freq_hz,raw_amplitude,filtered_amplitude,raw_psd,filtered_psd\n";
    for d in &c.channels {
        let Some(e) = &d.spectrum else { continue };
        let (key, _, _) = channel_names(d.channel);
        let f = d
            .spectrum_filtered
            .as_ref()
            .filter(|f| f.amplitude.len() == e.amplitude.len());
        for k in 0..e.amplitude.len() {
            let (fa, fp) = f.map_or((String::new(), String::new()), |f| {
                (f.amplitude[k].to_string(), f.psd[k].to_string())
            });
            let _ = writeln!(
                s,
                "{key},{},{},{fa},{},{fp}",
                e.freq(k),
                e.amplitude[k],
                e.psd[k]
            );
        }
    }
    s
}
