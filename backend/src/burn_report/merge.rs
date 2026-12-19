//! Merging the DAQ SD launch file (and an external board's, such as the
//! HTFP's: docs/integration/external-board-sd-format.md) with the station's
//! live telemetry.
//!
//! All are on network time (the DAQ's rows carry `time_source = network`,
//! the station's rows their source timestamp). Per channel, the preferred
//! source's samples are kept as they are and the other source fills only
//! the stretches the preferred one does not cover. Every sample keeps its
//! provenance.
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    DaqSd,
    /// A DAQ SD load-cell row recorded only as ADC-pin volts (format v5
    /// `kg1000_p5_v`, `kg50_p6_v`): `value` is volts until
    /// [`VoltsMap::apply`] converts it with the capture's own station
    /// calibration; never merged as it is.
    DaqSdVolts,
    GsTelemetry,
    /// An external board's SD launch file (`HTFP_LAUNCH_*.CSV`).
    HtfpSd,
    /// The HTFP's live stream (`HTFP_LIVE` rows): the lowest-priority load
    /// cell source, replaced by its SD launch file once that is merged.
    HtfpLive,
}

impl Source {
    /// The provenance label of a trace: the source, and for the station's
    /// telemetry the board that sent it (the DAQ for the load cells and the
    /// chamber PT, the Valve Board for the tank PT).
    pub(crate) fn label(self, channel: Channel) -> &'static str {
        match (self, channel) {
            (Self::DaqSd | Self::DaqSdVolts, _) => "daq_sd",
            (Self::GsTelemetry, Channel::Tank) => "valve_board_telemetry",
            (Self::GsTelemetry, _) => "daq_telemetry",
            (Self::HtfpSd, _) => "htfp_sd",
            (Self::HtfpLive, _) => "htfp_live",
        }
    }
}

/// The HTFP live ingest's recorded rows (`htfp_live::DATA_TYPE`,
/// `htfp_live::SOURCE`) and the positions of their values:
/// `[kg1000, kg50 or null, load_kg, tank_psi or null, chamber_psi or null]`.
pub(crate) const HTFP_LIVE_TYPE: &str = "HTFP_LIVE";
pub(crate) const HTFP_LIVE_SENDER: &str = "HTFP";
pub(crate) const HTFP_LIVE_INDEX: [(Channel, usize); 4] = [
    (Channel::Kg1000, 0),
    (Channel::Kg50, 1),
    (Channel::Tank, 3),
    (Channel::Chamber, 4),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sample {
    pub t_ms: i64,
    pub value: f64,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Channel {
    Kg1000,
    Kg50,
    Tank,
    Chamber,
}

impl Channel {
    pub(crate) const ALL: [Channel; 4] = [
        Channel::Kg1000,
        Channel::Kg50,
        Channel::Tank,
        Channel::Chamber,
    ];
    /// GS telemetry data type (and sender) of each channel.
    pub(crate) fn gs_type(self) -> (&'static str, &'static str) {
        match self {
            Self::Kg1000 => ("LOADCELL_WEIGHT_KG", "DAQ"),
            Self::Kg50 => ("LOADCELL_50_WEIGHT_KG", "DAQ"),
            Self::Tank => ("PRESSURE_TRANSDUCER_CALIBRATED", "VB"),
            Self::Chamber => ("COMBUSTION_CHAMBER_PRESSURE", ""),
        }
    }
    /// Every DAQ SD label of this channel (DAQ-Board `Core/Src/sd_card.c` scalar sensors): the per-sample volts records of the
    /// current DAQ file (`kg1000_v`, `kg50_v`, `chamber_pressure_v`: ADC-pin
    /// volts in `raw_value`, kg or psig in `calibrated_value`) and the older
    /// calibrated network records. The burn report read only the older ones,
    /// so a current DAQ launch file merged no rows and the report never went
    /// final (firmware sim, 2026-11-24).
    pub(crate) fn daq_sensors(self) -> &'static [&'static str] {
        match self {
            Self::Kg1000 => &["kg1000_network", "kg1000_v", "kg1000_p5_v"],
            Self::Kg50 => &["kg50_network", "kg50_v", "kg50_p6_v"],
            Self::Tank => &["valve_pressure_psi"],
            Self::Chamber => &["chamber_pressure_raw_volts_psi", "chamber_pressure_v"],
        }
    }
    /// The external-board SD format's labels of this channel: the same
    /// per-sample volts records as the DAQ's (`raw_value` ADC-pin volts,
    /// `value` and `calibrated_value` kg or psig) and the board's own tank PT.
    pub(crate) fn external_sensors(self) -> &'static [&'static str] {
        match self {
            Self::Kg1000 => &["kg1000_v"],
            Self::Kg50 => &["kg50_v"],
            Self::Tank => &["tank_pressure_v"],
            Self::Chamber => &["chamber_pressure_v"],
        }
    }
    /// The DAQ samples its load cells and the chamber PT itself; the tank PT
    /// is the valve board's and only relayed in the DAQ file.
    pub(crate) fn preferred(self) -> Source {
        match self {
            Self::Tank => Source::GsTelemetry,
            _ => Source::DaqSd,
        }
    }
    pub(crate) fn from_gs(data_type: &str, sender: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| {
            let (kind, who) = c.gs_type();
            kind == data_type && (who.is_empty() || who == sender)
        })
    }
}

/// Samples of the preferred source are covered within this distance of
/// their neighbours; longer holes are filled from the other source. The
/// distance is [`cover_gap_ms`]: four times the preferred source's own
/// median spacing, at least [`COVER_GAP_MIN_MS`] and at most this, so a
/// 1 kHz SD file's dropped writes of a few tens of ms are filled from the
/// 50 Hz radio rows while a 50 Hz source keeps its usual jitter.
pub(crate) const COVER_GAP_MS: i64 = 250;
pub(crate) const COVER_GAP_MIN_MS: i64 = 10;

/// Median spacing of sorted samples (ms), ignoring repeats; None below 2 samples.
pub(crate) fn median_spacing_ms(sorted: &[Sample]) -> Option<i64> {
    let mut d: Vec<i64> = sorted
        .windows(2)
        .map(|w| w[1].t_ms - w[0].t_ms)
        .filter(|d| *d > 0)
        .collect();
    if d.is_empty() {
        return None;
    }
    d.sort_unstable();
    Some(d[d.len() / 2])
}

pub(crate) fn cover_gap_ms(sorted_preferred: &[Sample]) -> i64 {
    median_spacing_ms(sorted_preferred).map_or(COVER_GAP_MS, |m| {
        (4 * m).clamp(COVER_GAP_MIN_MS, COVER_GAP_MS)
    })
}

/// Sorts by time and drops exact repeats (one source, one timestamp, one
/// value: a lead-up file overlapping its launch file, a row heard on two
/// links). Distinct samples in one millisecond stay: the DAQ's 1 kHz rows
/// carry whole-ms network timestamps and about 0.7 % land on the previous
/// row's millisecond.
pub(crate) fn sort_dedup(samples: &mut Vec<Sample>) {
    samples.sort_by(|a, b| a.t_ms.cmp(&b.t_ms).then(a.value.total_cmp(&b.value)));
    samples.dedup_by(|b, a| {
        a.t_ms == b.t_ms && a.source == b.source && a.value.to_bits() == b.value.to_bits()
    });
}

pub(crate) fn merge(preferred: &[Sample], other: &[Sample]) -> Vec<Sample> {
    let mut p: Vec<Sample> = preferred.to_vec();
    sort_dedup(&mut p);
    let cover = cover_gap_ms(&p);
    let covered = |t: i64| -> bool {
        let i = p.partition_point(|s| s.t_ms < t);
        let next = p.get(i).map(|s| s.t_ms - t);
        let prev = i.checked_sub(1).map(|j| t - p[j].t_ms);
        match (prev, next) {
            (Some(a), Some(b)) => a + b <= cover || a.min(b) <= cover / 5,
            (Some(a), None) | (None, Some(a)) => a <= cover / 5,
            (None, None) => false,
        }
    };
    let mut out = p.clone();
    out.extend(other.iter().copied().filter(|s| !covered(s.t_ms)));
    sort_dedup(&mut out);
    out
}

/// The capture's own station calibration of one load cell, volts to kg:
/// fitted from the station's recorded raw rows (`KG1000` / `KG50`, ADC-pin
/// volts) and the calibrated rows it made from them at the same source
/// timestamp (`LOADCELL_WEIGHT_KG` / `LOADCELL_50_WEIGHT_KG`). The DAQ's
/// volts records (v5 `kg1000_p5_v`, `kg50_p6_v`) carry no kg, so this is how
/// they get the same calibration as the station's own telemetry. Accepted
/// only when the station's conversion is linear over the capture (residual
/// within [`VoltsMap::MAX_RESIDUAL_KG`] plus 0.1 % of the span).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VoltsMap {
    pub kg_per_v: f64,
    pub zero_kg: f64,
    pub pairs: usize,
    pub max_residual_kg: f64,
}

impl VoltsMap {
    pub(crate) const MAX_RESIDUAL_KG: f64 = 0.05;
    const MIN_PAIRS: usize = 20;

    pub(crate) fn fit(volts: &[(i64, f64)], kg: &[Sample]) -> Option<Self> {
        let mut by_t: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
        for s in kg
            .iter()
            .filter(|s| s.source == Source::GsTelemetry && s.value.is_finite())
        {
            by_t.entry(s.t_ms).or_insert(s.value);
        }
        let pairs: Vec<(f64, f64)> = volts
            .iter()
            .filter(|(_, v)| v.is_finite())
            .filter_map(|(t, v)| by_t.get(t).map(|k| (*v, *k)))
            .collect();
        if pairs.len() < Self::MIN_PAIRS {
            return None;
        }
        let n = pairs.len() as f64;
        let (mx, my) = pairs
            .iter()
            .fold((0.0, 0.0), |(a, b), (x, y)| (a + x / n, b + y / n));
        let (sxx, sxy) = pairs.iter().fold((0.0, 0.0), |(a, b), (x, y)| {
            (a + (x - mx) * (x - mx), b + (x - mx) * (y - my))
        });
        if sxx <= 0.0 || !sxx.is_finite() {
            return None;
        }
        let kg_per_v = sxy / sxx;
        let zero_kg = my - kg_per_v * mx;
        let (lo, hi) = pairs.iter().fold((f64::MAX, f64::MIN), |(lo, hi), (_, y)| {
            (lo.min(*y), hi.max(*y))
        });
        let max_residual_kg = pairs
            .iter()
            .map(|(x, y)| (kg_per_v * x + zero_kg - y).abs())
            .fold(0.0, f64::max);
        let span = (hi - lo).abs();
        // A span under 1 kg says nothing about the slope.
        (span >= 1.0
            && kg_per_v.is_finite()
            && max_residual_kg <= Self::MAX_RESIDUAL_KG + 0.001 * span)
            .then_some(Self {
                kg_per_v,
                zero_kg,
                pairs: pairs.len(),
                max_residual_kg,
            })
    }

    pub(crate) fn apply(&self, volts: f64) -> f64 {
        self.kg_per_v * volts + self.zero_kg
    }
}

/// Network-UTC rows of the four channels from a DAQ SD CSV (launch file or
/// its lead-up). Rows on the local clock are skipped: they cannot be aligned.
pub(crate) fn read_daq_csv(path: &Path) -> std::io::Result<Vec<(Channel, Sample)>> {
    let reader = BufReader::new(std::fs::File::open(path)?);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() || line.starts_with('#') || line.starts_with("timestamp_ms") {
            continue;
        }
        if let Some(row) = parse_daq_line(&line) {
            out.push(row);
        }
    }
    Ok(out)
}

pub(crate) fn parse_daq_line(line: &str) -> Option<(Channel, Sample)> {
    parse_sd_line(line, Source::DaqSd)
}

/// Network-UTC rows of the four channels from an external board's SD file.
pub(crate) fn read_external_csv(path: &Path) -> std::io::Result<Vec<(Channel, Sample)>> {
    let reader = BufReader::new(std::fs::File::open(path)?);
    let mut out = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.is_empty() || line.starts_with('#') || line.starts_with("timestamp_ms") {
            continue;
        }
        if let Some(row) = parse_sd_line(&line, Source::HtfpSd) {
            out.push(row);
        }
    }
    Ok(out)
}

/// Whether a board SD file's `# seds-sd-records` line (among its first
/// lines) lists `sensor`.
pub(crate) fn records_list(path: &Path, sensor: &str) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .take(17)
        .map_while(Result::ok)
        .filter_map(|l| {
            l.trim_end()
                .strip_prefix("# seds-sd-records,")
                .map(str::to_owned)
        })
        .any(|records| {
            records
                .split(',')
                .any(|entry| entry.split(':').next().map(str::trim) == Some(sensor))
        })
}

/// One board SD row of a known sensor on network time.
pub(crate) fn parse_sd_line(line: &str, source: Source) -> Option<(Channel, Sample)> {
    let fields = csv_fields(line);
    if fields.len() < 8 || fields[7].trim() != "network" {
        return None;
    }
    let sensor = fields[2].trim();
    let channel = Channel::ALL.into_iter().find(|c| match source {
        Source::DaqSd => c.daq_sensors().contains(&sensor),
        Source::HtfpSd => c.external_sensors().contains(&sensor),
        Source::GsTelemetry | Source::HtfpLive | Source::DaqSdVolts => false,
    })?;
    let t_ms = fields[0].trim().parse::<i64>().ok()?;
    let num = |i: usize| -> Option<f64> {
        fields
            .get(i)
            .and_then(|f| f.trim().parse::<f64>().ok())
            .filter(|v| !v.is_nan())
    };
    // The DAQ's volts records (`*_v`, format v4 on) declare `v=ovr`: their
    // `value` column is the over-range flag (empty in range, `1` above +full
    // scale, `-1` below -full scale; data-pipeline.md section 3.5), and a
    // flagged row's other numbers are invalid. A flagged row is the ±inf
    // over-range marker.
    if source == Source::DaqSd && sensor.ends_with("_v") {
        match fields.get(3).map(|f| f.trim()).unwrap_or("") {
            "" => {}
            "1" => {
                return Some((
                    channel,
                    Sample {
                        t_ms,
                        value: f64::INFINITY,
                        source,
                    },
                ));
            }
            "-1" => {
                return Some((
                    channel,
                    Sample {
                        t_ms,
                        value: f64::NEG_INFINITY,
                        source,
                    },
                ));
            }
            _ => return None,
        }
        // v5 load-cell inputs recorded as volts only: converted later with
        // the capture's station calibration (`VoltsMap`).
        if matches!(sensor, "kg1000_p5_v" | "kg50_p6_v") {
            let volts = num(5).or_else(|| num(6))?;
            if volts.is_infinite() {
                return Some((
                    channel,
                    Sample {
                        t_ms,
                        value: volts,
                        source,
                    },
                ));
            }
            return Some((
                channel,
                Sample {
                    t_ms,
                    value: volts,
                    source: Source::DaqSdVolts,
                },
            ));
        }
        let value = num(6)?;
        return Some((
            channel,
            Sample {
                t_ms,
                value,
                source,
            },
        ));
    }
    // `inf` / `-inf` is an over-range bin (format v4): kept as the marker.
    let value = [3usize, 6].iter().find_map(|i| num(*i))?;
    Some((
        channel,
        Sample {
            t_ms,
            value,
            source,
        },
    ))
}

pub(crate) fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    fields.push(current);
    fields
}
