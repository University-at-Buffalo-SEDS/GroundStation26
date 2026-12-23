//! Custom FFT runs on a recording's data (docs/loadcell-oscillation.md
//! section 6), without running the whole analysis again: the signal, its
//! source (board SD, network, or both merged as the burn report merges
//! them), the time range, window, single / Welch / multitaper, zero padding,
//! detrend and amplitude or PSD; under "Advanced" the parametric windows,
//! Welch confidence bands, the ADC and pre-ignition noise floors, the
//! cross-spectrum against a second signal and a zoom FFT over a band.
//! Everything is computed by `crate::spectral`; nothing is written except a
//! run saved on purpose (`store.rs`).
use super::{SPAN_S, Settings, check_range, round_to, sig, window_choices};
use crate::burn_report::Inputs;
use crate::burn_report::merge::{Channel, Sample, Source};
use crate::spectral::estimate::{self, Estimate, Method, Plan, Request, Weighting};
use crate::spectral::window::{self, Window, WindowKind};
use crate::spectral::{Detrend, cross, czt, grid, noise, peak_hold};
use serde::{Deserialize, Serialize};

/// At most this many points of a run's spectrum are served (its CSV holds
/// every bin).
pub(crate) const MAX_RUN_POINTS: usize = 8000;
const SIGNALS: [Channel; 4] = [
    Channel::Kg1000,
    Channel::Kg50,
    Channel::Chamber,
    Channel::Tank,
];
const SOURCES: [(&str, &str); 3] = [
    ("merged", "SD and network, merged"),
    ("sd", "Board SD file"),
    ("network", "Network telemetry"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scale {
    /// Sine amplitude, the signal's unit.
    #[default]
    Amplitude,
    /// One-sided power spectral density, unit²/Hz.
    Psd,
}

/// One custom run's settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunSpec {
    /// Shown in the legend; empty: made from the settings.
    pub label: String,
    /// `kg1000`, `kg50`, `chamber` or `tank`.
    pub signal: String,
    /// `merged`, `sd` or `network`.
    pub source: String,
    /// `pre`, `burn`, `tail` or `custom` (`from_s`, `to_s`).
    pub range: String,
    pub from_s: Option<f64>,
    pub to_s: Option<f64>,
    pub window: WindowKind,
    pub kaiser_beta: f64,
    pub sidelobe_db: f64,
    pub method: Method,
    /// Welch segment length, s.
    pub segment_s: f64,
    pub overlap_pct: f64,
    /// Zero padding, 1 to 8 times.
    pub pad: usize,
    pub detrend: Detrend,
    pub scale: Scale,
    /// Multitaper NW and K.
    pub nw: f64,
    pub tapers: usize,
    /// Multitaper weights: adaptive (default), eigenvalue or unweighted.
    pub weighting: Weighting,
    /// Welch or multitaper chi-squared band, % (None: no band).
    pub confidence_pct: Option<f64>,
    /// The ADC floor line: bits (24 = the ideal quantisation floor of a
    /// 24-bit ADC; fewer for its effective bits) over a full-scale span in
    /// the signal's unit (None: no line).
    pub adc_bits: f64,
    pub adc_span: Option<f64>,
    /// The measured floor: the same estimate before ignition, its running
    /// median.
    pub pre_floor: bool,
    /// Cross-spectrum against this second signal, same source and range.
    pub cross_signal: Option<String>,
    /// Zoom FFT over this band, with this many points.
    pub zoom_from_hz: Option<f64>,
    pub zoom_to_hz: Option<f64>,
    pub zoom_points: usize,
}

impl Default for RunSpec {
    fn default() -> Self {
        Self {
            label: String::new(),
            signal: "kg1000".into(),
            source: "merged".into(),
            range: "burn".into(),
            from_s: None,
            to_s: None,
            window: WindowKind::BlackmanHarris,
            kaiser_beta: window::DEFAULT_KAISER_BETA,
            sidelobe_db: window::DEFAULT_SIDELOBE_DB,
            method: Method::Single,
            segment_s: 1.0,
            overlap_pct: 50.0,
            pad: 4,
            detrend: Detrend::Linear,
            scale: Scale::Amplitude,
            nw: 4.0,
            tapers: 7,
            weighting: Weighting::Adaptive,
            confidence_pct: None,
            adc_bits: 24.0,
            adc_span: None,
            pre_floor: false,
            cross_signal: None,
            zoom_from_hz: None,
            zoom_to_hz: None,
            zoom_points: 2001,
        }
    }
}

fn channel_of(key: &str) -> Option<Channel> {
    SIGNALS.into_iter().find(|c| signal_names(*c).0 == key)
}

fn signal_names(c: Channel) -> (&'static str, &'static str, &'static str) {
    super::channel_names(c)
}

impl RunSpec {
    pub(crate) fn window(&self) -> Window {
        Window {
            kind: self.window,
            kaiser_beta: self.kaiser_beta,
            sidelobe_db: self.sidelobe_db,
        }
    }
    /// Refuses settings no run can use, with the reason.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.label.chars().count() > 80 {
            return Err("A run label is at most 80 characters.".into());
        }
        channel_of(&self.signal).ok_or_else(|| format!("Unknown signal {:?}.", self.signal))?;
        if !SOURCES.iter().any(|(id, _)| *id == self.source) {
            return Err(format!("Unknown source {:?}.", self.source));
        }
        match self.range.as_str() {
            "pre" | "burn" | "tail" => {}
            "custom" => {
                check_range(self.from_s, self.to_s)?;
            }
            other => return Err(format!("Unknown range {other:?}.")),
        }
        self.window().validate()?;
        if self.method == Method::Welch {
            if !(self.segment_s.is_finite()
                && self.segment_s > 0.0
                && self.segment_s <= SPAN_S.1 - SPAN_S.0)
            {
                return Err("The Welch segment must be longer than 0 s and fit the span.".into());
            }
            if !(self.overlap_pct.is_finite() && (0.0..=90.0).contains(&self.overlap_pct)) {
                return Err("The overlap must be 0 to 90 %.".into());
            }
        }
        if !(1..=8).contains(&self.pad) {
            return Err("Zero padding must be 1 to 8 times.".into());
        }
        if let Some(c) = self.confidence_pct
            && !(c.is_finite() && (50.0..=99.9).contains(&c))
        {
            return Err("The confidence level must be 50 to 99.9 %.".into());
        }
        if !(self.adc_bits.is_finite() && (1.0..=32.0).contains(&self.adc_bits)) {
            return Err("The ADC bits must be 1 to 32.".into());
        }
        if let Some(s) = self.adc_span
            && !(s.is_finite() && s > 0.0)
        {
            return Err("The ADC full-scale span must be above 0.".into());
        }
        if let Some(other) = &self.cross_signal {
            channel_of(other).ok_or_else(|| format!("Unknown signal {other:?}."))?;
            if *other == self.signal {
                return Err("Choose a second signal other than the first.".into());
            }
        }
        match (self.zoom_from_hz, self.zoom_to_hz) {
            (None, None) => {}
            (Some(a), Some(b)) if a.is_finite() && b.is_finite() && a >= 0.0 && b > a => {
                if !(16..=czt::MAX_ZOOM_POINTS).contains(&self.zoom_points) {
                    return Err(format!("A zoom has 16 to {} points.", czt::MAX_ZOOM_POINTS));
                }
            }
            _ => return Err("The zoom band needs a start and an end above it.".into()),
        }
        Ok(())
    }
    /// The estimate request for a signal at `fs`.
    pub(crate) fn request(&self, fs: f64) -> Request {
        Request {
            window: self.window(),
            method: self.method,
            segment: (self.segment_s * fs).round() as usize,
            overlap: self.overlap_pct / 100.0,
            pad: self.pad,
            detrend: self.detrend,
            nw: self.nw,
            tapers: self.tapers,
            weighting: self.weighting,
        }
    }
    /// The legend label: the given one, else made from the settings.
    pub(crate) fn display_label(&self) -> String {
        if !self.label.trim().is_empty() {
            return self.label.trim().to_owned();
        }
        let signal = channel_of(&self.signal).map_or(self.signal.as_str(), |c| signal_names(c).0);
        let method = match self.method {
            Method::Single => "single".to_owned(),
            Method::Welch => format!("Welch {} s", trim(self.segment_s)),
            Method::Multitaper => format!("multitaper NW {} K {}", trim(self.nw), self.tapers),
        };
        format!("{signal} {} {} {method}", self.source, self.window().name())
    }
}

fn trim(v: f64) -> String {
    let t = format!("{v:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// One source of one signal, as the run form offers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceInfo {
    pub id: String,
    pub label: String,
    pub available: bool,
    /// Why it is not available, as shown.
    pub reason: Option<String>,
    pub sample_rate_hz: Option<f64>,
    /// The span its samples cover, s from ignition.
    pub from_s: Option<f64>,
    pub to_s: Option<f64>,
    pub samples: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignalInfo {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub sources: Vec<SourceInfo>,
}

/// A parametric window's parameter, as the form shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowParameter {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub default: f64,
    pub min: f64,
    pub max: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowOption {
    pub id: String,
    pub label: String,
    pub advanced: bool,
    /// At the default parameter, for long windows.
    pub coherent_gain: f64,
    pub enbw_bins: f64,
    pub half_power_bins: f64,
    pub parameter: Option<WindowParameter>,
}

/// What custom runs can use.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub signals: Vec<SignalInfo>,
    pub windows: Vec<WindowOption>,
    pub max_points: usize,
    pub defaults: Option<RunSpec>,
}

/// The windows offered and their corrections (long-window values).
pub(crate) fn window_options() -> Vec<WindowOption> {
    window::ALL
        .into_iter()
        .map(|kind| {
            let w = Window::of(kind);
            let p = w.properties(65_537);
            WindowOption {
                id: kind.id().into(),
                label: kind.label().into(),
                advanced: kind.advanced(),
                coherent_gain: round_to(p.coherent_gain, 5),
                enbw_bins: round_to(p.enbw_bins, 4),
                half_power_bins: round_to(p.half_power_bins, 3),
                parameter: match kind {
                    WindowKind::Kaiser => Some(WindowParameter {
                        key: "kaiser_beta".into(),
                        label: "Kaiser β".into(),
                        unit: String::new(),
                        default: window::DEFAULT_KAISER_BETA,
                        min: 0.0,
                        max: 50.0,
                    }),
                    WindowKind::DolphChebyshev => Some(WindowParameter {
                        key: "sidelobe_db".into(),
                        label: "Sidelobe level".into(),
                        unit: "dB".into(),
                        default: window::DEFAULT_SIDELOBE_DB,
                        min: 20.0,
                        max: 300.0,
                    }),
                    _ => None,
                },
            }
        })
        .collect()
}

fn is_sd(s: Source) -> bool {
    matches!(s, Source::DaqSd | Source::HtfpSd)
}

/// The samples of one signal from one source.
fn samples_of<'a>(
    inputs: &'a Inputs,
    network: Option<&'a Inputs>,
    c: Channel,
    source: &str,
) -> Result<Vec<Sample>, String> {
    let merged = inputs.channels.get(&c).map_or(&[][..], Vec::as_slice);
    let out: Vec<Sample> = match source {
        "merged" => merged.to_vec(),
        "sd" => merged.iter().copied().filter(|s| is_sd(s.source)).collect(),
        "network" => match network {
            Some(n) => n.channels.get(&c).cloned().unwrap_or_default(),
            None => merged
                .iter()
                .copied()
                .filter(|s| !is_sd(s.source))
                .collect(),
        },
        _ => Vec::new(),
    };
    if out.is_empty() {
        return Err(match source {
            "sd" => "No board SD samples of this signal in the recording.".into(),
            "network" => "No network samples of this signal in the recording.".into(),
            _ => "No samples of this signal in the recording.".into(),
        });
    }
    Ok(out)
}

/// The median sample rate of points, Hz.
fn rate(pts: &[(f64, f64)]) -> Option<f64> {
    let steps: Vec<f64> = pts
        .windows(2)
        .map(|w| w[1].0 - w[0].0)
        .filter(|d| *d > 0.0)
        .collect();
    crate::spectral::median(steps).map(|s| 1.0 / s)
}

/// The signals and sources custom runs can use, with their rates and spans.
pub(crate) fn options(inputs: &Inputs, network: Option<&Inputs>, t0: i64) -> Options {
    let signals = SIGNALS
        .into_iter()
        .map(|c| {
            let (key, label, unit) = signal_names(c);
            let sources = SOURCES
                .iter()
                .map(|(id, label)| {
                    let mut info = SourceInfo {
                        id: (*id).into(),
                        label: (*label).into(),
                        available: false,
                        reason: None,
                        sample_rate_hz: None,
                        from_s: None,
                        to_s: None,
                        samples: 0,
                    };
                    match samples_of(inputs, network, c, id) {
                        Err(e) => info.reason = Some(e),
                        Ok(s) => {
                            let (pts, _, _) = super::span_points(&s, t0);
                            if pts.len() < estimate::MIN_SEGMENT {
                                info.reason = Some("Too few samples around the burn.".into());
                            } else {
                                info.available = true;
                                info.sample_rate_hz = rate(&pts).map(|r| round_to(r, 3));
                                info.from_s = pts.first().map(|p| round_to(p.0, 3));
                                info.to_s = pts.last().map(|p| round_to(p.0, 3));
                                info.samples = pts.len();
                            }
                        }
                    }
                    info
                })
                .collect();
            SignalInfo {
                key: key.into(),
                label: label.into(),
                unit: unit.into(),
                sources,
            }
        })
        .collect();
    Options {
        signals,
        windows: window_options(),
        max_points: MAX_RUN_POINTS,
        defaults: Some(RunSpec::default()),
    }
}

/// The chi-squared band of a run: factors on its value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Confidence {
    pub level_pct: f64,
    pub dof: f64,
    /// Multiply the value by these for the band's ends (the square roots of
    /// the PSD factors for amplitude).
    pub lower: f64,
    pub upper: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdcLine {
    pub bits: f64,
    pub span: f64,
    pub lsb: f64,
    pub rms: f64,
    /// The floor in the run's value unit.
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrossResult {
    pub other_key: String,
    pub other_label: String,
    pub other_unit: String,
    /// Of `|H1|`: the second signal's unit per the first's.
    pub transfer_unit: String,
    /// Coherence below this is no better than none at 95 %.
    pub threshold: f64,
    pub averages: usize,
    /// ν/2: the independent averages the coherence threshold uses.
    pub effective_averages: f64,
    pub coherence: Vec<[f64; 2]>,
    pub phase_deg: Vec<[f64; 2]>,
    pub transfer: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoomResult {
    pub from_hz: f64,
    pub to_hz: f64,
    pub step_hz: f64,
    pub resolution_hz: f64,
    pub enbw_bins: f64,
    pub spectrum: Vec<[f64; 2]>,
}

/// One run's result, as served.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunResult {
    pub spec: RunSpec,
    pub label: String,
    pub signal_label: String,
    pub unit: String,
    /// The unit of `spectrum` (`kg` or `kg²/Hz`).
    pub value_unit: String,
    pub source_label: String,
    /// Where the samples came from.
    pub sources: Vec<String>,
    pub from_s: f64,
    pub to_s: f64,
    pub resampled: bool,
    pub plan: Plan,
    /// The served spectrum's even step (each point the highest bin within
    /// half a step).
    pub display_step_hz: f64,
    pub spectrum: Vec<[f64; 2]>,
    pub confidence: Option<Confidence>,
    pub adc_floor: Option<AdcLine>,
    /// The running median of the same estimate before ignition.
    pub pre_floor: Vec<[f64; 2]>,
    pub cross: Option<CrossResult>,
    pub zoom: Option<ZoomResult>,
    pub notes: Vec<String>,
}

/// A run and its full-resolution data, for its CSV.
#[derive(Debug)]
pub(crate) struct RunData {
    pub result: RunResult,
    pub estimate: Estimate,
    pub pre: Option<Estimate>,
    pub cross: Option<cross::Cross>,
    pub zoom: Option<czt::Zoom>,
}

/// The run's time range, s from ignition.
pub(crate) fn range_of(spec: &RunSpec, burn_end_s: f64) -> (f64, f64) {
    if spec.range == "custom" {
        return (spec.from_s.unwrap_or(0.0), spec.to_s.unwrap_or(burn_end_s));
    }
    window_choices(burn_end_s, &Settings::default())
        .into_iter()
        .find(|w| w.id == spec.range)
        .map_or((0.0, burn_end_s), |w| (w.from_s, w.to_s))
}

/// One signal from one source over a range, on a uniform grid.
fn signal_grid(
    inputs: &Inputs,
    network: Option<&Inputs>,
    c: Channel,
    source: &str,
    t0: i64,
    (from, to): (f64, f64),
) -> Result<(grid::Grid, Vec<String>), String> {
    let samples = samples_of(inputs, network, c, source)?;
    let (pts, _, sources) = super::span_points(&samples, t0);
    let pts: Vec<(f64, f64)> = pts
        .into_iter()
        .filter(|p| p.0 >= from && p.0 <= to)
        .collect();
    let g = grid::uniform(&pts).ok_or("No samples in the chosen range.")?;
    Ok((g, sources.iter().map(|s| s.label(c).to_owned()).collect()))
}

/// `y`'s values at `x`'s grid times (straight lines between `y`'s samples;
/// held at its ends).
fn on_grid(x: &grid::Grid, y: &grid::Grid) -> Vec<f64> {
    (0..x.values.len())
        .map(|i| {
            let t = x.time(i);
            let f = ((t - y.start_s) / y.dt_s).clamp(0.0, (y.values.len() - 1) as f64);
            let k = f.floor() as usize;
            let k1 = (k + 1).min(y.values.len() - 1);
            y.values[k] + (f - k as f64) * (y.values[k1] - y.values[k])
        })
        .collect()
}

/// The measured floor of a quiet-window estimate, FlightForge's way: the
/// median of the bins within ±5 Hz (lines and spurs do not move it), divided
/// by the median of χ²ν/ν so it estimates the mean floor (a periodogram's
/// median sits at ln 2 of its mean); the square root of that for amplitude.
/// At most `max` even steps.
pub(crate) fn measured_floor(e: &Estimate, scale: Scale, max: usize) -> Vec<[f64; 2]> {
    let values = value_of(e, scale);
    let n = values.len();
    if n == 0 {
        return Vec::new();
    }
    let step = e.plan.step_hz;
    let h = ((5.0 / step).round() as usize).max(4);
    let nu = e.plan.dof;
    let bias = if nu > 0.0 {
        estimate::chi2_quantile(0.5, nu) / nu
    } else {
        1.0
    };
    let bias = match scale {
        Scale::Psd => bias,
        Scale::Amplitude => bias.sqrt(),
    };
    let stride = n.div_ceil(max).max(1);
    (0..n)
        .step_by(stride)
        .filter_map(|k| {
            let window = values[k.saturating_sub(h)..(k + h + 1).min(n)].to_vec();
            let m = crate::spectral::median(window)?;
            Some([round_to(k as f64 * step, 6), sig(m / bias, 6)])
        })
        .collect()
}

fn value_of(e: &Estimate, scale: Scale) -> &[f64] {
    match scale {
        Scale::Amplitude => &e.amplitude,
        Scale::Psd => &e.psd,
    }
}

/// Every k-th point (no holding: for phase and coherence).
fn strided(values: &[f64], step_hz: f64, max: usize, digits: i32) -> Vec<[f64; 2]> {
    let k = values.len().div_ceil(max).max(1);
    values
        .iter()
        .enumerate()
        .step_by(k)
        .map(|(i, v)| [round_to(i as f64 * step_hz, 4), sig(*v, digits)])
        .collect()
}

/// Runs `spec` on the recording's inputs (`network`: the network-only
/// inputs, for the `network` source).
pub(crate) fn run(
    inputs: &Inputs,
    network: Option<&Inputs>,
    t0: i64,
    burn_end_s: f64,
    spec: &RunSpec,
) -> Result<RunData, String> {
    spec.validate()?;
    let c = channel_of(&spec.signal).ok_or("Unknown signal.")?;
    let (key, label, unit) = signal_names(c);
    let range = range_of(spec, burn_end_s);
    let (g, sources) = signal_grid(inputs, network, c, &spec.source, t0, range)?;
    let fs = g.sample_rate_hz();
    let req = spec.request(fs);
    let e = estimate::estimate(&g.values, fs, &req)?;
    let mut notes = Vec::new();
    if g.resampled {
        notes.push(format!(
            "Uneven timestamps: resampled onto a uniform {fs:.1} Hz grid."
        ));
    }
    if g.gaps > 0 {
        notes.push(format!(
            "{} gap(s) bridged by straight lines (longest {:.3} s).",
            g.gaps, g.max_gap_s
        ));
    }
    let nyquist = fs / 2.0;
    let display_step = e.plan.step_hz.max(nyquist / MAX_RUN_POINTS as f64);
    let value_unit = match spec.scale {
        Scale::Amplitude => unit.to_owned(),
        Scale::Psd => format!("{unit}²/Hz"),
    };
    let held = |v: &[f64], step: f64| -> Vec<[f64; 2]> {
        peak_hold(v, step, display_step, nyquist)
            .into_iter()
            .map(|[f, a]| [round_to(f, 4), sig(a, 6)])
            .collect()
    };
    let spectrum = held(value_of(&e, spec.scale), e.plan.step_hz);
    let confidence = spec.confidence_pct.map(|level| {
        if e.plan.dof <= 2.0 && spec.method == Method::Single {
            notes.push("A single periodogram has 2 degrees of freedom: its band is very wide. Use Welch or multitaper for a useful band.".into());
        }
        let (lo, hi) = estimate::confidence_factors(e.plan.dof, level / 100.0);
        let (lo, hi) = match spec.scale {
            Scale::Psd => (lo, hi),
            Scale::Amplitude => (lo.sqrt(), hi.sqrt()),
        };
        Confidence {
            level_pct: level,
            dof: round_to(e.plan.dof, 2),
            lower: sig(lo, 6),
            upper: sig(hi, 6),
        }
    });
    let adc_floor = spec.adc_span.and_then(|span| {
        let f = noise::adc_floor(span, spec.adc_bits, fs, e.plan.enbw_bins, e.plan.segment)?;
        Some(AdcLine {
            bits: f.bits,
            span: f.span,
            lsb: sig(f.lsb, 6),
            rms: sig(f.rms, 6),
            value: sig(
                match spec.scale {
                    Scale::Amplitude => f.amplitude,
                    Scale::Psd => f.psd,
                },
                6,
            ),
        })
    });
    let mut pre_est = None;
    let mut pre_floor = Vec::new();
    if spec.pre_floor {
        let pre = range_of(
            &RunSpec {
                range: "pre".into(),
                ..RunSpec::default()
            },
            burn_end_s,
        );
        match signal_grid(inputs, network, c, &spec.source, t0, pre).and_then(|(pg, _)| {
            estimate::estimate(
                &pg.values,
                pg.sample_rate_hz(),
                &spec.request(pg.sample_rate_hz()),
            )
        }) {
            Ok(pe) => {
                pre_floor = measured_floor(&pe, spec.scale, MAX_RUN_POINTS);
                pre_est = Some(pe);
            }
            Err(e) => notes.push(format!("No pre-ignition floor: {e}")),
        }
    }
    let mut cross_data = None;
    let cross = match &spec.cross_signal {
        None => None,
        Some(other) => {
            let oc = channel_of(other).ok_or("Unknown signal.")?;
            let (okey, olabel, ounit) = signal_names(oc);
            let (og, _) = signal_grid(inputs, network, oc, &spec.source, t0, range)
                .map_err(|e| format!("Second signal: {e}"))?;
            let y = on_grid(&g, &og);
            if og.sample_rate_hz() < fs * 0.99 {
                notes.push(format!(
                    "The second signal is sampled at {:.1} Hz: put on the first's {fs:.1} Hz grid by straight lines, it holds nothing above {:.1} Hz.",
                    og.sample_rate_hz(),
                    og.sample_rate_hz() / 2.0
                ));
            }
            let c = cross::cross(&g.values, &y, fs, &req)?;
            let averages = c.plan.averages
                * if spec.method == Method::Multitaper {
                    spec.tapers
                } else {
                    1
                };
            let out = CrossResult {
                other_key: okey.into(),
                other_label: olabel.into(),
                other_unit: ounit.into(),
                transfer_unit: format!("{ounit}/{unit}"),
                // FlightForge's threshold: the effective averages ν/2 (Welch
                // overlap makes segments partly dependent).
                threshold: round_to(cross::coherence_threshold(c.plan.dof / 2.0, 0.95), 4),
                averages,
                effective_averages: round_to(c.plan.dof / 2.0, 2),
                coherence: strided(&c.coherence, c.plan.step_hz, MAX_RUN_POINTS, 5),
                // Rounding can turn −179.9996 into −180: canonical again.
                phase_deg: strided(&c.phase_deg, c.plan.step_hz, MAX_RUN_POINTS, 5)
                    .into_iter()
                    .map(|[f, p]| [f, cross::canonical_phase_deg(p)])
                    .collect(),
                transfer: strided(&c.transfer, c.plan.step_hz, MAX_RUN_POINTS, 6),
            };
            cross_data = Some(c);
            Some(out)
        }
    };
    let mut zoom_data = None;
    let zoom = match (spec.zoom_from_hz, spec.zoom_to_hz) {
        (Some(a), Some(b)) => {
            let z = czt::zoom(
                &g.values,
                fs,
                spec.window(),
                spec.detrend,
                (a, b),
                spec.zoom_points,
            )?;
            let v = match spec.scale {
                Scale::Amplitude => &z.amplitude,
                Scale::Psd => &z.psd,
            };
            let out = ZoomResult {
                from_hz: a,
                to_hz: b,
                step_hz: sig(z.step_hz, 6),
                resolution_hz: sig(z.resolution_hz, 6),
                enbw_bins: round_to(z.enbw_bins, 4),
                spectrum: z
                    .freqs_hz
                    .iter()
                    .zip(v)
                    .map(|(f, v)| [round_to(*f, 6), sig(*v, 6)])
                    .collect(),
            };
            if b - a < 4.0 * z.resolution_hz * z.enbw_bins {
                notes.push("The zoom band is only a few resolution steps wide: the zoom samples the spectrum finely but cannot separate peaks closer than the effective resolution.".into());
            }
            zoom_data = Some(z);
            Some(out)
        }
        _ => None,
    };
    let source_label = SOURCES
        .iter()
        .find(|(id, _)| *id == spec.source)
        .map_or(spec.source.clone(), |(_, l)| (*l).to_owned());
    let plan = served(e.plan.clone());
    let _ = key;
    let result = RunResult {
        label: spec.display_label(),
        spec: spec.clone(),
        signal_label: label.into(),
        unit: unit.into(),
        value_unit,
        source_label,
        sources,
        from_s: round_to(g.start_s, 4),
        to_s: round_to(g.time(g.values.len() - 1), 4),
        resampled: g.resampled,
        plan,
        display_step_hz: sig(display_step, 6),
        spectrum,
        confidence,
        adc_floor,
        pre_floor,
        cross,
        zoom,
        notes,
    };
    Ok(RunData {
        result,
        estimate: e,
        pre: pre_est,
        cross: cross_data,
        zoom: zoom_data,
    })
}

/// The plan of `spec` for `samples` at `sample_rate_hz` (what the form
/// shows before running), or why it is impossible.
pub(crate) fn plan(spec: &RunSpec, sample_rate_hz: f64, samples: usize) -> Result<Plan, String> {
    spec.validate()?;
    let p = estimate::plan(samples, sample_rate_hz, &spec.request(sample_rate_hz))?;
    if spec.cross_signal.is_some()
        && p.averages
            * if spec.method == Method::Multitaper {
                spec.tapers
            } else {
                1
            }
            < 2
    {
        return Err("Coherence needs at least two averages: use Welch with more than one segment, or multitaper with K of 2 or more.".into());
    }
    Ok(served(p))
}

/// A plan rounded for serving.
fn served(mut p: Plan) -> Plan {
    p.sample_rate_hz = round_to(p.sample_rate_hz, 6);
    p.resolution_hz = sig(p.resolution_hz, 6);
    p.effective_resolution_hz = sig(p.effective_resolution_hz, 6);
    p.step_hz = sig(p.step_hz, 6);
    p.enbw_bins = round_to(p.enbw_bins, 4);
    p.coherent_gain = sig(p.coherent_gain, 6);
    p.half_power_bins = round_to(p.half_power_bins, 4);
    p.dof = round_to(p.dof, 2);
    p
}

/// A run as CSV: its settings in the header, then every bin.
pub(crate) fn csv(d: &RunData, source_id: &str) -> String {
    use std::fmt::Write as _;
    let r = &d.result;
    let p = &d.estimate.plan;
    let mut s = String::new();
    let _ = writeln!(s, "# {} custom FFT run v{}", super::FORMAT, super::VERSION);
    let _ = writeln!(
        s,
        "# recording,{}",
        crate::flight_review::export::csv_cell(source_id)
    );
    let _ = writeln!(
        s,
        "# label,{}",
        crate::flight_review::export::csv_cell(&r.label)
    );
    let _ = writeln!(s, "# signal,{},{}", r.spec.signal, r.unit);
    let _ = writeln!(s, "# source,{},{}", r.spec.source, r.sources.join(" "));
    let _ = writeln!(s, "# range_s,{},{}", r.from_s, r.to_s);
    let _ = writeln!(s, "# n,{}", p.samples);
    let _ = writeln!(s, "# rate_hz,{}", round_to(p.sample_rate_hz, 6));
    let _ = writeln!(s, "# method,{}", p.method);
    let _ = writeln!(
        s,
        "# window,{}",
        crate::flight_review::export::csv_cell(&p.window)
    );
    let _ = writeln!(s, "# detrend,{}", p.detrend);
    let _ = writeln!(s, "# segment,{}", p.segment);
    let _ = writeln!(
        s,
        "# overlap_pct,{}",
        round_to(100.0 * (1.0 - p.hop as f64 / p.segment as f64), 2)
    );
    let _ = writeln!(s, "# averages,{}", p.averages);
    let _ = writeln!(s, "# fft_size,{}", p.fft_size);
    let _ = writeln!(s, "# step_hz,{}", sig(p.step_hz, 10));
    let _ = writeln!(s, "# resolution_hz,{}", sig(p.resolution_hz, 10));
    let _ = writeln!(s, "# enbw_bins,{}", sig(p.enbw_bins, 10));
    let _ = writeln!(
        s,
        "# effective_resolution_hz,{}",
        sig(p.effective_resolution_hz, 10)
    );
    let _ = writeln!(s, "# coherent_gain,{}", sig(p.coherent_gain, 10));
    let _ = writeln!(s, "# dof,{}", sig(p.dof, 10));
    let _ = writeln!(s, "# amplitude_scaling,sine amplitude (2|X|/sum(w))");
    let _ = writeln!(
        s,
        "# psd_scaling,one-sided (2|X|^2/(fs*sum(w^2))) {}^2/Hz",
        r.unit
    );
    if let Some(c) = &r.confidence {
        let _ = writeln!(
            s,
            "# confidence_pct,{},dof,{},value factors,{},{}",
            c.level_pct, c.dof, c.lower, c.upper
        );
    }
    if let Some(a) = &r.adc_floor {
        let _ = writeln!(
            s,
            "# adc_floor,bits,{},span,{},lsb,{},rms,{},value,{}",
            a.bits, a.span, a.lsb, a.rms, a.value
        );
    }
    if let Some(c) = &r.cross {
        let _ = writeln!(
            s,
            "# cross_signal,{},{},coherence_threshold_95,{},averages,{},effective_averages,{}",
            c.other_key, c.other_unit, c.threshold, c.averages, c.effective_averages
        );
    }
    for n in &r.notes {
        let _ = writeln!(s, "# note,{}", crate::flight_review::export::csv_cell(n));
    }
    let (lo, hi) = r.confidence.as_ref().map_or((None, None), |c| {
        // The band of the PSD column (amplitude factors are its roots).
        let (l, h) = estimate::confidence_factors(c.dof, c.level_pct / 100.0);
        (Some(l), Some(h))
    });
    s += "freq_hz,amplitude,psd";
    if lo.is_some() {
        s += ",psd_lower,psd_upper";
    }
    if d.pre.is_some() {
        s += ",pre_ignition_amplitude,pre_ignition_psd";
    }
    if d.cross.is_some() {
        s += ",coherence,phase_deg,transfer";
    }
    s.push('\n');
    let e = &d.estimate;
    let pre_at = |pe: &Estimate, f: f64| -> (f64, f64) {
        let k = ((f / pe.plan.step_hz).round() as usize).min(pe.amplitude.len() - 1);
        (pe.amplitude[k], pe.psd[k])
    };
    for k in 0..e.amplitude.len() {
        let f = e.freq(k);
        let _ = write!(s, "{},{},{}", round_to(f, 6), e.amplitude[k], e.psd[k]);
        if let (Some(l), Some(h)) = (lo, hi) {
            let _ = write!(s, ",{},{}", e.psd[k] * l, e.psd[k] * h);
        }
        if let Some(pe) = &d.pre {
            let (a, p) = pre_at(pe, f);
            let _ = write!(s, ",{a},{p}");
        }
        if let Some(c) = &d.cross {
            let _ = write!(
                s,
                ",{},{},{}",
                c.coherence[k], c.phase_deg[k], c.transfer[k]
            );
        }
        s.push('\n');
    }
    if let Some(z) = &d.zoom {
        let _ = writeln!(
            s,
            "\n# zoom,{} Hz to {} Hz,{} points,step_hz,{},window,{}",
            z.freqs_hz[0],
            z.freqs_hz[z.freqs_hz.len() - 1],
            z.freqs_hz.len(),
            z.step_hz,
            crate::flight_review::export::csv_cell(&z.window)
        );
        s += "zoom_freq_hz,zoom_amplitude,zoom_psd\n";
        for i in 0..z.freqs_hz.len() {
            let _ = writeln!(s, "{},{},{}", z.freqs_hz[i], z.amplitude[i], z.psd[i]);
        }
    }
    s
}
