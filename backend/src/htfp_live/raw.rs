//! HTFP raw volts (feature `raw_volts`): `kg1000_v`, `kg50_v` and `pt_v` per
//! sample, validated like the calibrated fields, recorded at full rate as
//! single-value rows (`HTFP_KG1000_V`, `HTFP_KG50_V`, `HTFP_PT_V`, sender
//! `HTFP`) and shown as 20 ms means, the live raw stream the calibration tab
//! calibrates the station HTFP calibration from. Display and record only.
use super::{Counts, DATA_TYPE, Reading, SOURCE, SampleIn, checked};
use crate::types::TelemetryRow;

/// AD7193 pin volts of the two load cells.
pub const KG1000_V_RANGE: (f64, f64) = (-0.05, 0.05);
pub const KG50_V_RANGE: (f64, f64) = (-0.05, 0.05);
/// PT connector volts.
pub const PT_V_RANGE: (f64, f64) = (-1.0, 6.0);
/// The recorded raw rows, in `Reading::volts` order.
pub const RAW_DATA_TYPES: [&str; 3] = ["HTFP_KG1000_V", "HTFP_KG50_V", "HTFP_PT_V"];

/// The sample's raw volts, each in range or None (counted per field and
/// marking the sample as having a bad field).
pub(super) fn checked_volts(s: &SampleIn, counts: &mut Counts, bad: &mut bool) -> [Option<f32>; 3] {
    [
        (
            s.kg1000_v,
            KG1000_V_RANGE,
            &mut counts.kg1000_v_out_of_range,
        ),
        (s.kg50_v, KG50_V_RANGE, &mut counts.kg50_v_out_of_range),
        (s.pt_v, PT_V_RANGE, &mut counts.pt_v_out_of_range),
    ]
    .map(|(v, range, counter)| checked(v, range, counter, bad).map(|v| v as f32))
}

/// Database writes one accepted sample takes: its `HTFP_LIVE` row when it
/// has a calibrated value, one row per raw value, and a source row when its
/// sources differ from `last`.
pub(super) fn writes(r: &Reading, last: Option<[Option<f32>; 4]>) -> usize {
    usize::from(r.values().iter().any(Option::is_some))
        + r.volts.iter().flatten().count()
        + usize::from(source_changed(r, last))
}

fn source_changed(r: &Reading, last: Option<[Option<f32>; 4]>) -> bool {
    last != Some(r.source)
}

/// Database writes of a batch of accepted samples.
pub(super) fn batch_writes(samples: &[Reading], mut last: Option<[Option<f32>; 4]>) -> usize {
    samples
        .iter()
        .map(|r| {
            let n = writes(r, last);
            last = Some(r.source);
            n
        })
        .sum()
}

/// Records one sample through `write(data_type, values)`; false as soon as
/// a write is refused (the sample is then not counted as accepted). A source
/// row first when the sample's sources differ from `last` (updated).
pub(super) fn record(
    r: &Reading,
    last: &mut Option<[Option<f32>; 4]>,
    mut write: impl FnMut(&str, &[Option<f32>]) -> bool,
) -> bool {
    if source_changed(r, *last) {
        if !write(super::station_cal::SOURCE_DATA_TYPE, &r.source) {
            return false;
        }
        *last = Some(r.source);
    }
    let live = r.values();
    if live.iter().any(Option::is_some) && !write(DATA_TYPE, &live) {
        return false;
    }
    for (data_type, value) in RAW_DATA_TYPES.iter().zip(r.volts) {
        if value.is_some() && !write(data_type, &[value]) {
            return false;
        }
    }
    true
}

/// Per-bin sums of the raw volts.
#[derive(Clone, Debug, Default)]
pub(super) struct VoltSums {
    sums: [f64; 3],
    n: [u32; 3],
}

impl VoltSums {
    pub(super) fn add(&mut self, volts: &[Option<f32>; 3]) {
        for ((sum, n), v) in self.sums.iter_mut().zip(self.n.iter_mut()).zip(volts) {
            if let Some(v) = v {
                *sum += f64::from(*v);
                *n += 1;
            }
        }
    }

    /// One mean row per raw field with values in the bin.
    pub(super) fn rows(&self, timestamp_ms: i64) -> Vec<TelemetryRow> {
        RAW_DATA_TYPES
            .iter()
            .zip(self.sums.iter().zip(self.n))
            .filter(|(_, (_, n))| *n > 0)
            .map(|(data_type, (sum, n))| TelemetryRow {
                timestamp_ms,
                data_type: (*data_type).into(),
                sender_id: SOURCE.into(),
                values: vec![Some((sum / f64::from(n)) as f32)],
                over_range: 0,
                over_range_low: 0,
            })
            .collect()
    }
}
