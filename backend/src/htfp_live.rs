//! Live HTFP (hybrid test-fire package) ingest: an external board streams
//! its load cells and its one PT to the station in HTTP POST batches
//! (docs/integration/htfp-live-ingest.md). The PT's `pressure_role` says
//! whether it is the ox tank PT (`tank_psi`), the combustion chamber PT
//! (`chamber_psi`) or off.
//!
//! Every accepted sample is recorded at full rate (`HTFP_LIVE`, sender
//! `HTFP`); the live display gets 20 ms means, the DAQ load-cell rate.
//! HTFP values are display and record only: they never reach the telemetry
//! task, the overpressure monitor, Abort, fill, the Launch mass gate, the
//! DAQ's dead chamber PT check, sequencing or any other automatic decision.
//! The handler only takes short locks of its own and never awaits the
//! database: accepted samples go to a bounded recorder queue
//! ([`queue`]) that a background task hands to the DB queue while half of
//! that stays free for the station's own telemetry (a full recorder queue is
//! a 503 with Retry-After). The upload authorization is cached
//! ([`auth_cache`]) so a slow session database delays no batch. Every
//! request is kept in [`ingest_log`] (last outcomes, refusals, silences).
use crate::auth::Permission;
use crate::chamber_source::PressureRole;
use crate::state::AppState;
use crate::telemetry_db::{DbQueueItem, DbWrite, LaunchClockMsg};
use crate::types::TelemetryRow;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, OnceLock};

mod auth_cache;
pub(crate) mod calibration;
pub(crate) mod calibration_upload;
pub(crate) mod chamber_source;
pub(crate) mod ingest_log;
pub(crate) mod queue;
mod raw;
pub(crate) mod station_cal;
pub(crate) mod tank_source;

pub const SOURCE: &str = "HTFP";
/// The sender of simulated HTFP data (batch `simulated: true`, or a
/// `stream_id` starting with `SIM_STREAM_PREFIX`), recorded and shown apart
/// from the real HTFP's: nothing that reads sender `HTFP` sees it.
pub const SIM_SOURCE: &str = "HTFP_SIM";
pub const SIM_STREAM_PREFIX: &str = "SIM-";
/// `payload_json` of every simulated row.
pub const SIM_PAYLOAD: &str = r#"{"simulated":true}"#;
pub const DATA_TYPE: &str = "HTFP_LIVE";
pub const SCHEMA: &str = "gs26.htfp-live.v1";
pub const ROUTE: &str = "/api/ingest/live/HTFP";
/// The same status as `GET ROUTE`.
pub const STATUS_ROUTE: &str = "/api/ingest/live/HTFP/status";
pub const MAX_SAMPLES_PER_BATCH: usize = 1_000;
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Rate limits over a one-second window.
pub const MAX_BATCHES_PER_S: u32 = 20;
pub const MAX_SAMPLES_PER_S: u32 = 2_500;
/// Display decimation: one mean row per bin (the DAQ load-cell rate).
pub const DISPLAY_BIN_MS: i64 = 20;
/// Clock skew of the newest sample against GS network time (now - utc_ms):
/// accepted silently inside [-FUTURE_OK, LATE_OK], accepted and flagged up to
/// [-FUTURE_REJECT, LATE_REJECT], refused beyond. LATE_REJECT is long so the
/// HTFP can resend what it buffered through an outage (`limits.max_late_ms`).
pub const FUTURE_OK_MS: i64 = 250;
pub const LATE_OK_MS: i64 = 5_000;
pub const FUTURE_REJECT_MS: i64 = 2_000;
pub const LATE_REJECT_MS: i64 = 300_000;
/// Retry hint for 429/503.
pub const RETRY_AFTER_MS: u64 = 500;
/// `kg1000_absent` batches, per-field validation (one bad value nulls only
/// that field), raw volts per sample (`kg1000_v`, `kg50_v`, `pt_v`) and the
/// station-owned HTFP calibration (`GET /api/ingest/live/HTFP/calibration`,
/// batch `calibration_revision`).
pub const FEATURES: &[&str] = &[
    "kg1000_absent",
    "pressure_absent",
    "per_field_validation",
    "raw_volts",
    "htfp_calibration",
    "htfp_calibration_upload",
    "simulated_flag",
];

/// The rate limits, as the reply advertises them (`limits`).
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Limits {
    pub batches_per_s: u32,
    pub samples_per_s: u32,
    /// The latest a batch's newest sample may be (GS network time minus
    /// `utc_ms`) and still be recorded: keep unsent samples this long.
    pub max_late_ms: i64,
}
pub const LIMITS: Limits = Limits {
    batches_per_s: MAX_BATCHES_PER_S,
    samples_per_s: MAX_SAMPLES_PER_S,
    max_late_ms: LATE_REJECT_MS,
};
/// Sane value ranges; a sample outside them is dropped and counted.
pub const KG1000_RANGE: (f64, f64) = (-200.0, 1_500.0);
pub const KG50_RANGE: (f64, f64) = (-100.0, 150.0);
pub const LOAD_RANGE: (f64, f64) = (-200.0, 1_700.0);
pub const TANK_PSI_RANGE: (f64, f64) = (-50.0, 2_500.0);
pub const CHAMBER_PSI_RANGE: (f64, f64) = (-50.0, 2_500.0);
const STREAM_ID_MAX: usize = 64;
/// The stream counts as connected for this long after its last batch.
const CONNECTED_MS: i64 = 2_000;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SampleIn {
    pub utc_ms: i64,
    /// Omitted or null when the batch says `kg1000_absent` (or the HTFP
    /// marks the 1000 kg cell faulted); counted in `kg1000_missing` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kg1000: Option<f64>,
    /// Omitted or null only when the batch says `kg50_absent`.
    #[serde(default)]
    pub kg50: Option<f64>,
    /// Null when KG1000 (or, without `kg50_absent`, KG50) is not valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_kg: Option<f64>,
    /// Only with `pressure_role` `ox_tank` (omitted or null otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tank_psi: Option<f64>,
    /// Only with `pressure_role` `chamber` (omitted or null otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chamber_psi: Option<f64>,
    /// KG1000 AD7193 pin volts (feature `raw_volts`), sent even when the
    /// calibrated `kg1000` is absent; recorded as `HTFP_KG1000_V`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kg1000_v: Option<f64>,
    /// KG50 AD7193 pin volts, recorded as `HTFP_KG50_V`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kg50_v: Option<f64>,
    /// PT connector volts in every `pressure_role` (incl. `off`), recorded
    /// as `HTFP_PT_V`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pt_v: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Batch {
    pub schema: String,
    pub source: String,
    pub stream_id: String,
    #[serde(default)]
    pub seq: Option<u64>,
    /// What the HTFP's PT measures (absent: `ox_tank`, or `off` when
    /// `tank_pressure_disabled` is true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pressure_role: Option<PressureRole>,
    /// The older form of `pressure_role != ox_tank`; when both are sent they
    /// must agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tank_pressure_disabled: Option<bool>,
    /// The HTFP has no calibrated 50 kg cell: `kg50` is omitted and
    /// `load_kg` is KG1000 alone. Not a fault.
    #[serde(default)]
    pub kg50_absent: bool,
    /// The HTFP has no usable 1000 kg cell (not fitted, uncalibrated or
    /// faulted): `kg1000` and `load_kg` are omitted; the PT still streams.
    #[serde(default)]
    pub kg1000_absent: bool,
    /// The HTFP PT is in fault (open input, out of range): no `tank_psi` /
    /// `chamber_psi` in this batch, and their absence is no fault.
    #[serde(default)]
    pub pressure_absent: bool,
    /// The station HTFP calibration revision the calibrated values were
    /// computed with (feature `htfp_calibration`); absent: the HTFP's own
    /// local calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_revision: Option<u64>,
    /// Simulated data, not a real test (feature `simulated_flag`; a
    /// `stream_id` starting with `SIM-` counts the same).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub simulated: bool,
    pub samples: Vec<SampleIn>,
}

impl Batch {
    /// Simulated data: `simulated: true` or a `SIM-` stream.
    pub fn is_simulated(&self) -> bool {
        self.simulated || self.stream_id.starts_with(SIM_STREAM_PREFIX)
    }

    /// The batch's pressure role (`Err`: `pressure_role` and
    /// `tank_pressure_disabled` contradict each other).
    pub fn role(&self) -> Result<PressureRole, String> {
        PressureRole::resolve(self.pressure_role, self.tank_pressure_disabled)
    }
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Counts {
    pub accepted: usize,
    pub duplicates: usize,
    /// Samples with at least one field out of range or not finite: that
    /// field is recorded as null, the rest of the sample is kept.
    pub out_of_range: usize,
    /// Per field: values out of range (nulled).
    pub kg1000_out_of_range: usize,
    pub kg50_out_of_range: usize,
    pub load_out_of_range: usize,
    pub psi_out_of_range: usize,
    /// Samples without `kg1000` while `kg1000_absent` is false (kept; kg1000
    /// and load_kg null).
    pub kg1000_missing: usize,
    /// Samples with no valid value left (dropped).
    pub no_values: usize,
    /// Samples without `tank_psi` in the `ox_tank` role (accepted).
    pub tank_psi_missing: usize,
    /// Samples without `chamber_psi` in the `chamber` role (accepted).
    pub chamber_psi_missing: usize,
    /// Samples without `kg50` while `kg50_absent` is false (kept; kg50 and
    /// load_kg null: the unloading term is undefined).
    pub kg50_missing: usize,
    /// Per raw field: volts out of range (nulled).
    pub kg1000_v_out_of_range: usize,
    pub kg50_v_out_of_range: usize,
    pub pt_v_out_of_range: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Reply {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub counts: Counts,
    /// Resend only samples after this (None: nothing accepted on this stream).
    pub last_accepted_utc_ms: Option<i64>,
    pub server_utc_ms: i64,
    /// GS network time minus the newest sample (positive: the sample is late).
    pub clock_skew_ms: Option<i64>,
    pub flags: Vec<&'static str>,
    pub retry_after_ms: Option<u64>,
    pub max_samples_per_batch: usize,
    /// What this station accepts beyond v1 (clients check before using it).
    pub features: &'static [&'static str],
    pub limits: Limits,
    /// The station launch clock, as `GET /api/launch_clock`.
    pub launch_clock: LaunchClockMsg,
    /// T0 in GS network UTC ms (None while idle or without a UTC anchor).
    pub t0_utc_ms: Option<i64>,
    pub tank_pressure_source: tank_source::Choice,
    pub chamber_pressure_source: chamber_source::Choice,
    /// The station HTFP calibration's revision
    /// (`GET /api/ingest/live/HTFP/calibration`): fetch it when it differs
    /// from the one the HTFP follows.
    pub htfp_calibration_revision: u64,
    /// The batch was simulated data: recorded and shown as `HTFP_SIM`, kept
    /// out of every source selection and report.
    pub simulated: bool,
    /// The recorded samples' `utc_ms` (the ingest log's backfill count).
    #[serde(skip)]
    pub accepted_utc_ms: Vec<i64>,
}

/// One display bin of accepted samples.
#[derive(Clone, Debug, Default)]
struct Bin {
    index: i64,
    last_ms: i64,
    n: u32,
    sums: [f64; 3],
    /// Finite values per cell (kg1000, kg50, load_kg).
    cells_n: [u32; 3],
    tank_sum: f64,
    tank_n: u32,
    chamber_sum: f64,
    chamber_n: u32,
    /// Raw volts (kg1000_v, kg50_v, pt_v).
    volts: raw::VoltSums,
}
impl Bin {
    /// The bin's `HTFP_LIVE` row (when any of its values is present) and
    /// its raw volt rows.
    fn rows(&self) -> Vec<TelemetryRow> {
        let live = self.row();
        let mut rows = Vec::with_capacity(4);
        if live.values.iter().any(Option::is_some) {
            rows.push(live);
        }
        rows.extend(self.volts.rows(self.last_ms));
        rows
    }
    fn row(&self) -> TelemetryRow {
        let mean = |i: usize| {
            (self.cells_n[i] > 0).then(|| (self.sums[i] / f64::from(self.cells_n[i])) as f32)
        };
        TelemetryRow {
            timestamp_ms: self.last_ms,
            data_type: DATA_TYPE.into(),
            sender_id: SOURCE.into(),
            values: vec![
                mean(0),
                mean(1),
                mean(2),
                (self.tank_n > 0).then(|| (self.tank_sum / f64::from(self.tank_n)) as f32),
                (self.chamber_n > 0).then(|| (self.chamber_sum / f64::from(self.chamber_n)) as f32),
            ],
            over_range: 0,
            over_range_low: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct Stream {
    stream_id: String,
    last_accepted_utc_ms: Option<i64>,
    bin: Option<Bin>,
    pressure_role: PressureRole,
    kg50_absent: bool,
    kg1000_absent: bool,
    pressure_absent: bool,
    calibration_revision: Option<u64>,
    /// The last batch was simulated data.
    simulated: bool,
    /// The station's own calibration of this stream's raw volts.
    station_cal: station_cal::StationCal,
    /// The value sources of the last recorded sample (`HTFP_LIVE_SOURCE`).
    last_source: Option<[Option<f32>; 4]>,
    /// The newest sample shown live: a batch the recorder refused (503
    /// busy) is shown anyway, and its resend is not shown twice.
    displayed_utc_ms: Option<i64>,
    last_batch_ms: Option<i64>,
    last_skew_ms: Option<i64>,
    totals: Counts,
    batches: u64,
    refused: u64,
    rate_window_ms: i64,
    rate_batches: u32,
    rate_samples: u32,
}

/// One accepted sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub utc_ms: i64,
    /// kg1000, kg50, load_kg (NaN when absent, faulted or out of range).
    pub cells: [f32; 3],
    pub tank_psi: Option<f32>,
    pub chamber_psi: Option<f32>,
    /// kg1000_v, kg50_v, pt_v.
    pub volts: [Option<f32>; 3],
    /// Where kg1000, kg50, load_kg and the psi came from
    /// (`station_cal::SOURCE_DATA_TYPE`).
    pub source: [Option<f32>; 4],
}

impl Reading {
    /// The recorded `HTFP_LIVE` values.
    fn values(&self) -> [Option<f32>; 5] {
        [
            Some(self.cells[0]).filter(|x| x.is_finite()),
            Some(self.cells[1]).filter(|x| x.is_finite()),
            Some(self.cells[2]).filter(|x| x.is_finite()),
            self.tank_psi,
            self.chamber_psi,
        ]
    }
}

/// The validated part of a batch.
#[derive(Debug, PartialEq)]
pub struct Accepted {
    pub samples: Vec<Reading>,
    pub counts: Counts,
}

fn in_range(v: f64, (lo, hi): (f64, f64)) -> bool {
    v.is_finite() && v >= lo && v <= hi
}

/// `v` if finite and in range; otherwise None, counting it and marking the
/// sample as having a bad field.
fn checked(v: Option<f64>, range: (f64, f64), counter: &mut usize, bad: &mut bool) -> Option<f64> {
    let v = v?;
    if in_range(v, range) {
        Some(v)
    } else {
        *counter += 1;
        *bad = true;
        None
    }
}

/// Per-sample validation against the stream's last accepted time (the
/// pressure role already checked by [`check_batch`]). Per field: a value
/// out of range or missing is recorded as null and the rest of the sample is
/// kept; only a sample with nothing valid left is dropped.
pub fn validate(batch: &Batch, last_accepted_utc_ms: Option<i64>) -> Accepted {
    let role = batch.role().unwrap_or_default();
    let tank_on = role == PressureRole::OxTank;
    let chamber_on = role == PressureRole::Chamber;
    let mut counts = Counts::default();
    let mut last = last_accepted_utc_ms;
    let mut samples = Vec::with_capacity(batch.samples.len());
    for s in &batch.samples {
        if last.is_some_and(|last| s.utc_ms <= last) {
            counts.duplicates += 1;
            continue;
        }
        if !batch.kg1000_absent && s.kg1000.is_none() {
            counts.kg1000_missing += 1;
        }
        if !batch.kg50_absent && s.kg50.is_none() {
            counts.kg50_missing += 1;
        }
        let mut bad = false;
        let kg1000 = checked(
            s.kg1000.filter(|_| !batch.kg1000_absent),
            KG1000_RANGE,
            &mut counts.kg1000_out_of_range,
            &mut bad,
        );
        let kg50 = checked(
            s.kg50.filter(|_| !batch.kg50_absent),
            KG50_RANGE,
            &mut counts.kg50_out_of_range,
            &mut bad,
        );
        // load_kg needs a valid KG1000 and (unless kg50_absent) a valid KG50.
        let load_defined = kg1000.is_some() && (batch.kg50_absent || kg50.is_some());
        let load = checked(
            s.load_kg.filter(|_| load_defined),
            LOAD_RANGE,
            &mut counts.load_out_of_range,
            &mut bad,
        );
        let tank = checked(
            s.tank_psi.filter(|_| tank_on && !batch.pressure_absent),
            TANK_PSI_RANGE,
            &mut counts.psi_out_of_range,
            &mut bad,
        );
        let chamber = checked(
            s.chamber_psi
                .filter(|_| chamber_on && !batch.pressure_absent),
            CHAMBER_PSI_RANGE,
            &mut counts.psi_out_of_range,
            &mut bad,
        );
        let volts = raw::checked_volts(s, &mut counts, &mut bad);
        if bad {
            counts.out_of_range += 1;
        }
        if kg1000.is_none()
            && kg50.is_none()
            && load.is_none()
            && tank.is_none()
            && chamber.is_none()
            && volts.iter().all(Option::is_none)
        {
            counts.no_values += 1;
            continue;
        }
        if tank_on && !batch.pressure_absent && tank.is_none() {
            counts.tank_psi_missing += 1;
        }
        if chamber_on && !batch.pressure_absent && chamber.is_none() {
            counts.chamber_psi_missing += 1;
        }
        last = Some(s.utc_ms);
        counts.accepted += 1;
        let cell = |v: Option<f64>| v.map_or(f32::NAN, |v| v as f32);
        samples.push(Reading {
            utc_ms: s.utc_ms,
            cells: [cell(kg1000), cell(kg50), cell(load)],
            tank_psi: tank.map(|p| p as f32),
            chamber_psi: chamber.map(|p| p as f32),
            volts,
            source: [None; 4],
        });
    }
    Accepted { samples, counts }
}

/// Structural checks; `Err((status, code, message))`.
pub fn check_batch(batch: &Batch) -> Result<(), (StatusCode, &'static str, String)> {
    if batch.schema != SCHEMA {
        return Err((
            StatusCode::BAD_REQUEST,
            "schema",
            format!("schema must be \"{SCHEMA}\""),
        ));
    }
    if batch.source != SOURCE {
        return Err((
            StatusCode::BAD_REQUEST,
            "source",
            format!("source must be \"{SOURCE}\""),
        ));
    }
    let id = batch.stream_id.as_str();
    if id.is_empty()
        || id.len() > STREAM_ID_MAX
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "stream_id",
            format!("stream_id must be 1-{STREAM_ID_MAX} characters of A-Z a-z 0-9 - _ . :"),
        ));
    }
    let role = batch
        .role()
        .map_err(|message| (StatusCode::BAD_REQUEST, "pressure_role", message))?;
    for (field, sent, allowed) in [
        (
            "tank_psi",
            batch.samples.iter().any(|s| s.tank_psi.is_some()),
            PressureRole::OxTank,
        ),
        (
            "chamber_psi",
            batch.samples.iter().any(|s| s.chamber_psi.is_some()),
            PressureRole::Chamber,
        ),
    ] {
        if sent && role != allowed {
            return Err((
                StatusCode::BAD_REQUEST,
                "pressure_role",
                format!(
                    "{field} is sent only with pressure_role \"{}\"; this batch's role is \"{}\" (omit {field} or send it as null)",
                    allowed.as_str(),
                    role.as_str()
                ),
            ));
        }
    }
    if batch.samples.len() > MAX_SAMPLES_PER_BATCH {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "batch_too_large",
            format!(
                "at most {MAX_SAMPLES_PER_BATCH} samples per batch ({} sent)",
                batch.samples.len()
            ),
        ));
    }
    Ok(())
}

/// Clock skew verdict for the newest sample: Ok(flagged) or Err(message).
pub fn skew_verdict(skew_ms: i64) -> Result<bool, String> {
    if skew_ms < -FUTURE_REJECT_MS {
        return Err(format!(
            "samples are {} ms ahead of GS network time (limit {FUTURE_REJECT_MS} ms); resync the HTFP clock",
            -skew_ms
        ));
    }
    if skew_ms > LATE_REJECT_MS {
        return Err(format!(
            "samples are {skew_ms} ms behind GS network time (limit {LATE_REJECT_MS} ms); drop them or resync the HTFP clock"
        ));
    }
    Ok(!(-FUTURE_OK_MS..=LATE_OK_MS).contains(&skew_ms))
}

impl Stream {
    /// Charge a batch to the rate window; false when over a limit.
    fn admit_rate(&mut self, now: i64, samples: usize) -> bool {
        if now - self.rate_window_ms >= 1_000 || now < self.rate_window_ms {
            self.rate_window_ms = now;
            self.rate_batches = 0;
            self.rate_samples = 0;
        }
        let samples = u32::try_from(samples).unwrap_or(u32::MAX);
        if self.rate_batches + 1 > MAX_BATCHES_PER_S
            || self.rate_samples.saturating_add(samples) > MAX_SAMPLES_PER_S
        {
            return false;
        }
        self.rate_batches += 1;
        self.rate_samples += samples;
        true
    }

    /// Fold accepted samples into display bins; returns the completed bins.
    fn display_rows(&mut self, samples: &[Reading]) -> Vec<TelemetryRow> {
        let mut rows = Vec::new();
        for r in samples {
            let (t, v) = (&r.utc_ms, &r.cells);
            let index = t.div_euclid(DISPLAY_BIN_MS);
            if self.bin.as_ref().is_some_and(|b| b.index != index)
                && let Some(done) = self.bin.take()
            {
                rows.extend(done.rows());
            }
            let bin = self.bin.get_or_insert_with(|| Bin {
                index,
                ..Bin::default()
            });
            bin.last_ms = *t;
            bin.n += 1;
            for ((sum, n), value) in bin.sums.iter_mut().zip(bin.cells_n.iter_mut()).zip(v) {
                if value.is_finite() {
                    *sum += f64::from(*value);
                    *n += 1;
                }
            }
            if let Some(p) = r.tank_psi {
                bin.tank_sum += f64::from(p);
                bin.tank_n += 1;
            }
            if let Some(p) = r.chamber_psi {
                bin.chamber_sum += f64::from(p);
                bin.chamber_n += 1;
            }
            bin.volts.add(&r.volts);
        }
        // The last bin goes out with its batch: holding it for the next one
        // kept the newest value off the display for a whole batch (~150 ms).
        if let Some(open) = self.bin.take() {
            rows.extend(open.rows());
        }
        rows
    }

    /// Display rows of a batch the recorder refused (503 busy): the live
    /// view never waits for the recorder. Nothing is recorded; the resend is,
    /// and its samples shown here are not shown again.
    fn display_unrecorded(&mut self, samples: &[Reading]) -> Vec<TelemetryRow> {
        let from = self.not_yet_displayed(samples);
        let rows = self.display_rows(&samples[from..]);
        if let Some(last) = samples.last() {
            self.displayed_utc_ms = Some(
                self.displayed_utc_ms
                    .map_or(last.utc_ms, |d| d.max(last.utc_ms)),
            );
        }
        rows
    }

    /// The first of `samples` (increasing `utc_ms`) not shown live yet.
    fn not_yet_displayed(&self, samples: &[Reading]) -> usize {
        samples.partition_point(|r| self.displayed_utc_ms.is_some_and(|d| r.utc_ms <= d))
    }
}

#[derive(Default)]
struct Ingest {
    stream: Stream,
    selector: tank_source::Selector,
    chamber: chamber_source::Selector,
}

static INGEST: OnceLock<Mutex<Ingest>> = OnceLock::new();
fn ingest() -> std::sync::MutexGuard<'static, Ingest> {
    INGEST
        .get_or_init(|| Mutex::new(Ingest::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn launch_clock_parts(state: &AppState) -> (LaunchClockMsg, Option<i64>) {
    let presented = state.launch_clock_presentation_snapshot();
    let t0 = crate::telemetry_task::launch_clock_t0_ms(&state.launch_clock_snapshot());
    (presented, t0)
}

fn db_reserve(state: &AppState) -> usize {
    queue::db_reserve(state)
}

fn telemetry_write(
    t_ms: i64,
    data_type: &str,
    sender: &str,
    values: &[Option<f32>],
) -> DbQueueItem {
    DbQueueItem::Write(DbWrite::Telemetry {
        timestamp_ms: t_ms,
        source_timestamp_ms: Some(t_ms),
        data_type: data_type.into(),
        sender_id: sender.into(),
        values_json: crate::over_range::marked_values_json(values),
        payload_json: if sender == SIM_SOURCE {
            SIM_PAYLOAD.into()
        } else {
            "[]".into()
        },
    })
}

/// Publish a display row (live view and reconnect cache), never awaiting.
fn publish(state: &AppState, row: TelemetryRow) {
    state.cache_recent_telemetry(row.clone());
    let _ = state.ws_tx.send(row);
}

/// A selected-source tank pressure row (display, and recorded when the
/// queue has room above the reserve).
fn publish_selected(state: &AppState, source: tank_source::Source, t_ms: i64, psi: f32) {
    let values = vec![Some(psi), Some(source.code())];
    if state.db_queue_tx.capacity() > db_reserve(state) {
        let _ = state.db_queue_tx.try_send(telemetry_write(
            t_ms,
            tank_source::SELECTED_DATA_TYPE,
            "GS",
            &values,
        ));
    }
    publish(
        state,
        TelemetryRow {
            timestamp_ms: t_ms,
            data_type: tank_source::SELECTED_DATA_TYPE.into(),
            sender_id: "GS".into(),
            values,
            over_range: 0,
            over_range_low: 0,
        },
    );
}

fn announce(state: &AppState, message: Option<String>) {
    if let Some(message) = message {
        log::info!("{message}");
        state.add_notification(message.clone());
        crate::web::persist_message_db_only(state, message);
    }
}

fn reply_json(status: StatusCode, reply: &Reply) -> Response {
    let mut response = (status, Json(reply)).into_response();
    if let Some(ms) = reply.retry_after_ms {
        let secs = ms.div_ceil(1000).max(1);
        if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
    }
    response
}

/// The outcome of one batch against the shared ingest state (no awaits).
pub(crate) fn handle_batch(state: &AppState, batch: Batch, now: i64) -> (StatusCode, Reply) {
    let (launch_clock, t0) = launch_clock_parts(state);
    let mut guard = ingest();
    let Ingest {
        stream,
        selector,
        chamber,
    } = &mut *guard;
    // check_batch refused a contradiction.
    let role = batch.role().unwrap_or_default();
    let simulated = batch.is_simulated();
    let sender = if simulated { SIM_SOURCE } else { SOURCE };
    // A second client (another stream_id) while this stream is connected
    // would reset the dedupe and the totals on every alternating batch: it
    // is refused until this stream has been silent for CONNECTED_MS.
    let other_age = stream.last_batch_ms.map(|t| now - t);
    let conflict = !stream.stream_id.is_empty()
        && stream.stream_id != batch.stream_id
        && other_age.is_some_and(|age| age.abs() < CONNECTED_MS);
    if !conflict {
        if stream.stream_id != batch.stream_id {
            // A new stream (HTFP restart, or another client after the last
            // one fell silent): its clock restarts the dedupe.
            *stream = Stream {
                stream_id: batch.stream_id.clone(),
                ..Stream::default()
            };
        }
        stream.last_batch_ms = Some(now);
        stream.pressure_role = role;
        stream.kg50_absent = batch.kg50_absent;
        stream.kg1000_absent = batch.kg1000_absent;
        stream.pressure_absent = batch.pressure_absent;
        stream.calibration_revision = batch.calibration_revision;
        stream.simulated = simulated;
    }
    let clock = clock_ms();
    // Simulated data never feeds the tank or chamber source rules (nor so
    // the fire tank pressure or the DAQ chamber stand-in).
    if !conflict && !simulated {
        selector.observe_htfp(clock, role.tank_pressure_disabled());
        chamber.observe_htfp(role);
    }
    let (choice, message) = selector.evaluate(clock, t0, tank_source::vb_trust(state));
    announce(state, message);
    let (chamber_choice, message) = chamber.evaluate(clock, t0);
    announce(state, message);
    let newest = batch.samples.iter().map(|s| s.utc_ms).max();
    let skew = newest.map(|t| now - t);
    if !conflict {
        stream.last_skew_ms = skew.or(stream.last_skew_ms);
    }
    let mut reply = Reply {
        status: "ok",
        code: None,
        message: None,
        seq: batch.seq,
        counts: Counts::default(),
        last_accepted_utc_ms: if conflict {
            None
        } else {
            stream.last_accepted_utc_ms
        },
        server_utc_ms: now,
        clock_skew_ms: skew,
        flags: Vec::new(),
        retry_after_ms: None,
        max_samples_per_batch: MAX_SAMPLES_PER_BATCH,
        features: FEATURES,
        limits: LIMITS,
        launch_clock,
        t0_utc_ms: to_network(t0),
        tank_pressure_source: tank_to_network(choice),
        chamber_pressure_source: chamber_to_network(chamber_choice),
        htfp_calibration_revision: calibration::revision(),
        simulated,
        accepted_utc_ms: Vec::new(),
    };
    let refuse = |stream: &mut Stream,
                  mut reply: Reply,
                  status: StatusCode,
                  code: &'static str,
                  message: String,
                  retry: Option<u64>| {
        stream.refused += 1;
        reply.status = "error";
        reply.code = Some(code);
        reply.message = Some(message);
        reply.retry_after_ms = retry;
        (status, reply)
    };
    if crate::rrls::is_rrls() {
        return refuse(
            stream,
            reply,
            StatusCode::CONFLICT,
            "not_primary",
            "this station is an RRLS relay; stream to the primary GroundStation".into(),
            None,
        );
    }
    if conflict {
        let message = format!(
            "another HTFP stream ({}) sent a batch {} ms ago; only one HTFP client streams at a time. Stop the other client, or wait until it has been silent for {CONNECTED_MS} ms: this stream then takes over",
            stream.stream_id,
            other_age.unwrap_or_default().max(0)
        );
        return refuse(
            stream,
            reply,
            StatusCode::CONFLICT,
            "stream_conflict",
            message,
            Some(CONNECTED_MS as u64),
        );
    }
    let flagged = match skew.map(skew_verdict) {
        Some(Err(message)) => {
            return refuse(
                stream,
                reply,
                StatusCode::CONFLICT,
                "clock_skew",
                message,
                None,
            );
        }
        Some(Ok(flagged)) => flagged,
        None => false,
    };
    if flagged {
        reply.flags.push("clock_skew");
    }
    if !stream.admit_rate(now, batch.samples.len()) {
        return refuse(
            stream,
            reply,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!(
                "over {MAX_BATCHES_PER_S} batches or {MAX_SAMPLES_PER_S} samples per second; resend this batch after retry_after_ms"
            ),
            Some(RETRY_AFTER_MS),
        );
    }
    let mut accepted = validate(&batch, stream.last_accepted_utc_ms);
    // The station's own calibration of the raw volts (section 2.6).
    stream.station_cal.apply(
        &mut accepted.samples,
        role,
        batch.kg50_absent,
        &calibration::current(),
        to_network(t0),
    );
    // The batch's DB writes go to the recorder queue, all or none.
    let mut writes = Vec::new();
    let mut last_source = stream.last_source;
    for r in &accepted.samples {
        raw::record(r, &mut last_source, |data_type, values| {
            writes.push(telemetry_write(r.utc_ms, data_type, sender, values));
            true
        });
    }
    if !queue::push(writes) {
        let queued = queue::snapshot();
        let mut shown = stream.display_unrecorded(&accepted.samples);
        if simulated {
            for row in &mut shown {
                row.sender_id = SIM_SOURCE.into();
            }
        }
        let refused = refuse(
            stream,
            reply,
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            format!(
                "the station recorder is busy ({} of {} queued writes waiting for the database); resend this batch after retry_after_ms (samples at or before last_accepted_utc_ms are dropped as duplicates)",
                queued.queued, queued.capacity
            ),
            Some(RETRY_AFTER_MS),
        );
        drop(guard);
        for row in shown {
            publish(state, row);
        }
        return refused;
    }
    stream.last_source = last_source;
    let recorded = accepted.samples.len();
    reply.accepted_utc_ms = accepted.samples.iter().map(|r| r.utc_ms).collect();
    if let Some(last) = accepted.samples.last() {
        stream.last_accepted_utc_ms = Some(last.utc_ms);
    }
    let counts = accepted.counts;
    for (total, add) in [
        (&mut stream.totals.accepted, counts.accepted),
        (&mut stream.totals.duplicates, counts.duplicates),
        (&mut stream.totals.out_of_range, counts.out_of_range),
        (&mut stream.totals.tank_psi_missing, counts.tank_psi_missing),
        (
            &mut stream.totals.chamber_psi_missing,
            counts.chamber_psi_missing,
        ),
        (&mut stream.totals.kg50_missing, counts.kg50_missing),
        (
            &mut stream.totals.kg1000_out_of_range,
            counts.kg1000_out_of_range,
        ),
        (
            &mut stream.totals.kg50_out_of_range,
            counts.kg50_out_of_range,
        ),
        (
            &mut stream.totals.load_out_of_range,
            counts.load_out_of_range,
        ),
        (&mut stream.totals.psi_out_of_range, counts.psi_out_of_range),
        (&mut stream.totals.kg1000_missing, counts.kg1000_missing),
        (&mut stream.totals.no_values, counts.no_values),
        (
            &mut stream.totals.kg1000_v_out_of_range,
            counts.kg1000_v_out_of_range,
        ),
        (
            &mut stream.totals.kg50_v_out_of_range,
            counts.kg50_v_out_of_range,
        ),
        (
            &mut stream.totals.pt_v_out_of_range,
            counts.pt_v_out_of_range,
        ),
    ] {
        *total += add;
    }
    stream.batches += 1;
    // The recorded tank readings feed the HTFP side of the source rule; the
    // reply carries the choice with them.
    if !simulated {
        selector.observe_htfp_tank(
            clock,
            accepted.samples[..recorded]
                .iter()
                .filter_map(|r| r.tank_psi.map(|psi| (r.utc_ms, psi))),
        );
    }
    let (choice, message) = selector.evaluate(clock, t0, tank_source::vb_trust(state));
    reply.tank_pressure_source = tank_to_network(choice);
    // The recorded chamber readings: the HTFP side of the chamber rule
    // (display and record only).
    if !simulated {
        chamber.observe_htfp_chamber(
            clock,
            accepted.samples[..recorded]
                .iter()
                .filter(|r| r.chamber_psi.is_some())
                .count(),
        );
    }
    let (chamber_choice, chamber_message) = chamber.evaluate(clock, t0);
    reply.chamber_pressure_source = chamber_to_network(chamber_choice);
    // Rows of samples shown while the recorder refused them are not shown
    // twice (the selected tank pressure still takes every row).
    let shown_through = stream.displayed_utc_ms;
    let mut rows = stream.display_rows(&accepted.samples[..recorded]);
    if let Some(last) = accepted.samples.last() {
        stream.displayed_utc_ms = Some(shown_through.map_or(last.utc_ms, |d| d.max(last.utc_ms)));
    }
    if simulated {
        for row in &mut rows {
            row.sender_id = SIM_SOURCE.into();
        }
    }
    let selected = !simulated && selector.current() == tank_source::Source::Htfp;
    let mut selected_rows = Vec::new();
    for row in rows.iter().filter(|row| row.data_type == DATA_TYPE) {
        if selected
            && let Some(psi) = row.values.get(3).copied().flatten()
            && selector.selected_due(tank_source::Source::Htfp, row.timestamp_ms)
        {
            selected_rows.push((row.timestamp_ms, psi));
        }
    }
    drop(guard);
    queue::drain(state);
    announce(state, message);
    announce(state, chamber_message);
    // The HTFP chamber PT is no longer copied into the DAQ chamber channel:
    // the layout's `stand_ins` show it on the DAQ cards, labelled HTFP.
    for row in rows
        .into_iter()
        .filter(|row| shown_through.is_none_or(|d| row.timestamp_ms > d))
    {
        publish(state, row);
    }
    for (t, psi) in selected_rows {
        publish_selected(state, tank_source::Source::Htfp, t, psi);
    }
    reply.counts = counts;
    reply.last_accepted_utc_ms = ingest().stream.last_accepted_utc_ms;
    if reply.counts.out_of_range > 0 {
        reply.flags.push("out_of_range");
    }
    if reply.counts.kg50_missing > 0 {
        reply.flags.push("kg50_missing");
    }
    for (n, flag) in [
        (reply.counts.kg1000_out_of_range, "kg1000_out_of_range"),
        (reply.counts.kg50_out_of_range, "kg50_out_of_range"),
        (reply.counts.load_out_of_range, "load_out_of_range"),
        (reply.counts.psi_out_of_range, "psi_out_of_range"),
        (reply.counts.kg1000_missing, "kg1000_missing"),
        (reply.counts.no_values, "no_values"),
        (reply.counts.kg1000_v_out_of_range, "kg1000_v_out_of_range"),
        (reply.counts.kg50_v_out_of_range, "kg50_v_out_of_range"),
        (reply.counts.pt_v_out_of_range, "pt_v_out_of_range"),
    ] {
        if n > 0 {
            reply.flags.push(flag);
        }
    }
    if reply.counts.tank_psi_missing > 0 {
        reply.flags.push("tank_psi_missing");
    }
    if reply.counts.chamber_psi_missing > 0 {
        reply.flags.push("chamber_psi_missing");
    }
    (StatusCode::OK, reply)
}

/// The HTFP PT's role as the last batch gave it (`ox_tank` before any).
pub fn pressure_role() -> PressureRole {
    ingest().stream.pressure_role
}

/// GS network time: the clock HTFP syncs to and stamps samples with.
fn now_ms() -> i64 {
    crate::telemetry_task::displayed_network_utc_ms()
}
/// The launch clock's own time base, for the tank source selector.
fn clock_ms() -> i64 {
    crate::telemetry_task::procedure_clock::timestamp_ms()
}
/// A launch-clock time (T0) in GS network time, the base of `utc_ms` and
/// `server_utc_ms`: the launch clock runs on the station's procedure clock
/// (host time), which can differ from the network time the station synced to.
/// Unchanged while the station has no network time (then both are host time).
/// Display only: the launch clock itself is never changed.
fn to_network(t_clock_ms: Option<i64>) -> Option<i64> {
    let offset =
        crate::telemetry_task::recording_network_utc_ms().map_or(0, |net| net - clock_ms());
    t_clock_ms.map(|t| t.saturating_add(offset))
}
fn tank_to_network(mut choice: tank_source::Choice) -> tank_source::Choice {
    choice.fire_t0_utc_ms = to_network(choice.fire_t0_utc_ms);
    choice
}
fn chamber_to_network(mut choice: chamber_source::Choice) -> chamber_source::Choice {
    choice.fire_t0_utc_ms = to_network(choice.fire_t0_utc_ms);
    choice
}

async fn post_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let started = std::time::Instant::now();
    let parsed = serde_json::from_slice::<Batch>(&body);
    let (stream_id, seq, samples, simulated) =
        parsed.as_ref().map_or((None, None, 0, false), |b| {
            (
                Some(b.stream_id.clone()),
                b.seq,
                b.samples.len(),
                b.is_simulated(),
            )
        });
    let mut accepted_utc_ms = Vec::new();
    let (response, reply, early_code) =
        ingest_request(&state, &headers, parsed, &mut accepted_utc_ms).await;
    let status = response.status();
    let outcome = ingest_log::BatchOutcome {
        received_utc_ms: now_ms(),
        stream_id,
        seq,
        simulated,
        samples,
        accepted: reply.as_ref().map_or(0, |r| r.counts.accepted),
        duplicates: reply.as_ref().map_or(0, |r| r.counts.duplicates),
        http_status: status.as_u16(),
        status: reply
            .as_ref()
            .map_or(if status.is_success() { "ok" } else { "error" }, |r| {
                r.status
            }),
        code: reply.as_ref().map_or_else(
            || early_code.or_else(|| (!status.is_success()).then(|| refusal_code(status))),
            |r| r.code,
        ),
        duration_ms: started.elapsed().as_secs_f64() * 1e3,
    };
    ingest_log::record(outcome, &accepted_utc_ms);
    response
}

/// The `code` of a refusal made before the batch reached the stream state.
fn refusal_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::PAYLOAD_TOO_LARGE => "batch_too_large",
        StatusCode::BAD_REQUEST => "bad_request",
        _ => "error",
    }
}

/// One ingest request: the response, its reply when the batch reached the
/// stream state, or else the refusal's `code` when it has one.
/// `accepted_utc_ms` gets the recorded samples' times.
async fn ingest_request(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    parsed: Result<Batch, serde_json::Error>,
    accepted_utc_ms: &mut Vec<i64>,
) -> (Response, Option<Reply>, Option<&'static str>) {
    if let Err(response) = auth_cache::authorize(state, headers).await {
        return (response, None, None);
    }
    let batch = match parsed {
        Ok(batch) => batch,
        Err(err) => {
            return (
                error_response(StatusCode::BAD_REQUEST, "invalid_json", err.to_string()),
                None,
                Some("invalid_json"),
            );
        }
    };
    if let Err((status, code, message)) = check_batch(&batch) {
        return (error_response(status, code, message), None, Some(code));
    }
    let (status, mut reply) = handle_batch(state, batch, now_ms());
    *accepted_utc_ms = std::mem::take(&mut reply.accepted_utc_ms);
    (reply_json(status, &reply), Some(reply), None)
}

fn error_response(status: StatusCode, code: &'static str, message: String) -> Response {
    (
        status,
        Json(serde_json::json!({"status": "error", "code": code, "message": message})),
    )
        .into_response()
}

#[derive(Serialize)]
pub struct Status {
    pub source: &'static str,
    pub connected: bool,
    pub stream_id: Option<String>,
    pub last_batch_age_ms: Option<i64>,
    pub last_accepted_utc_ms: Option<i64>,
    pub clock_skew_ms: Option<i64>,
    /// The last batch's pressure role (`ox_tank` before any batch).
    pub pressure_role: PressureRole,
    /// `pressure_role != ox_tank`.
    pub tank_pressure_disabled: bool,
    pub kg50_absent: bool,
    pub kg1000_absent: bool,
    pub pressure_absent: bool,
    pub batches: u64,
    pub refused: u64,
    pub totals: Counts,
    pub tank_pressure_source: tank_source::Choice,
    pub chamber_pressure_source: chamber_source::Choice,
    /// TEMPORARY (htfp_chamber_feed): the HTFP chamber PT is shown as the DAQ
    /// chamber pressure now (the DAQ chamber channel is silent).
    pub chamber_stand_in: bool,
    /// The station HTFP calibration's revision.
    pub htfp_calibration_revision: u64,
    /// The last batch was simulated data (shown and recorded as `HTFP_SIM`).
    pub simulated: bool,
    /// The last batch's `calibration_revision` (null: the HTFP computed its
    /// values with its own local calibration, or sent no batch yet).
    pub calibration_revision: Option<u64>,
    /// The live calibrated values follow the station's current HTFP
    /// calibration (`calibration_revision == htfp_calibration_revision`).
    pub calibration_current: bool,
    /// Where the last recorded sample's values came from, as
    /// `HTFP_LIVE_SOURCE`: `[kg1000, kg50, load_kg, psi]`, each the station
    /// HTFP calibration revision, -1 (the HTFP's own value) or null.
    pub value_sources: [Option<f32>; 4],
    /// The recorder queue between this ingest and the database.
    pub recorder_queue: queue::RecorderQueue,
    /// Silences, refusals per reason and the last batch outcomes.
    #[serde(flatten)]
    pub ingest: ingest_log::Snapshot,
}

pub(crate) fn status(state: &AppState, now: i64) -> Status {
    let (_, t0) = launch_clock_parts(state);
    let mut guard = ingest();
    let clock = clock_ms();
    let (choice, message) = guard
        .selector
        .evaluate(clock, t0, tank_source::vb_trust(state));
    let (chamber_choice, chamber_message) = guard.chamber.evaluate(clock, t0);
    let s = &guard.stream;
    let mut status = Status {
        source: SOURCE,
        connected: s.last_batch_ms.is_some_and(|t| now - t <= CONNECTED_MS),
        stream_id: (!s.stream_id.is_empty()).then(|| s.stream_id.clone()),
        last_batch_age_ms: s.last_batch_ms.map(|t| now - t),
        last_accepted_utc_ms: s.last_accepted_utc_ms,
        clock_skew_ms: s.last_skew_ms,
        pressure_role: s.pressure_role,
        tank_pressure_disabled: s.pressure_role.tank_pressure_disabled(),
        kg50_absent: s.kg50_absent,
        kg1000_absent: s.kg1000_absent,
        pressure_absent: s.pressure_absent,
        batches: s.batches,
        refused: s.refused,
        totals: s.totals.clone(),
        tank_pressure_source: tank_to_network(choice),
        chamber_pressure_source: chamber_to_network(chamber_choice),
        chamber_stand_in: false,
        htfp_calibration_revision: calibration::revision(),
        simulated: s.simulated,
        calibration_revision: s.calibration_revision,
        calibration_current: false,
        value_sources: s.last_source.unwrap_or_default(),
        recorder_queue: queue::snapshot(),
        ingest: ingest_log::snapshot(now),
    };
    status.calibration_current =
        status.calibration_revision == Some(status.htfp_calibration_revision);
    drop(guard);
    // TEMPORARY (htfp_chamber_feed).
    status.chamber_stand_in =
        crate::htfp_chamber_feed::feeding(&status.chamber_pressure_source, clock);
    announce(state, message);
    announce(state, chamber_message);
    status
}

async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // A viewer, or the streaming client itself (an upload token holds only
    // upload_board_data).
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
        && crate::web::authorize_headers(&state, &headers, Permission::UploadBoardData)
            .await
            .is_err()
    {
        return response;
    }
    Json(status(&state, now_ms())).into_response()
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            ROUTE,
            routing::get(get_status)
                .post(post_batch)
                .layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
        )
        .route(STATUS_ROUTE, routing::get(get_status))
        .merge(calibration::routes())
}

/// Feeds the Valve Board tank PT and the DAQ chamber PT into the source
/// selectors and keeps the selected tank trace and the per-fire choices
/// current while HTFP is quiet.
/// It only reads the live broadcast (lagging drops its own copies, never the
/// station's) and takes no lock the safety path holds.
pub(crate) async fn service(
    state: Arc<AppState>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    tokio::spawn(queue::drainer(state.clone(), shutdown_rx.resubscribe()));
    let mut rows = state.ws_tx.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let valve_board = crate::types::Board::ValveBoard.sender_id();
    let daq = crate::types::Board::DaqBoard.sender_id();
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => break,
            _ = tick.tick() => {
                ingest_log::check_silence(now_ms());
                let (_, t0) = launch_clock_parts(&state);
                let clock = clock_ms();
                let (message, chamber_message) = {
                    let mut guard = ingest();
                    let message = guard
                        .selector
                        .evaluate(clock, t0, tank_source::vb_trust(&state))
                        .1;
                    (message, guard.chamber.evaluate(clock, t0).1)
                };
                announce(&state, message);
                announce(&state, chamber_message);
            }
            row = rows.recv() => match row {
                Ok(row) if row.sender_id == valve_board
                    && crate::telemetry_schema::canonical_type_name(&row.data_type)
                        == crate::telemetry_schema::OX_TANK_PRESSURE =>
                {
                    let psi = row.values.first().copied().flatten();
                    let now = clock_ms();
                    let emit = {
                        let mut guard = ingest();
                        guard.selector.observe_valve_board(now, psi);
                        let selected = guard.selector.current() == tank_source::Source::ValveBoard;
                        selected
                            && psi.is_some()
                            && guard.selector.selected_due(tank_source::Source::ValveBoard, row.timestamp_ms)
                    };
                    if emit && let Some(psi) = psi {
                        publish_selected(&state, tank_source::Source::ValveBoard, row.timestamp_ms, psi);
                    }
                }
                // The DAQ's own chamber PT rows: the DAQ side of the
                // chamber source rule (read only). The HTFP rows fed into
                // the DAQ chamber channel (TEMPORARY, htfp_chamber_feed) are
                // not the DAQ's and fall through.
                Ok(row) if row.sender_id == daq
                    && !crate::htfp_chamber_feed::is_injected(&row)
                    && matches!(
                        row.data_type.as_str(),
                        "COMBUSTION_CHAMBER_PRESSURE"
                            | "COMBUSTION_CHAMBER_RANGE_STATUS"
                            | "COMBUSTION_CHAMBER_PT_INSTALLED"
                    ) =>
                {
                    // On the broadcast an over-range value is null plus the
                    // row's over_range bits: put the ±Inf marker back, which
                    // is how the chamber rule sees an over-range DAQ PT (not
                    // as an absent one).
                    let mut values = row.values.clone();
                    crate::over_range::mark(&mut values, row.over_range, row.over_range_low);
                    let value = values.first().copied().flatten();
                    let now = clock_ms();
                    let mut guard = ingest();
                    match row.data_type.as_str() {
                        "COMBUSTION_CHAMBER_PRESSURE" => {
                            crate::htfp_chamber_feed::observe_daq_row(now);
                            guard.chamber.observe_daq_pressure(now, value)
                        }
                        "COMBUSTION_CHAMBER_RANGE_STATUS" => {
                            guard.chamber.observe_daq_range_status(now, value)
                        }
                        _ => {
                            if let Some(v) = value {
                                guard.chamber.observe_daq_installed(v != 0.0);
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
        }
    }
}

/// The current stream fell silent long ago (another stream may take over).
#[cfg(test)]
pub(crate) fn silence_stream_for_test() {
    ingest().stream.last_batch_ms = None;
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *ingest() = Ingest::default();
    queue::reset_for_test(queue::MAX_QUEUED_WRITES);
    ingest_log::reset_for_test();
    auth_cache::reset_for_test();
    crate::htfp_chamber_feed::reset_for_test();
    calibration::reset_for_test();
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod raw_tests;

#[cfg(test)]
mod dropout_tests;

#[cfg(test)]
mod simulated_tests;

#[cfg(test)]
mod station_cal_tests;
