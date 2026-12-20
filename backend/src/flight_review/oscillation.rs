//! Load-cell FFT analysis of a burn (docs/loadcell-oscillation.md): after a
//! test fire or flight, the spectrum of each stand load cell over a chosen
//! window of the recording at fine, even frequency steps, its dominant peaks
//! (with likely stand resonances flagged), a spectrogram over the burn, the
//! spectra of the quiet, burn and tail windows, and a zero-phase notch /
//! low-pass filter of the derived thrust with the change it makes to the
//! burn's values. The recommended filter (the notches of the stand
//! resonances found and a low-pass kept above the thrust's own bandwidth)
//! is on by default; Off and Manual stay available, and the choice is saved
//! per recording. Custom FFT runs (`custom.rs`) and the export ZIP
//! (`export.rs`) work on the same recorded data.
//!
//! All signal processing is the station's one shared implementation,
//! `crate::spectral`. Recorded data only: nothing here reads the live cache,
//! sends a command or changes a recording. The recorded samples are never
//! changed; the filtered series is a separate, labelled copy. The only
//! things written are the analysis' own settings and saved runs per
//! recording (`store.rs`).
use crate::burn_report::merge::{Channel, Sample, Source};
use crate::burn_report::{self, Inputs, thrust};
use crate::spectral::estimate::{self, Request, Spectrogram};
use crate::spectral::window::Window;
use crate::spectral::{self, filter, grid, peaks as peak_finder};
use serde::{Deserialize, Serialize};

pub(crate) mod custom;
#[cfg(test)]
mod custom_tests;
pub(crate) mod export;
#[cfg(test)]
mod export_tests;
mod recommend;
pub(crate) mod report;
pub(crate) mod routes;
pub(crate) mod store;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use report::{csv, html_section};

pub(crate) const FORMAT: &str = "seds-gs-loadcell-oscillation";
pub(crate) const VERSION: u32 = 2;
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
/// The served spectrum's step: 0.1 Hz, or the resolution when coarser.
pub(crate) const SPECTRUM_STEP_HZ: f64 = 0.1;
/// The quiet/burn/tail spectra's step (or their resolution when coarser).
pub(crate) const WINDOW_SPECTRUM_STEP_HZ: f64 = 0.2;
/// Zero padding of the analysis spectrum: the power of two at or above
/// this many times the window's samples (as FlightForge).
pub(crate) const ANALYSIS_PAD: usize = 4;
/// The spectrogram: windows this long, overlapping by this much, from this
/// long before ignition to this long after the burn end.
pub(crate) const SPECTROGRAM_SEGMENT_S: f64 = 0.5;
pub(crate) const SPECTROGRAM_OVERLAP: f64 = 0.75;
pub(crate) const SPECTROGRAM_BEFORE_S: f64 = 1.0;
pub(crate) const SPECTROGRAM_AFTER_S: f64 = 2.0;
pub(crate) const SPECTROGRAM_ROWS: usize = 200;
pub(crate) const SPECTROGRAM_COLUMNS: usize = 240;

/// One notch filter.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notch {
    pub freq_hz: f64,
    /// Quality: the notch's −3 dB bandwidth is freq_hz / q.
    pub q: f64,
}

/// Which filter the analysis applies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterMode {
    /// Nothing is filtered; spectrum and peaks are still shown.
    Off,
    /// The recommended filter: notches at the stand resonances found and,
    /// when a broad ripple is left, a low-pass above the thrust's bandwidth.
    #[default]
    Auto,
    /// The notches and low-pass in the settings.
    Manual,
}

impl FilterMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Recommended",
            Self::Manual => "Manual",
        }
    }
}

/// Peak detection, flagging and recommendation thresholds
/// (docs/loadcell-oscillation.md section 3), saved with the settings.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thresholds {
    /// Peaks below this frequency are not listed (the thrust curve's own
    /// shape fills the lowest bins), Hz.
    pub min_hz: f64,
    /// Peaks above this are not listed; None: 95 % of the Nyquist frequency.
    pub max_hz: Option<f64>,
    /// A peak stands at least this far above the local median, dB (14 dB,
    /// about five times: FlightForge's rule; a single periodogram's noise
    /// passes 10 dB about once in a thousand bins).
    pub prominence_db: f64,
    /// The local median is taken over ± this many Hz.
    pub floor_halfwidth_hz: f64,
    pub max_peaks: usize,
    /// A peak at least this sharp (Q) and at most `narrow_widths` times the
    /// window's own main lobe wide counts as narrow: a likely stand
    /// resonance.
    pub resonance_q: f64,
    pub narrow_widths: f64,
    /// In the reference window, a peak at the same frequency standing this
    /// far above the floor counts as present there, dB.
    pub reference_prominence_db: f64,
    /// Same frequency: within this many percent (and at least two
    /// resolution steps).
    pub match_tolerance_pct: f64,
    /// The filtered impulse differing from the raw one by more than this is
    /// flagged, %.
    pub impulse_change_limit_pct: f64,
    /// Notches are recommended only above this many times the thrust's own
    /// bandwidth (0.35 / its fastest rise or fall).
    pub notch_bandwidth_factor: f64,
    /// The recommended low-pass sits at this many times the thrust's own
    /// bandwidth (never below four times it), when the ripple left after the
    /// notches is more than `broadband_share` of the peak load.
    pub lowpass_bandwidth_factor: f64,
    pub broadband_share: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            min_hz: 3.0,
            max_hz: None,
            prominence_db: 14.0,
            floor_halfwidth_hz: 5.0,
            max_peaks: 10,
            resonance_q: 8.0,
            narrow_widths: 2.0,
            reference_prominence_db: 6.0,
            match_tolerance_pct: 3.0,
            impulse_change_limit_pct: 1.0,
            notch_bandwidth_factor: 2.0,
            lowpass_bandwidth_factor: 8.0,
            broadband_share: 0.02,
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
    pub mode: FilterMode,
    /// Manual: the notches and low-pass (ignored otherwise).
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
            mode: FilterMode::Auto,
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
            check_range(self.custom_from_s, self.custom_to_s)?;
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
        if self.mode == FilterMode::Manual && self.notches.is_empty() && self.lowpass_hz.is_none() {
            return Err("Manual filtering needs a notch or a low-pass.".into());
        }
        let t = &self.thresholds;
        let ok = positive(t.min_hz) || t.min_hz == 0.0;
        if !ok
            || t.max_hz.is_some_and(|m| !positive(m) || m <= t.min_hz)
            || !t.prominence_db.is_finite()
            || !positive(t.floor_halfwidth_hz)
            || !(1..=32).contains(&t.max_peaks)
            || !positive(t.resonance_q)
            || !positive(t.narrow_widths)
            || !t.reference_prominence_db.is_finite()
            || !(t.match_tolerance_pct.is_finite() && t.match_tolerance_pct >= 0.0)
            || !positive(t.impulse_change_limit_pct)
            || !positive(t.notch_bandwidth_factor)
            || !(t.lowpass_bandwidth_factor.is_finite() && t.lowpass_bandwidth_factor >= 4.0)
            || !positive(t.broadband_share)
        {
            return Err("A threshold is out of range.".into());
        }
        Ok(())
    }
}

/// A time range within the analysed span, s from ignition.
pub(crate) fn check_range(from: Option<f64>, to: Option<f64>) -> Result<(f64, f64), String> {
    let (Some(from), Some(to)) = (from, to) else {
        return Err("A custom range needs a start and an end.".into());
    };
    if !(from.is_finite() && to.is_finite() && to > from) {
        return Err("The range must end after it starts.".into());
    }
    if from < SPAN_S.0 || to > SPAN_S.1 {
        return Err(format!(
            "The range must lie within {} s to {} s of ignition.",
            SPAN_S.0, SPAN_S.1
        ));
    }
    Ok((from, to))
}

/// A window of the recording, s from the ignition reference.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: String,
    pub label: String,
    pub from_s: f64,
    pub to_s: f64,
}

pub(crate) fn round_to(v: f64, digits: i32) -> f64 {
    let p = 10f64.powi(digits);
    (v * p).round() / p
}

/// The windows the analysis offers for a burn ending at `burn_end_s`, and
/// the custom one when the settings hold it.
pub(crate) fn window_choices(burn_end_s: f64, settings: &Settings) -> Vec<WindowInfo> {
    let end = burn_end_s.max(0.5);
    let r = |v: f64| round_to(v, 3);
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
            to_s: r(end),
        },
        WindowInfo {
            id: "tail".into(),
            label: "Tail-off".into(),
            from_s: r((end - TAIL_BEFORE_S).max(0.0)),
            to_s: r(end + TAIL_AFTER_S),
        },
    ];
    let (from, to) = match (settings.custom_from_s, settings.custom_to_s) {
        (Some(f), Some(t)) => (f, t),
        _ => (0.0, r(end)),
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
    /// The median of the spectrum around the peak.
    pub floor: f64,
    /// Height above that median, dB.
    pub prominence_db: f64,
    /// Measured half-power width, and the part beyond the window's own main
    /// lobe, Hz.
    pub width_hz: Option<f64>,
    pub excess_width_hz: Option<f64>,
    pub q: Option<f64>,
    /// The peak is no wider than the window's main lobe: Q is at least `q`.
    pub q_lower_bound: bool,
    pub narrow: bool,
    /// Present in the reference window too (None: no reference spectrum).
    pub in_reference_window: Option<bool>,
    pub likely_stand_resonance: bool,
    /// A notch of the applied filter is on it.
    pub notched: bool,
    /// The notch the analysis suggests for it.
    pub suggested_notch: Notch,
    /// Why it is flagged, as shown.
    pub reasons: Vec<String>,
}

/// One of the quiet, burn and tail spectra.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowSpectrum {
    pub id: String,
    pub label: String,
    pub from_s: f64,
    pub to_s: f64,
    pub resolution_hz: f64,
    pub step_hz: f64,
    /// (Hz, amplitude), peak-held at `step_hz`.
    pub spectrum: Vec<[f64; 2]>,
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
    /// The spectrum's window ("Blackman-Harris (4-term)") and detrend.
    pub window_name: String,
    pub detrend: String,
    pub fft_size: Option<usize>,
    /// sample rate / samples, Hz.
    pub resolution_hz: Option<f64>,
    pub enbw_bins: Option<f64>,
    /// ENBW × resolution, Hz.
    pub effective_resolution_hz: Option<f64>,
    /// The window's half-power main-lobe width, Hz: a pure sine's width.
    pub window_width_hz: Option<f64>,
    /// The served spectrum's step, Hz (0.1 Hz, or the resolution when
    /// coarser; each point the highest bin within half a step).
    pub step_hz: Option<f64>,
    /// (Hz, amplitude in `unit`), 0 Hz to Nyquist.
    pub spectrum: Vec<[f64; 2]>,
    /// The same of the filtered copy (empty without a filter).
    pub spectrum_filtered: Vec<[f64; 2]>,
    pub window_spectra: Vec<WindowSpectrum>,
    pub spectrogram: Option<Spectrogram>,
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
    /// Set when the change is more than the analysis allows (the impulse).
    pub flag: Option<String>,
}

/// Who saved the settings and when.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub saved_by: String,
    pub saved_ms: i64,
}

/// The recommended filter and why.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub notches: Vec<Notch>,
    pub lowpass_hz: Option<f64>,
    /// 0.35 / the thrust's fastest rise or fall, Hz.
    pub envelope_bandwidth_hz: Option<f64>,
    /// Notches are recommended from here up, Hz.
    pub notch_from_hz: Option<f64>,
    /// RMS ripple in the middle of the burn left after the notches, `kg`.
    pub ripple_kg: Option<f64>,
    pub reasons: Vec<String>,
}

/// The whole analysis of one recording.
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
    /// The caller may save settings and runs (the station's check; save
    /// controls are hidden otherwise).
    pub can_save: bool,
    pub windows: Vec<WindowInfo>,
    pub window: WindowInfo,
    /// The window peaks are compared against: the quiet window, or the burn
    /// when the quiet window is analysed.
    pub reference_window: Option<WindowInfo>,
    pub channels: Vec<ChannelResult>,
    pub mode: FilterMode,
    pub mode_label: String,
    /// A filter was applied (the recommended one may find nothing to do).
    pub applied: bool,
    pub recommended: Recommendation,
    /// The applied filter, as shown ("Notch 37.0 Hz (Q 20), low-pass 80
    /// Hz"); empty without one.
    pub filter_label: String,
    /// How much the filter changed the total impulse, %.
    pub impulse_change_pct: Option<f64>,
    /// Peak thrust, total impulse, burn time and average thrust from the
    /// unfiltered and the filtered load cells (the burn report's thrust
    /// computation on both); empty without a filter.
    pub derived: Vec<DerivedRow>,
    /// (s from ignition, N): the burn report's thrust curve from the
    /// unfiltered and the filtered load cells; empty without a filter.
    pub thrust_raw: Vec<[f64; 2]>,
    pub thrust_filtered: Vec<[f64; 2]>,
    /// Notches for every likely stand resonance found in the burn (the
    /// recommended notches).
    pub suggested_notches: Vec<Notch>,
    /// What custom FFT runs can use (`custom.rs`).
    pub fft: custom::Options,
    /// The custom runs saved with this recording.
    pub runs: Vec<store::SavedRun>,
    pub notes: Vec<String>,
}

fn channel_names(channel: Channel) -> (&'static str, &'static str, &'static str) {
    match channel {
        Channel::Kg1000 => ("kg1000", "Thrust load cell (KG1000)", "kg"),
        Channel::Kg50 => ("kg50", "Fill load cell (KG50)", "kg"),
        Channel::Tank => ("tank", "Tank pressure", "psi"),
        Channel::Chamber => ("chamber", "Chamber pressure", "psi"),
    }
}

/// The span's samples of one channel, s from `t0_ms`, the over-range
/// markers left out and the sources seen.
pub(crate) fn span_samples(samples: &[Sample], t0_ms: i64) -> (Vec<(f64, f64, Source)>, usize) {
    let (lo, hi) = (
        t0_ms + (SPAN_S.0 * 1000.0) as i64,
        t0_ms + (SPAN_S.1 * 1000.0) as i64,
    );
    let mut over = 0;
    let mut pts = Vec::new();
    for s in samples.iter().filter(|s| s.t_ms >= lo && s.t_ms <= hi) {
        if !s.value.is_finite() {
            over += 1;
            continue;
        }
        pts.push(((s.t_ms - t0_ms) as f64 / 1000.0, s.value, s.source));
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    (pts, over)
}

fn span_points(samples: &[Sample], t0_ms: i64) -> (Vec<(f64, f64)>, usize, Vec<Source>) {
    let (pts, over) = span_samples(samples, t0_ms);
    let mut sources: Vec<Source> = Vec::new();
    for p in &pts {
        if !sources.contains(&p.2) {
            sources.push(p.2);
        }
    }
    (pts.into_iter().map(|p| (p.0, p.1)).collect(), over, sources)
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

/// The filter in effect: notches and low-pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Filter {
    pub notches: Vec<Notch>,
    pub lowpass_hz: Option<f64>,
}

impl Filter {
    pub(crate) fn is_empty(&self) -> bool {
        self.notches.is_empty() && self.lowpass_hz.is_none()
    }
    /// The sections for one sample rate, their labels and the filters left
    /// out (at or above that rate's Nyquist frequency).
    fn sections(&self, fs: f64) -> (Vec<filter::Biquad>, Vec<String>, Vec<String>) {
        let (mut out, mut applied, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
        for n in &self.notches {
            let label = format!("Notch {:.1} Hz (Q {})", n.freq_hz, round_to(n.q, 1));
            match filter::Biquad::notch(n.freq_hz, n.q, fs) {
                Some(s) => {
                    out.push(s);
                    applied.push(label);
                }
                None => skipped.push(format!(
                    "{label} left out: at or above half the {fs:.0} Hz sample rate"
                )),
            }
        }
        if let Some(fc) = self.lowpass_hz {
            let label = format!("Low-pass {fc:.1} Hz");
            match filter::Biquad::lowpass(fc, fs) {
                // Run forward and backward: a 4th-order zero-phase response.
                Some(s) => {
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
    pub(crate) fn label(&self) -> String {
        let mut parts: Vec<String> = self
            .notches
            .iter()
            .map(|n| format!("notch {:.1} Hz (Q {})", n.freq_hz, round_to(n.q, 1)))
            .collect();
        if let Some(fc) = self.lowpass_hz {
            parts.push(format!("low-pass {fc:.1} Hz"));
        }
        let text = parts.join(", ");
        let mut chars = text.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        }
    }
}

/// The analysis spectrum of a window: one periodogram over the window,
/// linearly detrended, Blackman-Harris (4-term), zero-padded to the power of
/// two at or above four times its samples (FlightForge's convention).
pub(crate) fn analysis_spectrum(values: &[f64], fs: f64) -> Result<estimate::Estimate, String> {
    estimate::estimate(
        values,
        fs,
        &Request {
            window: Window::default(),
            pad: ANALYSIS_PAD,
            ..Request::default()
        },
    )
}

fn spectrum_of(grid: &grid::Grid, window: (f64, f64)) -> Result<estimate::Estimate, String> {
    let range = grid.range(window.0, window.1);
    let n = range.len();
    let fs = grid.sample_rate_hz();
    if n < estimate::MIN_SEGMENT {
        return Err(format!(
            "The window holds {n} samples at {fs:.0} Hz; a spectrum needs at least {}.",
            estimate::MIN_SEGMENT
        ));
    }
    analysis_spectrum(&grid.values[range], fs)
}

fn peaks_of(
    e: &estimate::Estimate,
    t: &Thresholds,
    prominence_db: f64,
    min_hz: f64,
) -> Vec<peak_finder::Peak> {
    let fs = e.plan.sample_rate_hz;
    let s = peak_finder::Spectrum {
        amplitude: &e.amplitude,
        step_hz: e.plan.step_hz,
        resolution_hz: e.plan.resolution_hz,
        window_width_hz: e.plan.half_power_bins * e.plan.resolution_hz,
    };
    peak_finder::peaks(
        &s,
        &peak_finder::PeakRules {
            min_hz,
            max_hz: t.max_hz.unwrap_or(0.95 * fs / 2.0),
            prominence_db,
            floor_halfwidth_hz: t.floor_halfwidth_hz,
            max_peaks: t.max_peaks,
        },
    )
}

/// The suggested notch for a peak: twice its excess width (at least four
/// effective resolution steps, for an error of a few steps in its
/// frequency) as the notch bandwidth, Q 2 to 50.
fn suggested_notch(p: &peak_finder::Peak, e: &estimate::Estimate) -> Notch {
    let res = e.plan.effective_resolution_hz;
    let bandwidth = (2.0 * p.excess_width_hz.unwrap_or(0.0)).max(4.0 * res);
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
    e: &estimate::Estimate,
    found: &[peak_finder::Peak],
    reference: Option<(&estimate::Estimate, &[peak_finder::Peak], &str)>,
    t: &Thresholds,
) -> Vec<PeakRow> {
    let own = e.plan.half_power_bins * e.plan.resolution_hz;
    found
        .iter()
        .map(|p| {
            let narrow = p.q.is_some_and(|q| q >= t.resonance_q)
                && p.width_hz.is_some_and(|w| w <= t.narrow_widths * own);
            let in_reference = reference.map(|(rs, rp, _)| {
                let bins = e
                    .plan
                    .effective_resolution_hz
                    .max(rs.plan.effective_resolution_hz);
                rp.iter()
                    .any(|r| same_frequency(p.freq_hz, r.freq_hz, bins, t))
            });
            let mut reasons = Vec::new();
            if narrow {
                reasons.push(format!(
                    "Narrow peak (Q {}{:.0}): typical of a structural resonance",
                    if p.q_lower_bound { "at least " } else { "" },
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
                excess_width_hz: p.excess_width_hz.map(|w| round_to(w, 3)),
                q: p.q.map(|q| round_to(q, 1)),
                q_lower_bound: p.q_lower_bound,
                narrow,
                in_reference_window: in_reference,
                likely_stand_resonance: narrow || in_reference == Some(true),
                notched: false,
                suggested_notch: suggested_notch(p, e),
                reasons,
            }
        })
        .collect()
}

/// The ignition reference and burn end the analysis windows hang on: the
/// burn report's ignition detection and thrust computation over these
/// inputs.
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
    pub runs: Vec<store::SavedRun>,
    /// The recording's network-only inputs, for the custom runs' sources.
    pub network: Option<std::sync::Arc<Inputs>>,
}

/// One load cell's grid, its filtered copy and its spectra in full, for the
/// export.
#[derive(Clone, Debug)]
pub(crate) struct ChannelData {
    pub channel: Channel,
    /// As read: (s from ignition, value, source).
    pub read: Vec<(f64, f64, Source)>,
    pub grid: Option<grid::Grid>,
    pub filtered: Vec<f64>,
    pub spectrum: Option<estimate::Estimate>,
    pub spectrum_filtered: Option<estimate::Estimate>,
}

/// The analysis and its full-resolution data.
pub(crate) struct Computed {
    pub analysis: Analysis,
    pub channels: Vec<ChannelData>,
}

/// The inputs with the HTFP live stream resolved, as the burn report reads
/// them.
pub(crate) fn resolved(inputs: &Inputs) -> std::borrow::Cow<'_, Inputs> {
    if inputs.htfp_live.is_empty() {
        std::borrow::Cow::Borrowed(inputs)
    } else {
        let mut copy = inputs.clone();
        copy.resolve_live();
        std::borrow::Cow::Owned(copy)
    }
}

/// Analyses the load cells of `inputs` with `settings`. `inputs` is only
/// read: the filtered series are new copies.
pub(crate) fn analyze(
    inputs: &Inputs,
    settings: &Settings,
    ctx: Context,
) -> Result<Analysis, String> {
    compute(inputs, settings, ctx).map(|c| c.analysis)
}

/// [`analyze`] with the full-resolution data kept.
pub(crate) fn compute(
    inputs: &Inputs,
    settings: &Settings,
    ctx: Context,
) -> Result<Computed, String> {
    settings.validate()?;
    let inputs = resolved(inputs);
    let inputs = inputs.as_ref();
    let (t0, ignition_source, burn_end_s) = burn_reference(inputs)?;
    let windows = window_choices(burn_end_s, settings);
    let window = windows
        .iter()
        .find(|w| w.id == settings.window)
        .cloned()
        .ok_or("Unknown window.")?;
    let burn_window = windows
        .iter()
        .find(|w| w.id == "burn")
        .cloned()
        .ok_or("No burn window.")?;
    let reference_window = windows
        .iter()
        .find(|w| w.id == if window.id == "pre" { "burn" } else { "pre" })
        .cloned();
    let t = settings.thresholds;
    let mut notes = Vec::new();
    // First pass: grids, spectra and peaks; the filter needs every channel's
    // peaks and the thrust's bandwidth.
    let mut data: Vec<ChannelData> = Vec::new();
    let mut results: Vec<ChannelResult> = Vec::new();
    let mut burn_peaks: Vec<(estimate::Estimate, Vec<PeakRow>)> = Vec::new();
    let bandwidth = recommend::envelope_bandwidth(inputs, t0, burn_end_s);
    let notch_from = bandwidth
        .map(|bw| (t.notch_bandwidth_factor * bw).max(t.min_hz))
        .unwrap_or(t.min_hz);
    for channel in [Channel::Kg1000, Channel::Kg50] {
        let (key, label, unit) = channel_names(channel);
        let samples = inputs.channels.get(&channel).map_or(&[][..], Vec::as_slice);
        let (read, over) = span_samples(samples, t0);
        let pts: Vec<(f64, f64)> = read.iter().map(|p| (p.0, p.1)).collect();
        let mut sources: Vec<Source> = Vec::new();
        for p in &read {
            if !sources.contains(&p.2) {
                sources.push(p.2);
            }
        }
        let mut out = ChannelResult {
            key: key.into(),
            label: label.into(),
            unit: unit.into(),
            sources: sources
                .iter()
                .map(|s| s.label(channel).to_owned())
                .collect(),
            over_range_samples: over,
            window_name: Window::default().name(),
            detrend: spectral::Detrend::Linear.label().into(),
            ..ChannelResult::default()
        };
        let mut cd = ChannelData {
            channel,
            read,
            grid: None,
            filtered: Vec::new(),
            spectrum: None,
            spectrum_filtered: None,
        };
        let Some(grid) = grid::uniform(&pts) else {
            out.error = Some("No samples around the burn.".into());
            results.push(out);
            data.push(cd);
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
        let range = grid.range(window.from_s, window.to_s);
        out.samples = range.len();
        out.raw = thin(&grid.points(&grid.values)[range], MAX_OVERLAY_POINTS);
        let burn = spectrum_of(&grid, (burn_window.from_s, burn_window.to_s)).ok();
        let pre = windows
            .iter()
            .find(|w| w.id == "pre")
            .and_then(|w| spectrum_of(&grid, (w.from_s, w.to_s)).ok());
        if let Some(b) = &burn {
            let found = peaks_of(b, &t, t.prominence_db, notch_from);
            let reference = pre
                .as_ref()
                .map(|s| (s, peaks_of(s, &t, t.reference_prominence_db, t.min_hz)));
            let rows = peak_rows(
                b,
                &found,
                reference
                    .as_ref()
                    .map(|(s, p)| (*s, p.as_slice(), "before ignition (quiet)")),
                &t,
            );
            burn_peaks.push((b.clone(), rows));
        }
        match spectrum_of(&grid, (window.from_s, window.to_s)) {
            Err(e) => out.error = Some(e),
            Ok(spectrum) => {
                let found = peaks_of(&spectrum, &t, t.prominence_db, t.min_hz);
                let reference = reference_window.as_ref().and_then(|w| {
                    let s = spectrum_of(&grid, (w.from_s, w.to_s)).ok()?;
                    let p = peaks_of(&s, &t, t.reference_prominence_db, t.min_hz);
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
                let p = &spectrum.plan;
                out.fft_size = Some(p.fft_size);
                out.resolution_hz = Some(round_to(p.resolution_hz, 5));
                out.enbw_bins = Some(round_to(p.enbw_bins, 4));
                out.effective_resolution_hz = Some(round_to(p.effective_resolution_hz, 5));
                out.window_width_hz = Some(round_to(p.half_power_bins * p.resolution_hz, 5));
                let step = SPECTRUM_STEP_HZ.max(p.resolution_hz);
                out.step_hz = Some(round_to(step, 5));
                out.spectrum = held(&spectrum.amplitude, p.step_hz, step, fs / 2.0);
                if out.peaks.is_empty() {
                    out.notes.push(format!(
                        "No peak stands {:.0} dB above the local median between {:.0} Hz and {:.0} Hz.",
                        t.prominence_db,
                        t.min_hz,
                        t.max_hz.unwrap_or(0.95 * fs / 2.0)
                    ));
                }
                cd.spectrum = Some(spectrum);
            }
        }
        for w in windows.iter().filter(|w| w.id != "custom") {
            if let Ok(s) = spectrum_of(&grid, (w.from_s, w.to_s)) {
                let step = WINDOW_SPECTRUM_STEP_HZ.max(s.plan.resolution_hz);
                out.window_spectra.push(WindowSpectrum {
                    id: w.id.clone(),
                    label: w.label.clone(),
                    from_s: w.from_s,
                    to_s: w.to_s,
                    resolution_hz: round_to(s.plan.resolution_hz, 5),
                    step_hz: round_to(step, 5),
                    spectrum: held(&s.amplitude, s.plan.step_hz, step, fs / 2.0),
                });
            }
        }
        let sg_range = grid.range(-SPECTROGRAM_BEFORE_S, burn_end_s + SPECTROGRAM_AFTER_S);
        let sg_start = grid.time(sg_range.start);
        out.spectrogram = estimate::spectrogram(
            &grid.values[sg_range],
            fs,
            sg_start,
            Window::default(),
            SPECTROGRAM_SEGMENT_S,
            SPECTROGRAM_OVERLAP,
            SPECTROGRAM_ROWS,
            SPECTROGRAM_COLUMNS,
        )
        .map(|mut s| {
            s.times_s.iter_mut().for_each(|v| *v = round_to(*v, 4));
            s.freqs_hz.iter_mut().for_each(|v| *v = round_to(*v, 3));
            s
        });
        cd.grid = Some(grid);
        results.push(out);
        data.push(cd);
    }
    // The recommended filter: the notches of every likely stand resonance in
    // the burn above the thrust's bandwidth, then a low-pass when a broad
    // ripple is left.
    let mut suggested_notches: Vec<Notch> = Vec::new();
    for (e, rows) in &burn_peaks {
        for p in rows.iter().filter(|p| p.likely_stand_resonance) {
            if !suggested_notches
                .iter()
                .any(|n| same_frequency(n.freq_hz, p.freq_hz, e.plan.effective_resolution_hz, &t))
                && suggested_notches.len() < MAX_NOTCHES
            {
                suggested_notches.push(p.suggested_notch);
            }
        }
    }
    let recommended = recommend::recommend(
        &data,
        &suggested_notches,
        bandwidth,
        notch_from,
        burn_end_s,
        &t,
    );
    let applied_filter = match settings.mode {
        FilterMode::Off => Filter::default(),
        FilterMode::Auto => Filter {
            notches: recommended.notches.clone(),
            lowpass_hz: recommended.lowpass_hz,
        },
        FilterMode::Manual => Filter {
            notches: settings.notches.clone(),
            lowpass_hz: settings.lowpass_hz,
        },
    };
    if settings.mode == FilterMode::Auto && applied_filter.is_empty() {
        notes.push("Recommended filter: no stand resonance stands out and no broad ripple is left, so nothing is filtered.".into());
    }
    // Second pass: filter each channel and take the filtered spectrum.
    for (out, cd) in results.iter_mut().zip(data.iter_mut()) {
        let Some(grid) = &cd.grid else { continue };
        let fs = grid.sample_rate_hz();
        let (biquads, applied, skipped) = applied_filter.sections(fs);
        out.notes.extend(skipped);
        let filtered = filter::filtfilt(&grid.values, &biquads);
        if !biquads.is_empty() {
            let range = grid.range(window.from_s, window.to_s);
            out.filtered = thin(&grid.points(&filtered)[range], MAX_OVERLAY_POINTS);
            out.filters_applied = applied;
            let copy = grid::Grid {
                values: filtered.clone(),
                ..grid.clone()
            };
            if let (Ok(f), Some(step)) = (
                spectrum_of(&copy, (window.from_s, window.to_s)),
                out.step_hz,
            ) {
                out.spectrum_filtered = held(&f.amplitude, f.plan.step_hz, step, fs / 2.0);
                cd.spectrum_filtered = Some(f);
            }
        }
        let tol = out.effective_resolution_hz.unwrap_or(0.0);
        for p in &mut out.peaks {
            p.notched = applied_filter
                .notches
                .iter()
                .filter(|n| filter::Biquad::notch(n.freq_hz, n.q, fs).is_some())
                .any(|n| same_frequency(n.freq_hz, p.freq_hz, tol, &t));
        }
        cd.filtered = filtered;
    }
    let applied = data.iter().any(|cd| cd.grid.is_some()) && !applied_filter.is_empty();
    let (mut derived, mut thrust_raw, mut thrust_filtered) = (Vec::new(), Vec::new(), Vec::new());
    if applied {
        let pick = |c: Channel, filtered: bool| -> Vec<(f64, f64)> {
            data.iter()
                .find(|d| d.channel == c)
                .and_then(|d| {
                    d.grid
                        .as_ref()
                        .map(|g| g.points(if filtered { &d.filtered } else { &g.values }))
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
    let impulse_change_pct = derived
        .iter()
        .find(|d| d.key == "total_impulse")
        .and_then(|d| d.change_pct);
    let fft = custom::options(inputs, ctx.network.as_deref(), t0);
    let analysis = Analysis {
        format: FORMAT.into(),
        version: VERSION,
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
        channels: results,
        mode: settings.mode,
        mode_label: settings.mode.label().into(),
        applied,
        recommended,
        filter_label: if applied {
            applied_filter.label()
        } else {
            String::new()
        },
        impulse_change_pct,
        derived,
        thrust_raw,
        thrust_filtered,
        suggested_notches,
        fft,
        runs: ctx.runs,
        notes,
    };
    Ok(Computed {
        analysis,
        channels: data,
    })
}

/// Peak-held points rounded for serving.
fn held(values: &[f64], step_hz: f64, out_step: f64, max_hz: f64) -> Vec<[f64; 2]> {
    spectral::peak_hold(values, step_hz, out_step, max_hz)
        .into_iter()
        .map(|[f, a]| [round_to(f, 4), sig(a, 6)])
        .collect()
}

/// `v` to `digits` significant digits.
pub(crate) fn sig(v: f64, digits: i32) -> f64 {
    if v == 0.0 || !v.is_finite() {
        return if v.is_finite() { 0.0 } else { v };
    }
    let mag = v.abs().log10().floor() as i32;
    round_to(v, digits - 1 - mag)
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
