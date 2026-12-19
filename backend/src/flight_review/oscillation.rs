//! Load-cell oscillation review (docs/loadcell-oscillation.md): after a test
//! fire or flight, the spectrum of each stand load cell over a chosen window
//! of the recording, its dominant peaks (with likely stand resonances
//! flagged), and a zero-phase notch / low-pass filter of the derived thrust
//! with the change it makes to the burn's values.
//!
//! Recorded data only: nothing here reads the live cache, sends a command or
//! changes a recording. The recorded samples are never changed; the filtered
//! series is a separate, labelled copy. The only thing written is the
//! review's own filter settings per recording (`routes.rs`).
use crate::burn_report::merge::{Channel, Sample, Source};
use crate::burn_report::{self, Inputs, thrust};
use serde::{Deserialize, Serialize};

pub(crate) mod dsp;
#[cfg(test)]
mod dsp_tests;
pub(crate) mod routes;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) const FORMAT: &str = "seds-gs-loadcell-oscillation";
/// The span around the ignition reference that is analysed and filtered,
/// s: the burn report's own window.
pub(crate) const SPAN_S: (f64, f64) = (-10.0, 30.0);
/// The pre-ignition quiet window, s from the ignition reference.
pub(crate) const PRE_WINDOW_S: (f64, f64) = (-5.0, -0.2);
/// The tail-off window: from this long before the burn end to this long
/// after it, s.
pub(crate) const TAIL_BEFORE_S: f64 = 1.0;
pub(crate) const TAIL_AFTER_S: f64 = 2.0;
/// At most this many notches.
pub(crate) const MAX_NOTCHES: usize = 8;
/// At most this many points per overlay series (min/max per bucket).
pub(crate) const MAX_OVERLAY_POINTS: usize = 4000;

/// One notch filter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notch {
    pub freq_hz: f64,
    /// Quality: the notch's −3 dB bandwidth is freq_hz / q.
    pub q: f64,
}

/// Peak detection and flagging thresholds (docs/loadcell-oscillation.md
/// section 3), saved with the settings.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// Peaks below this frequency are not listed (the thrust curve's own
    /// shape fills the lowest bins), Hz.
    pub min_hz: f64,
    /// Peaks above this are not listed; None: 95 % of the Nyquist frequency.
    pub max_hz: Option<f64>,
    /// A peak stands at least this far above the noise floor, dB.
    pub prominence_db: f64,
    /// The noise floor is the running median over ± this many Hz.
    pub floor_halfwidth_hz: f64,
    pub max_peaks: usize,
    /// A peak at least this sharp (Q = f / half-power width) and at most
    /// `narrow_bins` bins wide counts as narrow: a likely stand resonance.
    pub resonance_q: f64,
    pub narrow_bins: f64,
    /// In the reference window, a peak at the same frequency standing this
    /// far above the floor counts as present there, dB.
    pub reference_prominence_db: f64,
    /// Same frequency: within this many percent (and at least two bins).
    pub match_tolerance_pct: f64,
    /// The filtered impulse differing from the raw one by more than this is
    /// flagged, %.
    pub impulse_change_limit_pct: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_hz: 3.0,
            max_hz: None,
            prominence_db: 10.0,
            floor_halfwidth_hz: 5.0,
            max_peaks: 8,
            resonance_q: 8.0,
            narrow_bins: 3.0,
            reference_prominence_db: 6.0,
            match_tolerance_pct: 3.0,
            impulse_change_limit_pct: 1.0,
        }
    }
}

/// What to analyse and how to filter; saved per recording.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `pre`, `burn`, `tail` or `custom` ([`window_choices`]).
    pub window: String,
    /// The custom window, s from the ignition reference.
    pub custom_from_s: Option<f64>,
    pub custom_to_s: Option<f64>,
    /// Wanted bin spacing, Hz; None: about seven Welch segments.
    pub resolution_hz: Option<f64>,
    pub notches: Vec<Notch>,
    pub lowpass_hz: Option<f64>,
    pub thresholds: Thresholds,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window: "burn".into(),
            custom_from_s: None,
            custom_to_s: None,
            resolution_hz: None,
            notches: Vec::new(),
            lowpass_hz: None,
            thresholds: Thresholds::default(),
        }
    }
}

fn positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

impl Settings {
    /// Refuses settings no analysis can use, with the reason.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !matches!(self.window.as_str(), "pre" | "burn" | "tail" | "custom") {
            return Err(format!("Unknown window {:?}.", self.window));
        }
        if self.window == "custom" {
            let (Some(from), Some(to)) = (self.custom_from_s, self.custom_to_s) else {
                return Err("A custom window needs a start and an end.".into());
            };
            if !(from.is_finite() && to.is_finite() && to > from) {
                return Err("The window must end after it starts.".into());
            }
            if from < SPAN_S.0 || to > SPAN_S.1 {
                return Err(format!(
                    "The window must lie within {} s to {} s of ignition.",
                    SPAN_S.0, SPAN_S.1
                ));
            }
        }
        if let Some(r) = self.resolution_hz
            && !(r.is_finite() && (0.01..=100.0).contains(&r))
        {
            return Err("The resolution must be 0.01 to 100 Hz.".into());
        }
        if self.notches.len() > MAX_NOTCHES {
            return Err(format!("At most {MAX_NOTCHES} notches."));
        }
        for n in &self.notches {
            if !positive(n.freq_hz) {
                return Err("A notch frequency must be above 0 Hz.".into());
            }
            if !(n.q.is_finite() && (0.5..=200.0).contains(&n.q)) {
                return Err("A notch Q must be 0.5 to 200.".into());
            }
        }
        if let Some(f) = self.lowpass_hz
            && !positive(f)
        {
            return Err("The low-pass frequency must be above 0 Hz.".into());
        }
        let t = &self.thresholds;
        let ok = positive(t.min_hz) || t.min_hz == 0.0;
        if !ok
            || t.max_hz.is_some_and(|m| !positive(m) || m <= t.min_hz)
            || !t.prominence_db.is_finite()
            || !positive(t.floor_halfwidth_hz)
            || !(1..=32).contains(&t.max_peaks)
            || !positive(t.resonance_q)
            || !positive(t.narrow_bins)
            || !t.reference_prominence_db.is_finite()
            || !(t.match_tolerance_pct.is_finite() && t.match_tolerance_pct >= 0.0)
            || !positive(t.impulse_change_limit_pct)
        {
            return Err("A threshold is out of range.".into());
        }
        Ok(())
    }
    fn filtering(&self) -> bool {
        !self.notches.is_empty() || self.lowpass_hz.is_some()
    }
}

/// A window of the recording, s from the ignition reference.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub label: String,
    pub from_s: f64,
    pub to_s: f64,
}

/// The windows the review offers for a burn ending at `burn_end_s`, and the
/// custom one when the settings hold it.
pub(crate) fn window_choices(burn_end_s: f64, settings: &Settings) -> Vec<WindowInfo> {
    let end = burn_end_s.max(0.5);
    let round = |v: f64| (v * 1000.0).round() / 1000.0;
    let mut out = vec![
        WindowInfo {
            id: "pre".into(),
            label: "Before ignition (quiet)".into(),
            from_s: PRE_WINDOW_S.0,
            to_s: PRE_WINDOW_S.1,
        },
        WindowInfo {
            id: "burn".into(),
            label: "Burn".into(),
            from_s: 0.0,
            to_s: round(end),
        },
        WindowInfo {
            id: "tail".into(),
            label: "Tail-off".into(),
            from_s: round((end - TAIL_BEFORE_S).max(0.0)),
            to_s: round(end + TAIL_AFTER_S),
        },
    ];
    let (from, to) = match (settings.custom_from_s, settings.custom_to_s) {
        (Some(f), Some(t)) => (f, t),
        _ => (0.0, round(end)),
    };
    out.push(WindowInfo {
        id: "custom".into(),
        label: "Custom".into(),
        from_s: from,
        to_s: to,
    });
    out
}

/// One listed peak.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeakRow {
    pub freq_hz: f64,
    pub amplitude: f64,
    pub floor: f64,
    pub prominence_db: f64,
    pub width_hz: Option<f64>,
    pub q: Option<f64>,
    pub narrow: bool,
    /// Present in the reference window too (None: no reference spectrum).
    pub in_reference_window: Option<bool>,
    pub likely_stand_resonance: bool,
    /// The notch the review suggests for it.
    pub suggested_notch: Notch,
    /// Why it is flagged, as shown.
    pub reasons: Vec<String>,
}

/// One load cell's result.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelResult {
    pub key: String,
    pub label: String,
    pub unit: String,
    /// Where the window's samples came from (`daq_sd`, `htfp_sd`,
    /// `daq_telemetry`, `htfp_live`).
    pub sources: Vec<String>,
    pub samples: usize,
    pub sample_rate_hz: Option<f64>,
    pub nyquist_hz: Option<f64>,
    /// The timestamps were uneven and the samples were resampled onto a
    /// uniform grid (`notes` says so).
    pub resampled: bool,
    pub gaps: usize,
    pub max_gap_s: Option<f64>,
    /// Over-range markers left out (bridged by interpolation).
    pub over_range_samples: usize,
    pub resolution_hz: Option<f64>,
    pub segment_samples: Option<usize>,
    pub segments: Option<usize>,
    /// (Hz, amplitude in `unit`).
    pub spectrum: Vec<[f64; 2]>,
    /// The same of the filtered copy (empty without a filter).
    pub spectrum_filtered: Vec<[f64; 2]>,
    pub peaks: Vec<PeakRow>,
    /// The window's samples (s from ignition, `unit`), on the uniform grid,
    /// and the filtered copy (empty without a filter). Long windows keep
    /// each bucket's lowest and highest sample.
    pub raw: Vec<[f64; 2]>,
    pub filtered: Vec<[f64; 2]>,
    /// The filters applied to this channel, as shown.
    pub filters_applied: Vec<String>,
    pub notes: Vec<String>,
    /// Why there is no spectrum (no samples, window too short).
    pub error: Option<String>,
}

/// One burn value, from the unfiltered and the filtered load cells.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DerivedRow {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub raw: f64,
    pub filtered: f64,
    pub change: f64,
    pub change_pct: Option<f64>,
    /// Set when the change is more than the review allows (the impulse).
    pub flag: Option<String>,
}

/// Who saved the settings and when.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub saved_by: String,
    pub saved_ms: i64,
}

/// The whole review of one recording.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Analysis {
    pub format: String,
    pub version: u32,
    pub source_id: String,
    pub label: String,
    pub simulated: bool,
    pub ignition_ms: i64,
    pub ignition_source: String,
    pub burn_end_s: f64,
    pub settings: Settings,
    /// `saved`, `default` or `request` (a preview).
    pub settings_origin: String,
    pub saved: Option<Saved>,
    /// The caller may save settings (the station's check; save controls
    /// are hidden otherwise).
    pub can_save: bool,
    pub windows: Vec<WindowInfo>,
    pub window: WindowInfo,
    /// The window peaks are compared against: the quiet window, or the burn
    /// when the quiet window is analysed.
    pub reference_window: Option<WindowInfo>,
    pub channels: Vec<ChannelResult>,
    /// The filter, as shown ("Notch 37.0 Hz (Q 20), low-pass 80 Hz");
    /// empty without one.
    pub filter_label: String,
    /// Peak thrust, total impulse, burn time and average thrust from the
    /// unfiltered and the filtered load cells (the burn report's thrust
    /// computation on both); empty without a filter.
    pub derived: Vec<DerivedRow>,
    /// (s from ignition, N): the burn report's thrust curve from the
    /// unfiltered and the filtered load cells; empty without a filter.
    pub thrust_raw: Vec<[f64; 2]>,
    pub thrust_filtered: Vec<[f64; 2]>,
    /// Notches for every likely stand resonance found (the defaults the
    /// review offers).
    pub suggested_notches: Vec<Notch>,
    pub notes: Vec<String>,
}

fn round_to(v: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v * p).round() / p
}

fn channel_names(channel: Channel) -> (&'static str, &'static str) {
    match channel {
        Channel::Kg1000 => ("kg1000", "Thrust load cell (KG1000)"),
        Channel::Kg50 => ("kg50", "Fill load cell (KG50)"),
        Channel::Tank => ("tank", "Tank pressure"),
        Channel::Chamber => ("chamber", "Chamber pressure"),
    }
}

/// The span's samples of one channel, s from `t0_ms`, and the over-range
/// markers left out.
fn span_points(samples: &[Sample], t0_ms: i64) -> (Vec<(f64, f64)>, usize, Vec<Source>) {
    let (lo, hi) = (
        t0_ms + (SPAN_S.0 * 1000.0) as i64,
        t0_ms + (SPAN_S.1 * 1000.0) as i64,
    );
    let mut over = 0;
    let mut sources: Vec<Source> = Vec::new();
    let mut pts = Vec::new();
    for s in samples.iter().filter(|s| s.t_ms >= lo && s.t_ms <= hi) {
        if !s.value.is_finite() {
            over += 1;
            continue;
        }
        if !sources.contains(&s.source) {
            sources.push(s.source);
        }
        pts.push(((s.t_ms - t0_ms) as f64 / 1000.0, s.value));
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    (pts, over, sources)
}

/// Keeps each bucket's lowest and highest point (in time order), so an
/// oscillation's envelope survives thinning.
pub(crate) fn thin(points: &[(f64, f64)], max: usize) -> Vec<[f64; 2]> {
    let fmt = |p: &(f64, f64)| [round_to(p.0, 4), round_to(p.1, 4)];
    if points.len() <= max || max < 4 {
        return points.iter().map(fmt).collect();
    }
    let buckets = max / 2;
    let size = points.len().div_ceil(buckets);
    let mut out = Vec::with_capacity(max + 2);
    for chunk in points.chunks(size) {
        let (mut lo, mut hi) = (0, 0);
        for (i, p) in chunk.iter().enumerate() {
            if p.1 < chunk[lo].1 {
                lo = i;
            }
            if p.1 > chunk[hi].1 {
                hi = i;
            }
        }
        let (a, b) = if lo <= hi { (lo, hi) } else { (hi, lo) };
        out.push(fmt(&chunk[a]));
        if b != a {
            out.push(fmt(&chunk[b]));
        }
    }
    out
}

/// The filter sections for one sample rate, their labels and the filters
/// left out (at or above that rate's Nyquist frequency).
fn sections(settings: &Settings, fs: f64) -> (Vec<dsp::Biquad>, Vec<String>, Vec<String>) {
    let (mut out, mut applied, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
    for n in &settings.notches {
        let label = format!("Notch {:.1} Hz (Q {})", n.freq_hz, round_to(n.q, 1));
        match dsp::Biquad::notch(n.freq_hz, n.q, fs) {
            Some(s) => {
                out.push(s);
                applied.push(label);
            }
            None => skipped.push(format!(
                "{label} left out: at or above half the {fs:.0} Hz sample rate"
            )),
        }
    }
    if let Some(fc) = settings.lowpass_hz {
        let label = format!("Low-pass {fc:.1} Hz");
        match dsp::Biquad::lowpass(fc, fs) {
            Some(s) => {
                // Run forward and backward: a 4th-order zero-phase response.
                out.push(s);
                applied.push(label);
            }
            None => skipped.push(format!(
                "{label} left out: at or above half the {fs:.0} Hz sample rate"
            )),
        }
    }
    (out, applied, skipped)
}

/// The filter as one label.
pub(crate) fn filter_label(settings: &Settings) -> String {
    let mut parts: Vec<String> = settings
        .notches
        .iter()
        .map(|n| format!("notch {:.1} Hz (Q {})", n.freq_hz, round_to(n.q, 1)))
        .collect();
    if let Some(fc) = settings.lowpass_hz {
        parts.push(format!("low-pass {fc:.1} Hz"));
    }
    let text = parts.join(", ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Spectrum and peaks of one window of a grid.
fn spectrum_of(
    grid: &dsp::Grid,
    window: (f64, f64),
    settings: &Settings,
) -> Result<dsp::Spectrum, String> {
    let range = grid.range(window.0, window.1);
    let n = range.len();
    let fs = grid.sample_rate_hz();
    let segment = dsp::segment_for(n, fs, settings.resolution_hz).ok_or_else(|| {
        format!(
            "The window holds {n} samples at {fs:.0} Hz; a spectrum needs at least {}.",
            dsp::MIN_WINDOW_SAMPLES
        )
    })?;
    dsp::welch(&grid.values[range], fs, segment).ok_or_else(|| "No spectrum.".to_owned())
}

fn rules(settings: &Settings, fs: f64, prominence_db: f64) -> dsp::PeakRules {
    let t = &settings.thresholds;
    dsp::PeakRules {
        min_hz: t.min_hz,
        max_hz: t.max_hz.unwrap_or(0.95 * fs / 2.0),
        prominence_db,
        floor_halfwidth_hz: t.floor_halfwidth_hz,
        max_peaks: t.max_peaks,
    }
}

/// The suggested notch for a peak: twice its half-power width (at least two
/// bins) as the notch bandwidth, Q 2 to 50.
fn suggested_notch(p: &dsp::Peak, resolution_hz: f64) -> Notch {
    let width = p.width_hz.unwrap_or(4.0 * resolution_hz);
    let bandwidth = (2.0 * width).max(2.0 * resolution_hz);
    Notch {
        freq_hz: round_to(p.freq_hz, 2),
        q: round_to((p.freq_hz / bandwidth).clamp(2.0, 50.0), 1),
    }
}

fn same_frequency(a: f64, b: f64, bins_hz: f64, t: &Thresholds) -> bool {
    (a - b).abs() <= (t.match_tolerance_pct / 100.0 * a).max(2.0 * bins_hz)
}

/// The rows of listed peaks, flagged against the reference window's peaks.
fn peak_rows(
    spectrum: &dsp::Spectrum,
    found: &[dsp::Peak],
    reference: Option<(&dsp::Spectrum, &[dsp::Peak], &str)>,
    t: &Thresholds,
) -> Vec<PeakRow> {
    found
        .iter()
        .map(|p| {
            let narrow = p.q.is_some_and(|q| q >= t.resonance_q)
                && p.width_hz
                    .is_some_and(|w| w <= t.narrow_bins * spectrum.resolution_hz);
            let in_reference = reference.map(|(rs, rp, _)| {
                let bins = spectrum.resolution_hz.max(rs.resolution_hz);
                rp.iter()
                    .any(|r| same_frequency(p.freq_hz, r.freq_hz, bins, t))
            });
            let mut reasons = Vec::new();
            if narrow {
                reasons.push(format!(
                    "Narrow peak (Q {:.0}): typical of a structural resonance",
                    p.q.unwrap_or_default()
                ));
            }
            if in_reference == Some(true)
                && let Some((_, _, name)) = reference
            {
                reasons.push(format!("Also present in the {name} window"));
            }
            PeakRow {
                freq_hz: round_to(p.freq_hz, 3),
                amplitude: round_to(p.amplitude, 6),
                floor: round_to(p.floor, 6),
                prominence_db: round_to(p.prominence_db, 1),
                width_hz: p.width_hz.map(|w| round_to(w, 3)),
                q: p.q.map(|q| round_to(q, 1)),
                narrow,
                in_reference_window: in_reference,
                likely_stand_resonance: narrow || in_reference == Some(true),
                suggested_notch: suggested_notch(p, spectrum.resolution_hz),
                reasons,
            }
        })
        .collect()
}

fn source_label(source: Source, channel: Channel) -> String {
    source.label(channel).to_owned()
}

/// The ignition reference and burn end the review windows hang on: the burn
/// report's ignition detection and thrust computation over these inputs.
pub(crate) fn burn_reference(inputs: &Inputs) -> Result<(i64, String, f64), String> {
    let (t0, source) = burn_report::ignition_reference(inputs)
        .ok_or("No burn found in this recording (no valve open and no load-cell unloading).")?;
    let rel = |c: Channel| span_points(inputs.channels.get(&c).map_or(&[], Vec::as_slice), t0).0;
    let thrust = thrust::extract(
        &rel(Channel::Kg1000),
        &rel(Channel::Kg50),
        &thrust::Config::default(),
    )?;
    let end = if thrust.burn_end_s > 0.0 {
        thrust.burn_end_s
    } else {
        thrust.burn_time_s + 0.5
    };
    Ok((t0, source.to_owned(), round_to(end, 3)))
}

/// What the routes add around [`analyze`].
#[derive(Clone, Debug, Default)]
pub(crate) struct Context {
    pub source_id: String,
    pub label: String,
    pub simulated: bool,
    pub settings_origin: String,
    pub saved: Option<Saved>,
    pub can_save: bool,
}

/// Reviews the load cells of `inputs` with `settings`. `inputs` is only
/// read: the filtered series are new copies.
pub(crate) fn analyze(
    inputs: &Inputs,
    settings: &Settings,
    ctx: Context,
) -> Result<Analysis, String> {
    settings.validate()?;
    let resolved;
    let inputs = if inputs.htfp_live.is_empty() {
        inputs
    } else {
        resolved = {
            let mut copy = inputs.clone();
            copy.resolve_live();
            copy
        };
        &resolved
    };
    let (t0, ignition_source, burn_end_s) = burn_reference(inputs)?;
    let windows = window_choices(burn_end_s, settings);
    let window = windows
        .iter()
        .find(|w| w.id == settings.window)
        .cloned()
        .ok_or("Unknown window.")?;
    let reference_window = windows
        .iter()
        .find(|w| w.id == if window.id == "pre" { "burn" } else { "pre" })
        .cloned();
    let t = settings.thresholds;
    let mut channels = Vec::new();
    let mut grids: Vec<(Channel, Option<(dsp::Grid, Vec<f64>)>)> = Vec::new();
    let mut notes = Vec::new();
    for channel in [Channel::Kg1000, Channel::Kg50] {
        let (key, label) = channel_names(channel);
        let samples = inputs.channels.get(&channel).map_or(&[][..], Vec::as_slice);
        let (pts, over, sources) = span_points(samples, t0);
        let mut out = ChannelResult {
            key: key.into(),
            label: label.into(),
            unit: "kg".into(),
            sources: sources.iter().map(|s| source_label(*s, channel)).collect(),
            over_range_samples: over,
            ..ChannelResult::default()
        };
        let Some(grid) = dsp::uniform(&pts) else {
            out.error = Some("No samples around the burn.".into());
            channels.push(out);
            grids.push((channel, None));
            continue;
        };
        let fs = grid.sample_rate_hz();
        out.sample_rate_hz = Some(round_to(fs, 3));
        out.nyquist_hz = Some(round_to(fs / 2.0, 3));
        out.resampled = grid.resampled;
        out.gaps = grid.gaps;
        out.max_gap_s = Some(round_to(grid.max_gap_s, 4));
        if grid.resampled {
            out.notes.push(format!(
                "Uneven timestamps: resampled onto a uniform {fs:.1} Hz grid by linear interpolation (this softens content near {:.0} Hz).",
                fs / 2.0
            ));
        }
        if grid.gaps > 0 {
            out.notes.push(format!(
                "{} gap(s) in the samples (longest {:.3} s) are bridged by straight lines.",
                grid.gaps, grid.max_gap_s
            ));
        }
        if over > 0 {
            out.notes
                .push(format!("{over} over-range sample(s) left out and bridged."));
        }
        if sources.len() > 1 {
            out.notes.push(
                "Samples come from more than one source; stretches filled from telemetry hold no content above their own lower rate."
                    .into(),
            );
        }
        let (biquads, applied, skipped) = sections(settings, fs);
        out.notes.extend(skipped);
        let filtered = dsp::filtfilt(&grid.values, &biquads);
        let range = grid.range(window.from_s, window.to_s);
        out.samples = range.len();
        let raw_pts = grid.points(&grid.values)[range.clone()].to_vec();
        out.raw = thin(&raw_pts, MAX_OVERLAY_POINTS);
        if !biquads.is_empty() {
            let f_pts = grid.points(&filtered)[range].to_vec();
            out.filtered = thin(&f_pts, MAX_OVERLAY_POINTS);
            out.filters_applied = applied;
        }
        match spectrum_of(&grid, (window.from_s, window.to_s), settings) {
            Err(e) => out.error = Some(e),
            Ok(spectrum) => {
                if !biquads.is_empty() {
                    let copy = dsp::Grid {
                        values: filtered.clone(),
                        ..grid.clone()
                    };
                    if let Ok(f) = spectrum_of(&copy, (window.from_s, window.to_s), settings) {
                        out.spectrum_filtered = f
                            .freqs_hz
                            .iter()
                            .zip(&f.amplitude)
                            .map(|(f, a)| [round_to(*f, 4), *a])
                            .collect();
                    }
                }
                let found = dsp::peaks(&spectrum, &rules(settings, fs, t.prominence_db));
                let reference = reference_window.as_ref().and_then(|w| {
                    let s = spectrum_of(&grid, (w.from_s, w.to_s), settings).ok()?;
                    let p = dsp::peaks(&s, &rules(settings, fs, t.reference_prominence_db));
                    Some((s, p, w.label.to_lowercase()))
                });
                out.peaks = peak_rows(
                    &spectrum,
                    &found,
                    reference
                        .as_ref()
                        .map(|(s, p, name)| (s, p.as_slice(), name.as_str())),
                    &t,
                );
                if reference.is_none() {
                    out.notes.push(
                        "No reference window spectrum (too few samples there): peaks are flagged by sharpness only."
                            .into(),
                    );
                }
                out.resolution_hz = Some(round_to(spectrum.resolution_hz, 4));
                out.segment_samples = Some(spectrum.segment);
                out.segments = Some(spectrum.segments);
                out.spectrum = spectrum
                    .freqs_hz
                    .iter()
                    .zip(&spectrum.amplitude)
                    .map(|(f, a)| [round_to(*f, 4), *a])
                    .collect();
                if out.peaks.is_empty() {
                    out.notes.push(format!(
                        "No peak stands {:.0} dB above the noise floor between {:.0} Hz and {:.0} Hz.",
                        t.prominence_db,
                        t.min_hz,
                        t.max_hz.unwrap_or(0.95 * fs / 2.0)
                    ));
                }
            }
        }
        channels.push(out);
        grids.push((channel, Some((grid, filtered))));
    }
    let mut suggested_notches: Vec<Notch> = Vec::new();
    for c in &channels {
        for p in c.peaks.iter().filter(|p| p.likely_stand_resonance) {
            let bins = c.resolution_hz.unwrap_or(0.0);
            if !suggested_notches
                .iter()
                .any(|n| same_frequency(n.freq_hz, p.freq_hz, bins, &t))
                && suggested_notches.len() < MAX_NOTCHES
            {
                suggested_notches.push(p.suggested_notch);
            }
        }
    }
    let (mut derived, mut thrust_raw, mut thrust_filtered) = (Vec::new(), Vec::new(), Vec::new());
    if settings.filtering() {
        let pick = |c: Channel, filtered: bool| -> Vec<(f64, f64)> {
            grids
                .iter()
                .find(|(k, _)| *k == c)
                .and_then(|(_, g)| g.as_ref())
                .map(|(g, f)| g.points(if filtered { f } else { &g.values }))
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
        match (raw, fil) {
            (Ok(r), Ok(f)) => {
                derived = derived_rows(&r, &f, &t);
                let curve = |c: &[(f64, f64)]| -> Vec<[f64; 2]> {
                    c.iter()
                        .map(|(t, v)| [round_to(*t, 3), round_to(*v, 1)])
                        .collect()
                };
                thrust_raw = curve(&r.curve);
                thrust_filtered = curve(&f.curve);
            }
            (Err(e), _) | (_, Err(e)) => {
                notes.push(format!("The burn values could not be computed: {e}"));
            }
        }
    }
    if ctx.simulated {
        notes.push("Simulated data source: not a measurement of the stand.".into());
    }
    Ok(Analysis {
        format: FORMAT.into(),
        version: 1,
        source_id: ctx.source_id,
        label: ctx.label,
        simulated: ctx.simulated,
        ignition_ms: t0,
        ignition_source,
        burn_end_s,
        settings: settings.clone(),
        settings_origin: ctx.settings_origin,
        saved: ctx.saved,
        can_save: ctx.can_save,
        windows,
        window,
        reference_window,
        channels,
        filter_label: filter_label(settings),
        derived,
        thrust_raw,
        thrust_filtered,
        suggested_notches,
        notes,
    })
}

fn derived_rows(
    raw: &thrust::Thrust,
    filtered: &thrust::Thrust,
    t: &Thresholds,
) -> Vec<DerivedRow> {
    let rows = [
        (
            "peak_thrust",
            "Peak thrust",
            "N",
            raw.peak_thrust_n,
            filtered.peak_thrust_n,
            1,
        ),
        (
            "total_impulse",
            "Total impulse",
            "N·s",
            raw.total_impulse_ns,
            filtered.total_impulse_ns,
            1,
        ),
        (
            "burn_time",
            "Burn time",
            "s",
            raw.burn_time_s,
            filtered.burn_time_s,
            3,
        ),
        (
            "average_thrust",
            "Average thrust",
            "N",
            raw.average_thrust_n,
            filtered.average_thrust_n,
            1,
        ),
    ];
    rows.into_iter()
        .map(|(key, label, unit, r, f, digits)| {
            let change_pct = (r.abs() > 1e-9).then(|| round_to((f - r) / r * 100.0, 3));
            let flag = (key == "total_impulse"
                && change_pct.is_some_and(|p| p.abs() > t.impulse_change_limit_pct))
            .then(|| {
                format!(
                    "The filter changes the impulse by more than {} %: it removes more than oscillation. Check the notch frequencies and Q, or the low-pass.",
                    t.impulse_change_limit_pct
                )
            });
            DerivedRow {
                key: key.into(),
                label: label.into(),
                unit: unit.into(),
                raw: round_to(r, digits),
                filtered: round_to(f, digits),
                change: round_to(f - r, digits),
                change_pct,
                flag,
            }
        })
        .collect()
}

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
    let _ = writeln!(s, "# filter,{}", cell(&a.filter_label));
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
    s += "\nsection,channel,freq_hz,amplitude,floor,prominence_db,width_hz,q,narrow,in_reference_window,likely_stand_resonance\n";
    for c in &a.channels {
        for p in &c.peaks {
            let _ = writeln!(
                s,
                "peak,{},{},{},{},{},{},{},{},{},{}",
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
                p.likely_stand_resonance
            );
        }
    }
    s += "\nsection,channel,freq_hz,amplitude_kg\n";
    for c in &a.channels {
        for [f, amp] in &c.spectrum {
            let _ = writeln!(s, "spectrum,{},{f},{amp}", c.key);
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
        "<p>Window: {} ({} s to {} s from ignition). Filter: {}. The filtered series is derived; the recorded samples are unchanged.</p>",
        escape(&a.window.label),
        a.window.from_s,
        a.window.to_s,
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
            "<p>{} samples at {:.1} Hz, resolution {:.3} Hz{}.</p>",
            c.samples,
            c.sample_rate_hz.unwrap_or_default(),
            c.resolution_hz.unwrap_or_default(),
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
