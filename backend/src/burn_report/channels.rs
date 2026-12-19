//! Per-channel record of a burn's merged data (docs/apogee-planner.md
//! section 9.1): where every sample came from, the effective sample rate,
//! and the stretches with no data at all from any source (`gaps`), so a
//! plot never draws a line across them and an analysis knows when a gap
//! overlaps the burn.
//!
//! The merge itself is [`super::merge`]: per channel the preferred source's
//! samples are kept and the other source fills only what it leaves
//! uncovered, all on network time (source timestamps).
use super::merge::{Channel, Sample, Source};
use super::thrust::Flag;
use serde::{Deserialize, Serialize};

/// A hole is a gap when it is longer than this, or than [`GAP_SPACINGS`]
/// times the channel's median sample spacing when that is longer.
pub(crate) const GAP_MIN_MS: i64 = 100;
pub(crate) const GAP_SPACINGS: i64 = 5;
/// At most this many filled spans are listed per channel (`filled_spans`
/// counts them all).
const MAX_FILLED: usize = 200;
/// Degraded stretches: 500 ms bins, at least this long.
const DEGRADED_BIN_MS: i64 = 500;
pub(crate) const DEGRADED_MIN_MS: i64 = 1000;
/// Gaps shorter than this are listed in `gaps` but get no summary line.
pub(crate) const SUMMARY_GAP_MS: i64 = 500;

/// One stretch with no sample from any source, inside the report window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gap {
    /// Last sample before the gap and first one after it (or the window's
    /// edge), epoch ms in network time.
    pub from_ms: i64,
    pub to_ms: i64,
    /// The same, s from the ignition reference.
    pub from_s: f64,
    pub to_s: f64,
    pub duration_s: f64,
    /// The gap overlaps the burn (ignition reference to burn end).
    pub overlaps_burn: bool,
}

/// A stretch of at least [`DEGRADED_MIN_MS`] where the channel received
/// under half the samples of its slowest source's normal rate (500 ms bins):
/// samples still arrive, but in bursts with holes between them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Degraded {
    pub from_s: f64,
    pub to_s: f64,
    /// Samples received over those expected at the slowest source's rate, %.
    pub received_pct: f64,
    pub longest_gap_s: f64,
    pub overlaps_burn: bool,
}

/// Rows one source supplied to the channel inside the window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceRows {
    /// `daq_sd`, `htfp_sd`, `daq_telemetry`, `valve_board_telemetry`,
    /// `htfp_live` ([`Source::label`]).
    pub source: String,
    /// `sd` (a board's SD card) or `radio` (the station's live telemetry).
    pub kind: String,
    pub rows: usize,
    /// 1000 / the source's median sample spacing, Hz.
    pub rate_hz: Option<f64>,
}

/// A run of samples from a source other than the primary one: where the
/// primary source had a hole that the other one filled.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilledSpan {
    pub from_s: f64,
    pub to_s: f64,
    pub source: String,
    pub rows: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelRecord {
    /// `kg1000`, `kg50`, `tank`, `chamber`.
    pub channel: String,
    /// Plain name: "1000 kg load cell", "50 kg load cell", "Tank PT", "Chamber PT".
    pub label: String,
    /// `kg` or `psig`.
    pub unit: String,
    /// The source with the most rows in the window.
    pub primary_source: String,
    pub sources: Vec<SourceRows>,
    pub rows: usize,
    /// Rows per second over the window, Hz.
    pub effective_rate_hz: f64,
    /// 1000 / the merged series' median spacing, Hz.
    pub sample_rate_hz: Option<f64>,
    /// The report window, s from the ignition reference.
    pub window_from_s: f64,
    pub window_to_s: f64,
    /// A hole counts as a gap above this many ms.
    pub gap_threshold_ms: i64,
    pub gaps: Vec<Gap>,
    pub longest_gap_s: f64,
    pub gap_total_s: f64,
    pub gap_overlaps_burn: bool,
    pub filled: Vec<FilledSpan>,
    pub filled_spans: usize,
    pub degraded: Vec<Degraded>,
    /// Plain lines: one per degraded stretch ("Tank PT mostly not received
    /// T-9.50 s … T+2.00 s (11.50 s): 17 % of samples, longest gap 0.96 s,
    /// during the burn") and one per gap of [`SUMMARY_GAP_MS`] or more that
    /// overlaps none of them ("Tank PT not received T+21.05 s … T+24.56 s (3.51 s)").
    pub summary: Vec<String>,
}

pub(crate) fn key(channel: Channel) -> &'static str {
    match channel {
        Channel::Kg1000 => "kg1000",
        Channel::Kg50 => "kg50",
        Channel::Tank => "tank",
        Channel::Chamber => "chamber",
    }
}

pub(crate) fn label(channel: Channel) -> &'static str {
    match channel {
        Channel::Kg1000 => "1000 kg load cell",
        Channel::Kg50 => "50 kg load cell",
        Channel::Tank => "Tank PT",
        Channel::Chamber => "Chamber PT",
    }
}

fn unit(channel: Channel) -> &'static str {
    match channel {
        Channel::Kg1000 | Channel::Kg50 => "kg",
        Channel::Tank | Channel::Chamber => "psig",
    }
}

fn kind(source: Source) -> &'static str {
    match source {
        Source::DaqSd | Source::DaqSdVolts | Source::HtfpSd => "sd",
        Source::GsTelemetry | Source::HtfpLive => "radio",
    }
}

fn rate(sorted: &[Sample]) -> Option<f64> {
    super::merge::median_spacing_ms(sorted).map(|ms| 1000.0 / ms as f64)
}

fn secs(t_ms: i64, t0: i64) -> f64 {
    ((t_ms - t0) as f64 / 1000.0 * 1000.0).round() / 1000.0
}

/// The record of one channel's merged series inside `[from_ms, to_ms]`;
/// `burn` is the burn (ignition reference to burn end), epoch ms.
pub(crate) fn record(
    channel: Channel,
    series: &[Sample],
    t0: i64,
    (from_ms, to_ms): (i64, i64),
    burn: (i64, i64),
) -> ChannelRecord {
    let mut w: Vec<Sample> = series
        .iter()
        .filter(|s| s.t_ms >= from_ms && s.t_ms <= to_ms && !s.value.is_nan())
        .copied()
        .collect();
    w.sort_by_key(|s| s.t_ms);
    let name = label(channel);
    let mut out = ChannelRecord {
        channel: key(channel).into(),
        label: name.into(),
        unit: unit(channel).into(),
        window_from_s: secs(from_ms, t0),
        window_to_s: secs(to_ms, t0),
        rows: w.len(),
        effective_rate_hz: w.len() as f64 * 1000.0 / (to_ms - from_ms).max(1) as f64,
        sample_rate_hz: rate(&w),
        ..Default::default()
    };
    let mut by_source: Vec<(Source, Vec<Sample>)> = Vec::new();
    for s in &w {
        match by_source.iter_mut().find(|(src, _)| *src == s.source) {
            Some((_, v)) => v.push(*s),
            None => by_source.push((s.source, vec![*s])),
        }
    }
    by_source.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let primary = by_source.first().map(|(s, _)| *s);
    out.primary_source = primary.map_or("", |s| s.label(channel)).into();
    out.sources = by_source
        .iter()
        .map(|(src, v)| SourceRows {
            source: src.label(channel).into(),
            kind: kind(*src).into(),
            rows: v.len(),
            rate_hz: rate(v),
        })
        .collect();
    let spacing = super::merge::median_spacing_ms(&w).unwrap_or(0);
    let threshold = GAP_MIN_MS.max(GAP_SPACINGS * spacing);
    out.gap_threshold_ms = threshold;
    // Holes between samples, and the window's edges when the data starts
    // late or ends early.
    let mut edges: Vec<(i64, i64)> = Vec::new();
    let mut prev = from_ms;
    for s in &w {
        if s.t_ms - prev > threshold {
            edges.push((prev, s.t_ms));
        }
        prev = s.t_ms;
    }
    if to_ms - prev > threshold {
        edges.push((prev, to_ms));
    }
    for (a, b) in edges {
        let overlaps_burn = a < burn.1 && b > burn.0;
        out.gaps.push(Gap {
            from_ms: a,
            to_ms: b,
            from_s: secs(a, t0),
            to_s: secs(b, t0),
            duration_s: (b - a) as f64 / 1000.0,
            overlaps_burn,
        });
    }
    out.longest_gap_s = out.gaps.iter().map(|g| g.duration_s).fold(0.0, f64::max);
    out.gap_total_s = out.gaps.iter().map(|g| g.duration_s).sum();
    out.gap_overlaps_burn = out.gaps.iter().any(|g| g.overlaps_burn);
    out.degraded = degraded(&w, &out, t0, (from_ms, to_ms), burn);
    let during = |b: bool| if b { ", during the burn" } else { "" };
    for d in &out.degraded {
        out.summary.push(format!(
            "{name} mostly not received T{:+.2} s … T{:+.2} s ({:.2} s): {:.0} % of samples, longest gap {:.2} s{}",
            d.from_s,
            d.to_s,
            d.to_s - d.from_s,
            d.received_pct,
            d.longest_gap_s,
            during(d.overlaps_burn)
        ));
    }
    for g in &out.gaps {
        let inside = out
            .degraded
            .iter()
            .any(|d| g.from_s < d.to_s && g.to_s > d.from_s);
        if g.to_ms - g.from_ms >= SUMMARY_GAP_MS && !inside {
            out.summary.push(format!(
                "{name} not received T{:+.2} s … T{:+.2} s ({:.2} s){}",
                g.from_s,
                g.to_s,
                g.duration_s,
                during(g.overlaps_burn)
            ));
        }
    }
    // Runs of the non-primary sources.
    let mut i = 0;
    while i < w.len() {
        if Some(w[i].source) == primary {
            i += 1;
            continue;
        }
        let start = i;
        while i < w.len() && w[i].source == w[start].source {
            i += 1;
        }
        out.filled_spans += 1;
        if out.filled.len() < MAX_FILLED {
            out.filled.push(FilledSpan {
                from_s: secs(w[start].t_ms, t0),
                to_s: secs(w[i - 1].t_ms, t0),
                source: w[start].source.label(channel).into(),
                rows: i - start,
            });
        }
    }
    out
}

/// Merged runs of 500 ms bins holding under half the samples expected at the
/// slowest source's rate, at least [`DEGRADED_MIN_MS`] long.
fn degraded(
    w: &[Sample],
    out: &ChannelRecord,
    t0: i64,
    (from_ms, to_ms): (i64, i64),
    burn: (i64, i64),
) -> Vec<Degraded> {
    let Some(rate) = out
        .sources
        .iter()
        .filter_map(|s| s.rate_hz)
        .min_by(|a, b| a.total_cmp(b))
    else {
        return Vec::new();
    };
    let expected = rate * DEGRADED_BIN_MS as f64 / 1000.0;
    if expected < 4.0 {
        return Vec::new(); // too slow a channel to judge in 500 ms bins
    }
    let bins = ((to_ms - from_ms) / DEGRADED_BIN_MS).max(0) as usize;
    let mut counts = vec![0usize; bins];
    for s in w {
        let i = ((s.t_ms - from_ms) / DEGRADED_BIN_MS) as usize;
        if i < bins {
            counts[i] += 1;
        }
    }
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bins {
        if counts[i] as f64 >= expected / 2.0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < bins && (counts[i] as f64) < expected / 2.0 {
            i += 1;
        }
        let (a, b) = (
            from_ms + start as i64 * DEGRADED_BIN_MS,
            from_ms + i as i64 * DEGRADED_BIN_MS,
        );
        // A single gap already says it (a stretch with nothing at all).
        let one_gap = out
            .gaps
            .iter()
            .any(|g| g.from_ms <= a + DEGRADED_BIN_MS && g.to_ms >= b - DEGRADED_BIN_MS);
        if b - a < DEGRADED_MIN_MS || one_gap {
            continue;
        }
        let got: usize = counts[start..i].iter().sum();
        let longest = out
            .gaps
            .iter()
            .filter(|g| g.from_ms < b && g.to_ms > a)
            .map(|g| (g.to_ms.min(b) - g.from_ms.max(a)) as f64 / 1000.0)
            .fold(0.0, f64::max);
        spans.push(Degraded {
            from_s: secs(a, t0),
            to_s: secs(b, t0),
            received_pct: (100.0 * got as f64 / (expected * (i - start) as f64)).round(),
            longest_gap_s: longest,
            overlaps_burn: a < burn.1 && b > burn.0,
        });
    }
    spans
}

/// The records of a report's channels (those with samples) and the
/// `data_gap_in_burn` flag when a gap overlaps the burn.
pub(crate) fn for_report(
    merged: &[(Channel, &[Sample])],
    t0: i64,
    window: (i64, i64),
    burn: (i64, i64),
) -> (Vec<ChannelRecord>, Option<Flag>) {
    let records: Vec<ChannelRecord> = merged
        .iter()
        .filter(|(_, series)| !series.is_empty())
        .map(|(channel, series)| record(*channel, series, t0, window, burn))
        .collect();
    let in_burn: Vec<String> = records
        .iter()
        .filter(|c| c.gap_overlaps_burn || c.degraded.iter().any(|d| d.overlaps_burn))
        .flat_map(|c| {
            let lines: Vec<String> = c
                .summary
                .iter()
                .filter(|l| l.ends_with("during the burn"))
                .cloned()
                .collect();
            if lines.is_empty() {
                // only gaps under the summary length: name the longest
                let g = c
                    .gaps
                    .iter()
                    .filter(|g| g.overlaps_burn)
                    .max_by(|a, b| a.duration_s.total_cmp(&b.duration_s));
                g.map(|g| {
                    format!(
                        "{} not received T{:+.2} s … T{:+.2} s ({:.2} s), during the burn",
                        c.label, g.from_s, g.to_s, g.duration_s
                    )
                })
                .into_iter()
                .collect()
            } else {
                lines
            }
        })
        .collect();
    let flag = (!in_burn.is_empty()).then(|| {
        Flag::new(
            "data_gap_in_burn",
            "warn",
            format!(
                "No data from any source during part of the burn: {}. Values there are not measured; plots must not draw across the gaps.",
                in_burn.join("; ")
            ),
        )
    });
    (records, flag)
}

/// The merged samples at full rate with their provenance:
/// `t_ms,t_s,channel,value,source` (network-time epoch ms, s from the
/// ignition reference, `kg1000`/`kg50` kg, `tank`/`chamber` psig, `inf` /
/// `-inf` over range).
pub(crate) fn samples_csv(
    channels: &[(Channel, &[Sample])],
    t0: i64,
    (from_ms, to_ms): (i64, i64),
) -> String {
    let mut rows: Vec<(i64, Channel, f64, Source)> = Vec::new();
    for (channel, series) in channels {
        rows.extend(
            series
                .iter()
                .filter(|s| s.t_ms >= from_ms && s.t_ms <= to_ms && !s.value.is_nan())
                .map(|s| (s.t_ms, *channel, s.value, s.source)),
        );
    }
    rows.sort_by_key(|(t, c, _, _)| (*t, key(*c)));
    let mut out = String::with_capacity(rows.len() * 40 + 64);
    out.push_str("t_ms,t_s,channel,value,source\n");
    for (t, channel, value, source) in rows {
        out.push_str(&format!(
            "{t},{:.3},{},{},{}\n",
            (t - t0) as f64 / 1000.0,
            key(channel),
            value_text(value),
            source.label(channel)
        ));
    }
    out
}

fn value_text(v: f64) -> String {
    if v.is_infinite() {
        (if v > 0.0 { "inf" } else { "-inf" }).into()
    } else {
        format!("{v:.4}")
    }
}

/// Thins a samples CSV for plotting: per channel, the first sample of each
/// `every_ms` bucket, plus the samples on both sides of every hole longer
/// than `every_ms` so a gap stays visible.
pub(crate) fn thin_csv(csv: &str, every_ms: i64) -> String {
    if every_ms <= 1 {
        return csv.to_owned();
    }
    let mut out = String::new();
    let mut last: std::collections::HashMap<String, (i64, i64, Option<String>)> =
        std::collections::HashMap::new();
    for (i, line) in csv.lines().enumerate() {
        if i == 0 {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let mut f = line.splitn(4, ',');
        let (Some(t), _, Some(ch)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(t) = t.parse::<i64>() else { continue };
        let entry = last
            .entry(ch.to_owned())
            .or_insert((i64::MIN, i64::MIN, None));
        let (bucket_seen, prev_t, prev_line) = entry;
        let bucket = t.div_euclid(every_ms);
        let hole = *prev_t != i64::MIN && t - *prev_t > every_ms;
        if hole && let Some(p) = prev_line.take() {
            out.push_str(&p);
            out.push('\n');
        }
        if bucket != *bucket_seen || hole {
            out.push_str(line);
            out.push('\n');
            *bucket_seen = bucket;
            *prev_line = None;
        } else {
            *prev_line = Some(line.to_owned());
        }
        *prev_t = t;
    }
    out
}
