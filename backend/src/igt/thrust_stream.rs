//! Integrated ground test, thrust source (docs/integrated-ground-test.md
//! section 13).
//!
//! The FC flies a point-mass flight driven by the stand's measured thrust
//! (FlightComputer26 `Core/Src/ground_test_thrust.c`). This module is the
//! station side of the radio link that feeds it:
//!
//! - the pre-fire upload: the vehicle (masses, drag and canopy areas, the
//!   stream timeline) and the predicted thrust curve, resent until the FC's
//!   `GT_THRUST_STATUS` shows all of it;
//! - the live stream during the burn: the DAQ load (KG1000 with the KG50
//!   unloading, `thrust_load`), binned at 50 Hz on the station's receive
//!   clock from the FC Launch, int16 newtons in 200 ms batches. Each
//!   `GT_THRUST` frame carries the newest batch and the one before it (or a
//!   batch the FC still lacks: its status reports the last contiguous batch),
//!   one frame per 200 ms radio turn plus at most one resend frame every other
//!   turn. `GT_THRUST` has schema priority 0, the lowest lane: Abort and every
//!   command go first;
//! - the operator's view (`thrust_stream` in `GET /api/igt` / `IgtStatus`),
//!   generic rows the client shows as given.
//!
//! The FC plays the stream 1 s behind its own Launch, so radio jitter and
//! resends are absorbed; a batch still missing when it is due is filled from
//! the predicted curve, and ten in a row (the stream stopped) switch the FC
//! to the predicted curve for the rest of the flight.
use serde::Serialize;
use std::sync::Mutex;

/// The station's message (journal, notification, recording) when the FC
/// switches to the predicted curve; the flight-phase documents mark it
/// (crate::flight_phases, kind `fallback`).
pub(crate) const FALLBACK_MESSAGE: &str = "Thrust stream fallback";

/// Records the switch to the predicted curve: the journal, the operator's
/// notification and the recording's message log (with the live flight log).
pub(crate) fn note_fallback(state: &crate::state::AppState, now_ms: i64) {
    let text = format!(
        "{FALLBACK_MESSAGE}: the FC is flying the predicted thrust curve for the rest of the flight (ten live batches in a row missed)"
    );
    log::warn!("{text}");
    crate::flight_review::note(
        now_ms,
        crate::flight_review::LiveEntry::Message(text.clone()),
    );
    state.add_notification(text.clone());
    crate::web::persist_message_db_only(state, text);
}

pub(crate) const FRAME_BYTES: usize = 46;
pub(crate) const STATUS_BYTES: usize = 14;
pub(crate) const BATCH: usize = 10;
pub(crate) const SAMPLE_MS: i64 = 20;
pub(crate) const BATCH_MS: i64 = BATCH as i64 * SAMPLE_MS;
/// The FC's tables: 25.6 s of live stream, 12.8 s of predicted curve.
pub(crate) const LIVE_MAX: u16 = 128;
pub(crate) const PRED_MAX: usize = 64;
/// The FC plays the stream this far behind its Launch. Measured in the
/// firmware simulator's radio path (RFD900x, RF board, CAN FD; 1.0 s delay):
/// a batch reached the FC up to about 0.6 s later than the 0.8 s a 1.0 s
/// delay leaves it, at every loss rate, so 1.0 s filled 2-3 batches even
/// without loss. 2.0 s adds 1.0 s, room for that and one more resend
/// (400 ms) at 10-30 % loss, and equals the pre-ignition lead: the FC plays
/// the stream's start at the predicted ignition, so the whole quiet pad is
/// queued before the motor lights (docs/integrated-ground-test.md 13.3).
pub(crate) const DELAY_MS: u16 = 2_000;
/// VB opens the pilot at Launch + 10 s; the motor lights about 0.1 s later.
pub(crate) const PREDICTED_IGNITION_MS: u32 = 10_100;
/// The stream starts this long before the predicted ignition: a quiet pad
/// for the redundancy and resends to settle (the FC plays a missing batch
/// before the predicted ignition as zero thrust, without falling back).
pub(crate) const PRE_IGNITION_MS: u32 = 2_000;
pub(crate) const STREAM_START_MS: u32 = PREDICTED_IGNITION_MS - PRE_IGNITION_MS;
/// The load baseline (median) from Launch + 5 s to the stream start.
const BASELINE_FROM_MS: i64 = 5_000;
/// A batch is built this long after its last sample's slot ends.
const COMPLETE_MARGIN_MS: i64 = 40;
/// A batch the FC lacks is sent again at most this often (its status comes
/// back a radio round later).
const RESEND_AFTER_MS: i64 = 400;
/// A batch counts as due this long after its play time at the FC (whose
/// Launch, the playback's T0, comes a little after the station's).
const DUE_MARGIN_MS: i64 = 50;
/// Loss seen within this long (a gap in the FC's batches, or a resend)
/// sends the third copies.
const LOSSY_HOLD_MS: i64 = 3_000;
/// Burnout: below the ignition threshold this long after ignition.
const BURNOUT_HOLD_MS: i64 = 1_000;
/// No ignition this long after the predicted one ends the stream.
const NO_IGNITION_END_MS: i64 = 10_000;
/// Ignition: 5 % of the predicted peak, at least 50 N.
const IGNITION_FRACTION: f64 = 0.05;
const MIN_IGNITION_N: f64 = 50.0;
/// An FC status older than this stops the upload and reads "no status".
const STATUS_FRESH_MS: i64 = 3_000;
/// After Launch the live stream goes on this long on the FC's last status
/// (Ready, Live or Fallback): its status crosses the same lossy radio, and
/// at 50 % loss a 3-5 s gap in it is common. Stopping there lost the
/// ignition batches in the firmware simulator; the FC ignores frames once
/// its ground test is off, so carrying on costs only radio time.
const LIVE_HOLD_MS: i64 = 15_000;
pub(crate) const TICK_MS: u64 = 200;
/// The service looks this often, so a batch leaves as soon as it is built
/// (the radio still carries at most one new batch per 200 ms turn).
pub(crate) const POLL_MS: u64 = 50;
const G0: f64 = 9.80665;

const KIND_LIVE: u8 = 0;
const KIND_PRED: u8 = 1;
const KIND_CONFIG: u8 = 2;
const END_A: u8 = 1 << 2;
const HAS_B: u8 = 1 << 3;
const END_B: u8 = 1 << 4;

/// GT_THRUST_STATUS byte 1 bits 0..2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FcState {
    Off,
    Loading,
    Ready,
    Live,
    Fallback,
    Ended,
    Dropped,
    Stopped,
}

impl FcState {
    fn from_wire(v: u8) -> Self {
        match v & 7 {
            1 => FcState::Loading,
            2 => FcState::Ready,
            3 => FcState::Live,
            4 => FcState::Fallback,
            5 => FcState::Ended,
            6 => FcState::Dropped,
            7 => FcState::Stopped,
            _ => FcState::Off,
        }
    }
}

/// One decoded GT_THRUST_STATUS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FcStatus {
    pub session: u8,
    pub state: FcState,
    pub config: bool,
    pub pred: bool,
    pub ignited: bool,
    /// Contiguous live batches the FC holds from batch 0.
    pub live_next: u16,
    pub live_high: u16,
    pub pred_next: u16,
    pub play_seq: Option<u16>,
    pub thrust_n: i16,
    /// Live batches the FC filled from the predicted curve (missing when due).
    pub patched: u16,
}

pub(crate) fn decode_status(p: &[u8]) -> Option<FcStatus> {
    if p.len() != STATUS_BYTES {
        return None;
    }
    let u16_at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
    Some(FcStatus {
        session: p[0],
        state: FcState::from_wire(p[1]),
        config: p[1] & (1 << 3) != 0,
        pred: p[1] & (1 << 4) != 0,
        ignited: p[1] & (1 << 5) != 0,
        live_next: u16_at(2),
        live_high: u16_at(4),
        pred_next: u16_at(6),
        play_seq: Some(u16_at(8)).filter(|s| *s != u16::MAX),
        thrust_n: i16::from_le_bytes([p[10], p[11]]),
        patched: u16_at(12),
    })
}

/// The vehicle the FC integrates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Vehicle {
    /// Mass after burnout (kg), motor hardware included.
    pub dry_kg: f64,
    pub prop_kg: f64,
    /// Body Cd x reference area (m^2).
    pub cda_m2: f64,
    pub drogue_cda_m2: f64,
    pub main_cda_m2: f64,
}

/// What is uploaded before the fire.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Upload {
    pub session: u8,
    pub vehicle: Vehicle,
    /// int16 N at 20 ms from the motor's start, in batches.
    pub pred: Vec<[i16; BATCH]>,
    pub peak_n: f64,
    /// Where the curve and vehicle came from (operator text).
    pub source: String,
    cursor: usize,
}

impl Upload {
    /// `curve(t_s)` is the predicted thrust (N) `burn_s` long.
    pub(crate) fn new(
        session: u8,
        vehicle: Vehicle,
        burn_s: f64,
        curve: impl Fn(f64) -> f64,
        source: &str,
    ) -> Result<Self, String> {
        let samples = ((burn_s * 1000.0) / SAMPLE_MS as f64).ceil() as usize + 1;
        let batches = samples.div_ceil(BATCH).clamp(1, PRED_MAX);
        let mut pred = vec![[0i16; BATCH]; batches];
        let mut peak = 0.0f64;
        for (b, batch) in pred.iter_mut().enumerate() {
            for (i, slot) in batch.iter_mut().enumerate() {
                let f = curve(((b * BATCH + i) as i64 * SAMPLE_MS) as f64 / 1000.0);
                let f = if f.is_finite() { f.max(0.0) } else { 0.0 };
                peak = peak.max(f);
                *slot = f.round().min(i16::MAX as f64) as i16;
            }
        }
        if peak <= 0.0 {
            return Err("The predicted thrust curve is empty.".into());
        }
        let v = vehicle;
        let ok = v.dry_kg > 1.0
            && v.dry_kg < 1000.0
            && (0.0..200.0).contains(&v.prop_kg)
            && v.cda_m2 > 0.0
            && v.cda_m2 < 2.0
            && (0.0..200.0).contains(&v.drogue_cda_m2)
            && (0.0..500.0).contains(&v.main_cda_m2);
        if !ok {
            return Err(format!(
                "The vehicle for the thrust flight is out of range: {v:?}."
            ));
        }
        Ok(Self {
            session,
            vehicle,
            pred,
            peak_n: peak,
            source: source.into(),
            cursor: 0,
        })
    }

    pub(crate) fn config_frame(&self) -> [u8; FRAME_BYTES] {
        let mut p = [0u8; FRAME_BYTES];
        p[0] = KIND_CONFIG;
        p[1] = self.session;
        p[2..4].copy_from_slice(&(self.pred.len() as u16).to_le_bytes());
        p[4..6].copy_from_slice(&DELAY_MS.to_le_bytes());
        p[8..12].copy_from_slice(&STREAM_START_MS.to_le_bytes());
        p[12..16].copy_from_slice(&PREDICTED_IGNITION_MS.to_le_bytes());
        let v = &self.vehicle;
        for (i, x) in [
            v.dry_kg,
            v.prop_kg,
            v.cda_m2,
            v.drogue_cda_m2,
            v.main_cda_m2,
            1.0,
        ]
        .iter()
        .enumerate()
        {
            p[16 + 4 * i..20 + 4 * i].copy_from_slice(&(*x as f32).to_le_bytes());
        }
        p
    }

    fn ignition_threshold_n(&self) -> f64 {
        (self.peak_n * IGNITION_FRACTION).max(MIN_IGNITION_N)
    }
}

/// A frame of two batches; `b` may be absent.
pub(crate) fn batch_frame(
    kind: u8,
    session: u8,
    a: (u16, &[i16; BATCH], bool),
    b: Option<(u16, &[i16; BATCH], bool)>,
) -> [u8; FRAME_BYTES] {
    let mut p = [0u8; FRAME_BYTES];
    p[0] = kind | if a.2 { END_A } else { 0 };
    p[1] = session;
    p[2..4].copy_from_slice(&a.0.to_le_bytes());
    p[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    for (i, v) in a.1.iter().enumerate() {
        p[6 + 2 * i..8 + 2 * i].copy_from_slice(&v.to_le_bytes());
    }
    if let Some((seq, data, end)) = b {
        p[0] |= HAS_B | if end { END_B } else { 0 };
        p[4..6].copy_from_slice(&seq.to_le_bytes());
        for (i, v) in data.iter().enumerate() {
            p[26 + 2 * i..28 + 2 * i].copy_from_slice(&v.to_le_bytes());
        }
    }
    p
}

/// The live stream after the station's FC Launch.
#[derive(Debug)]
struct Live {
    launch_ms: i64,
    /// Stream slots (20 ms from the stream start): sum of kg and count.
    bins: Vec<(f64, u32)>,
    baseline_samples: Vec<f64>,
    baseline_kg: Option<f64>,
    built: Vec<[i16; BATCH]>,
    sent_at: Vec<Option<i64>>,
    last_kg: f64,
    ignited_ms: Option<i64>,
    below_since: Option<i64>,
    end: Option<u16>,
    /// First batch never sent as the newest.
    next_new: u16,
}

impl Live {
    fn new(launch_ms: i64) -> Self {
        let slots = LIVE_MAX as usize * BATCH;
        Self {
            launch_ms,
            bins: vec![(0.0, 0); slots],
            baseline_samples: Vec::new(),
            baseline_kg: None,
            built: Vec::new(),
            sent_at: Vec::new(),
            last_kg: 0.0,
            ignited_ms: None,
            below_since: None,
            end: None,
            next_new: 0,
        }
    }
    fn stream_start_ms(&self) -> i64 {
        self.launch_ms + STREAM_START_MS as i64
    }
    fn observe(&mut self, ts_ms: i64, kg: f64) {
        let start = self.stream_start_ms();
        if ts_ms >= self.launch_ms + BASELINE_FROM_MS && ts_ms < start {
            self.baseline_samples.push(kg);
        } else if ts_ms >= start {
            let slot = ((ts_ms - start) / SAMPLE_MS) as usize;
            if let Some(bin) = self.bins.get_mut(slot) {
                bin.0 += kg;
                bin.1 += 1;
            }
        }
    }
    fn baseline(&mut self) -> f64 {
        if self.baseline_kg.is_none() {
            let mut xs = std::mem::take(&mut self.baseline_samples);
            xs.retain(|x| x.is_finite());
            xs.sort_by(f64::total_cmp);
            // a sane tare only: a load far from zero is not the empty stand
            let median = xs.get(xs.len() / 2).copied().filter(|m| m.abs() < 50.0);
            self.baseline_kg = Some(median.unwrap_or(0.0));
        }
        self.baseline_kg.unwrap_or(0.0)
    }
    /// Build every batch complete at `now`; returns how many exist.
    fn build(&mut self, now: i64, threshold_n: f64) -> u16 {
        let start = self.stream_start_ms();
        while self.end.is_none() && (self.built.len() as u16) < LIVE_MAX {
            let b = self.built.len();
            let batch_end = start + (b as i64 + 1) * BATCH_MS;
            if now < batch_end + COMPLETE_MARGIN_MS {
                break;
            }
            let base = self.baseline();
            let mut batch = [0i16; BATCH];
            for (i, slot) in batch.iter_mut().enumerate() {
                let s = b * BATCH + i;
                let (sum, n) = self.bins[s];
                if n > 0 {
                    self.last_kg = sum / n as f64;
                }
                let newtons = ((self.last_kg - base) * G0).max(0.0);
                *slot = newtons.round().min(i16::MAX as f64) as i16;
                let t = start + s as i64 * SAMPLE_MS;
                let above = newtons > threshold_n;
                match (self.ignited_ms, above) {
                    (None, true) => self.ignited_ms = Some(t),
                    (Some(_), false) => {
                        let since = *self.below_since.get_or_insert(t);
                        if t - since >= BURNOUT_HOLD_MS {
                            self.end = Some(b as u16);
                        }
                    }
                    (Some(_), true) => self.below_since = None,
                    (None, false) => {
                        if t - self.launch_ms >= PREDICTED_IGNITION_MS as i64 + NO_IGNITION_END_MS {
                            self.end = Some(b as u16);
                        }
                    }
                }
            }
            self.built.push(batch);
            self.sent_at.push(None);
            if b as u16 == LIVE_MAX - 1 {
                self.end = Some(b as u16);
            }
        }
        self.built.len() as u16
    }
}

#[derive(Default, Debug)]
struct Inner {
    session: u8,
    fc: Option<(FcStatus, i64)>,
    upload: Option<Upload>,
    live: Option<Live>,
    frames: u64,
    resends: u64,
    extra_turn: bool,
    /// The last upload frames and the last frame beyond the newest batch's.
    last_upload_ms: Option<i64>,
    last_extra_ms: Option<i64>,
    /// When the FC's status last showed a gap (a batch missing below the
    /// highest it holds).
    gap_seen_ms: Option<i64>,
}

/// The station side of the thrust source (held by `igt::Tracker`).
#[derive(Default)]
pub(crate) struct Runtime {
    inner: Mutex<Inner>,
}

/// Operator view: `thrust_stream` in `GET /api/igt` and `IgtStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct View {
    /// "loading" | "ready" | "live" | "fallback" | "ended" | "dropped" |
    /// "stopped" | "no_status".
    pub state: &'static str,
    pub state_label: &'static str,
    /// "ok" | "info" | "warning".
    pub level: &'static str,
    pub session: u8,
    /// The last contiguous live batch the FC holds (null before batch 0).
    pub fc_acked_seq: Option<u16>,
    pub batches_built: u16,
    pub predicted_batches: u16,
    pub predicted_acked: u16,
    pub frames_sent: u64,
    pub resends: u64,
    /// Batches sent again per batch built, percent.
    pub resend_percent: Option<u16>,
    pub thrust_n: Option<i16>,
    /// Live batches the FC filled from the predicted curve.
    pub fc_patched_batches: u16,
    pub curve_source: String,
    /// What the client shows, in order.
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    pub label: &'static str,
    pub value: String,
    pub level: &'static str,
}

fn state_text(s: FcState) -> (&'static str, &'static str, &'static str) {
    match s {
        FcState::Off => ("off", "Off", "info"),
        FcState::Loading => ("loading", "Uploading vehicle and predicted curve", "info"),
        FcState::Ready => ("ready", "Ready: waiting for the burn", "ok"),
        FcState::Live => ("live", "Live: measured thrust", "ok"),
        FcState::Fallback => ("fallback", "Fallback: predicted curve", "warning"),
        FcState::Ended => ("ended", "Stream ended", "ok"),
        FcState::Dropped => (
            "dropped",
            "Stopped: real motion (real sensors, pyros live)",
            "warning",
        ),
        FcState::Stopped => ("stopped", "Stopped", "info"),
    }
}

impl Runtime {
    /// IgtThrust confirmed: a new session with this upload. Returns the
    /// session number.
    pub(crate) fn begin(&self, mut upload: Upload) -> u8 {
        let mut inner = self.inner.lock().unwrap();
        inner.session = inner.session.wrapping_add(1).max(1);
        upload.session = inner.session;
        inner.upload = Some(upload);
        inner.live = None;
        inner.frames = 0;
        inner.resends = 0;
        inner.gap_seen_ms = None;
        inner.session
    }

    pub(crate) fn next_session(&self) -> u8 {
        self.inner.lock().unwrap().session.wrapping_add(1).max(1)
    }

    /// [`Self::observe_status`], true when this status moves the FC into
    /// Fallback (the predicted curve for the rest of the flight).
    pub(crate) fn observe_status_entered_fallback(&self, payload: &[u8], now_ms: i64) -> bool {
        let state = |rt: &Self| rt.inner.lock().unwrap().fc.map(|(s, _)| s.state);
        let before = state(self);
        self.observe_status(payload, now_ms)
            && before != Some(FcState::Fallback)
            && state(self) == Some(FcState::Fallback)
    }

    /// The FC's GT_THRUST_STATUS.
    pub(crate) fn observe_status(&self, payload: &[u8], now_ms: i64) -> bool {
        let Some(status) = decode_status(payload) else {
            return false;
        };
        let mut inner = self.inner.lock().unwrap();
        if status.live_high > status.live_next {
            inner.gap_seen_ms = Some(now_ms);
        }
        inner.fc = Some((status, now_ms));
        true
    }

    /// The station sent Launch to the FC (integrated ground test).
    pub(crate) fn on_launch(&self, now_ms: i64) {
        let mut inner = self.inner.lock().unwrap();
        if inner.upload.is_some() {
            inner.live = Some(Live::new(now_ms));
        }
    }

    /// One DAQ load sample (kg, KG1000 with the KG50 unloading) at the
    /// station's receive time.
    pub(crate) fn observe_load(&self, ts_ms: i64, kg: f64) {
        if !kg.is_finite() {
            return;
        }
        if let Some(live) = self.inner.lock().unwrap().live.as_mut() {
            live.observe(ts_ms, kg);
        }
    }

    fn fresh(inner: &Inner, now_ms: i64) -> Option<FcStatus> {
        inner
            .fc
            .filter(|(_, at)| now_ms - at <= STATUS_FRESH_MS)
            .map(|(s, _)| s)
    }

    /// The status the stream follows: a fresh one, or after Launch the last
    /// Ready/Live/Fallback status for [`LIVE_HOLD_MS`].
    fn followed(inner: &Inner, now_ms: i64) -> Option<(FcStatus, bool)> {
        if let Some(fc) = Self::fresh(inner, now_ms) {
            return Some((fc, false));
        }
        inner
            .fc
            .filter(|(s, at)| {
                inner.live.is_some()
                    && now_ms - at <= LIVE_HOLD_MS
                    && matches!(s.state, FcState::Ready | FcState::Live | FcState::Fallback)
            })
            .map(|(s, _)| (s, true))
    }

    /// The frames to queue now (called every [`POLL_MS`]).
    pub(crate) fn frames(&self, now_ms: i64) -> Vec<[u8; FRAME_BYTES]> {
        let mut inner = self.inner.lock().unwrap();
        let Some((fc, stale)) = Self::followed(&inner, now_ms) else {
            return Vec::new();
        };
        let session = inner.session;
        let mut out = Vec::new();
        match fc.state {
            FcState::Loading => {
                if inner
                    .last_upload_ms
                    .is_some_and(|t| now_ms - t < TICK_MS as i64)
                {
                    return out;
                }
                inner.last_upload_ms = Some(now_ms);
                let Some(upload) = inner.upload.as_mut() else {
                    return out;
                };
                if !fc.config || fc.session != upload.session {
                    out.push(upload.config_frame());
                } else {
                    let n = upload.pred.len();
                    let from = fc.pred_next as usize;
                    for _ in 0..2 {
                        if upload.cursor < from || upload.cursor >= n {
                            upload.cursor = from;
                        }
                        if from >= n {
                            break;
                        }
                        let a = upload.cursor;
                        let b = (a + 1 < n).then_some(a + 1);
                        out.push(batch_frame(
                            KIND_PRED,
                            upload.session,
                            (a as u16, &upload.pred[a], false),
                            b.map(|b| (b as u16, &upload.pred[b], false)),
                        ));
                        upload.cursor = a + 2;
                    }
                }
            }
            FcState::Ready | FcState::Live | FcState::Fallback | FcState::Ended
                if fc.session == session =>
            {
                let threshold = match inner.upload.as_ref() {
                    Some(u) => u.ignition_threshold_n(),
                    None => return out,
                };
                // a stale status is lost frames too: send the third copies
                let lossy = stale
                    || inner.resends > 0
                    || inner
                        .gap_seen_ms
                        .is_some_and(|t| now_ms - t < LOSSY_HOLD_MS);
                let Inner {
                    live,
                    frames,
                    resends,
                    extra_turn,
                    last_extra_ms,
                    ..
                } = &mut *inner;
                let Some(live) = live.as_mut() else {
                    return out;
                };
                let turn = Turn {
                    extra_turn,
                    last_extra_ms,
                    lossy,
                };
                out = live_frames(live, &fc, session, now_ms, threshold, turn, resends);
                *frames += out.len() as u64;
                return out;
            }
            _ => {}
        }
        inner.frames += out.len() as u64;
        out
    }

    pub(crate) fn view(&self, now_ms: i64) -> Option<View> {
        self.view_with_fc_mode(now_ms, false)
    }
    /// `fc_off`: the FC's own ground-test report says its mode is Off (IgtExit,
    /// Stop, Abort or a reset): the thrust source is stopped with it. A stale
    /// stream status then reads "stopped", not "no recent FC stream status":
    /// after an Abort mid-stream at 30-50 % radio loss the FC's last three
    /// stream statuses were all lost in 4 of 4 sim runs while its mode Off
    /// report arrived.
    pub(crate) fn view_with_fc_mode(&self, now_ms: i64, fc_off: bool) -> Option<View> {
        let inner = self.inner.lock().unwrap();
        let (fc, at) = inner.fc?;
        let stale = now_ms - at > STATUS_FRESH_MS;
        let (state, label, level) = if stale && fc_off {
            ("stopped", "Stopped: the FC ground test is off", "info")
        } else if stale {
            ("no_status", "No recent FC stream status", "warning")
        } else {
            state_text(fc.state)
        };
        if fc.state == FcState::Off && !stale {
            return None;
        }
        let built = inner.live.as_ref().map_or(0, |l| l.built.len() as u16);
        let pred_total = inner.upload.as_ref().map_or(0, |u| u.pred.len() as u16);
        let acked = fc.live_next.checked_sub(1);
        let resend_percent = (built > 0).then(|| (inner.resends * 100 / built as u64) as u16);
        let curve_source = inner
            .upload
            .as_ref()
            .map(|u| u.source.clone())
            .unwrap_or_default();
        let mut rows = vec![
            Row {
                label: "Thrust stream",
                value: label.into(),
                level,
            },
            Row {
                label: "Predicted curve on the FC",
                value: format!("{} of {pred_total} batches", fc.pred_next),
                level: if pred_total > 0 && fc.pred_next >= pred_total {
                    "ok"
                } else {
                    "info"
                },
            },
            Row {
                label: "FC acked batch",
                value: match acked {
                    Some(seq) => format!("{seq} (of {built} sent)"),
                    None => format!("none (of {built} sent)"),
                },
                level: "info",
            },
            Row {
                label: "Frames sent / resends",
                value: format!("{} / {}", inner.frames, inner.resends),
                level: if resend_percent.is_some_and(|p| p >= 30) {
                    "warning"
                } else {
                    "info"
                },
            },
        ];
        if fc.patched > 0 {
            rows.push(Row {
                label: "Batches filled from prediction",
                value: format!("{} (missing when due)", fc.patched),
                level: "warning",
            });
        }
        if let Some(p) = resend_percent {
            rows.push(Row {
                label: "Batches resent",
                value: format!("{p} %"),
                level: "info",
            });
        }
        if matches!(fc.state, FcState::Live | FcState::Fallback | FcState::Ended) {
            rows.push(Row {
                label: "FC thrust in use",
                value: format!("{} N", fc.thrust_n),
                level: "info",
            });
        }
        if !curve_source.is_empty() {
            rows.push(Row {
                label: "Curve and vehicle",
                value: curve_source.clone(),
                level: "info",
            });
        }
        Some(View {
            state,
            state_label: label,
            level,
            session: fc.session,
            fc_acked_seq: acked,
            batches_built: built,
            predicted_batches: pred_total,
            predicted_acked: fc.pred_next,
            frames_sent: inner.frames,
            resends: inner.resends,
            resend_percent,
            thrust_n: matches!(fc.state, FcState::Live | FcState::Fallback | FcState::Ended)
                .then_some(fc.thrust_n),
            fc_patched_batches: fc.patched,
            curve_source,
            rows,
        })
    }

    /// The FC holds the thrust source armed for this station's session.
    pub(crate) fn fc_selected(&self, now_ms: i64) -> bool {
        let inner = self.inner.lock().unwrap();
        Self::fresh(&inner, now_ms)
            .is_some_and(|s| !matches!(s.state, FcState::Off | FcState::Stopped | FcState::Dropped))
    }
}

/// The extra-frame budget of [`live_frames`].
struct Turn<'a> {
    /// Toggled with every new batch: an extra frame rides every other one.
    extra_turn: &'a mut bool,
    last_extra_ms: &'a mut Option<i64>,
    /// Loss seen lately: the extra frame carries a third copy.
    lossy: bool,
}

/// The live frames now: a new batch as soon as it is built, with the one
/// before it or with the oldest batch the FC lacks that is not yet due. With
/// every other new batch one more frame: batches the FC lacks, else, once
/// loss has been seen, a third copy (the newest and the one two before it);
/// with no new batch (after the end) batches the FC lacks at most every
/// 400 ms. A batch already due at the FC is never resent: it would come too
/// late and only take the slot of a useful copy
/// (docs/integrated-ground-test.md 13.3).
fn live_frames(
    live: &mut Live,
    fc: &FcStatus,
    session: u8,
    now: i64,
    threshold_n: f64,
    turn: Turn,
    resends: &mut u64,
) -> Vec<[u8; FRAME_BYTES]> {
    let built = live.build(now, threshold_n);
    let end = live.end;
    let mut out = Vec::new();
    if end.is_some_and(|e| fc.live_next > e) {
        return out; // the FC holds the whole stream
    }
    // When batch b plays at the FC (its Launch a little after ours).
    let start = live.stream_start_ms();
    let due = |b: u16| now > start + DELAY_MS as i64 + b as i64 * BATCH_MS + DUE_MARGIN_MS;
    // Batches the FC lacks that are due a resend and still useful, oldest
    // first. The newest batch goes again as the next frame's second copy;
    // the END batch has no next frame, so it is resent like the others.
    let upto = if end.is_some() {
        built
    } else {
        built.saturating_sub(1)
    };
    let mut lacking: Vec<u16> = (fc.live_next..upto.max(fc.live_next))
        .filter(|&b| {
            b < live.next_new
                && !due(b)
                && live.sent_at[b as usize].is_none_or(|t| now - t >= RESEND_AFTER_MS)
        })
        .collect();
    let item = |live: &Live, b: u16| (b, live.built[b as usize], end == Some(b));
    let send = |live: &mut Live, a: u16, b: Option<u16>, out: &mut Vec<[u8; FRAME_BYTES]>| {
        let (sa, da, ea) = item(live, a);
        let second = b.map(|b| item(live, b));
        out.push(batch_frame(
            KIND_LIVE,
            session,
            (sa, &da, ea),
            second.as_ref().map(|(s, d, e)| (*s, d, *e)),
        ));
        for x in std::iter::once(a).chain(b) {
            live.sent_at[x as usize] = Some(now);
        }
    };
    let mut newest = None;
    if built > live.next_new {
        let n = built - 1;
        newest = Some(n);
        live.next_new = built;
        let second = if let Some(&b) = lacking.first().filter(|&&b| b + 1 < n) {
            lacking.remove(0);
            *resends += 1;
            Some(b)
        } else {
            lacking.retain(|&b| b + 1 != n);
            n.checked_sub(1)
        };
        send(live, n, second, &mut out);
        *turn.extra_turn = !*turn.extra_turn;
        if !*turn.extra_turn {
            return out;
        }
    } else if turn
        .last_extra_ms
        .is_some_and(|t| now - t < 2 * TICK_MS as i64)
        || lacking.is_empty()
    {
        return out;
    }
    *turn.last_extra_ms = Some(now);
    if !lacking.is_empty() {
        // One frame of batches the FC lacks.
        let a = lacking.remove(0);
        let b = (!lacking.is_empty()).then(|| lacking.remove(0));
        *resends += 1 + u64::from(b.is_some());
        send(live, a, b, &mut out);
    } else if let Some(n) = newest.filter(|n| turn.lossy && *n >= 2) {
        // A third copy while the radio loses frames.
        send(live, n, Some(n - 2), &mut out);
    }
    out
}

/// The upload for IgtThrust: the live prediction's motor and vehicle when
/// the station has one, else the reference vehicle with its motor.
pub(crate) fn upload_from_prediction(session: u8, site_alt_m: f64) -> Result<Upload, String> {
    use crate::apogee_planner::flight::{self as flight, Config, Motor};
    let (motor, cfg, source) = match crate::motor_prediction::thrust_upload_basis() {
        Some((motor, cfg)) => (motor, cfg, "live prediction".to_owned()),
        None => {
            let cfg = Config::reference();
            (
                Motor::from_config(&cfg.motor, flight::THRUST_CSV),
                cfg,
                match crate::motor_prediction::unavailable_reason() {
                    Some(why) => format!(
                        "reference vehicle and the measured 2026-11-16 thrust curve, no live prediction. {why}"
                    ),
                    None => "reference vehicle and motor (no live prediction yet)".to_owned(),
                },
            )
        }
    };
    upload_for(session, &cfg, &motor, site_alt_m, &source)
}

/// The upload for a vehicle and motor: masses, drag and canopy areas (at
/// the site's air density) and the motor's curve.
pub(crate) fn upload_for(
    session: u8,
    cfg: &crate::apogee_planner::flight::Config,
    motor: &crate::apogee_planner::flight::Motor,
    site_alt_m: f64,
    source: &str,
) -> Result<Upload, String> {
    use crate::apogee_planner::flight;
    let rho = 1.225 * (1.0 - 2.25577e-5 * site_alt_m.clamp(-500.0, 5000.0)).powf(4.2559);
    let (area, length) = flight::reference_area_length(&cfg);
    // a representative subsonic point: 100 m/s
    let re = 100.0 * length / 1.5e-5;
    let cd = flight::drag_coefficient(&cfg, 0.3, re);
    let weight = cfg.vehicle.dry_mass_kg * G0;
    let canopy = |v: f64| {
        if v > 0.5 {
            2.0 * weight / (rho * v * v)
        } else {
            0.0
        }
    };
    let drogue = canopy(cfg.recovery.drogue_descent_mps);
    // the main's rate is with the drogue still attached
    let main = (canopy(cfg.recovery.main_descent_mps) - drogue).max(0.0);
    let vehicle = Vehicle {
        dry_kg: cfg.vehicle.dry_mass_kg,
        prop_kg: motor.prop_kg,
        cda_m2: cd * area,
        drogue_cda_m2: drogue,
        main_cda_m2: main,
    };
    Upload::new(
        session,
        vehicle,
        motor.burn_s(),
        |t| motor.thrust(t),
        source,
    )
}

/// Every 50 ms in the integrated ground test: queue the GT_THRUST frames due
/// (a new batch as soon as it is built; schema priority 0: behind Abort and
/// every command) and republish the IGT status when the stream's view changed (at
/// most once a second for counters alone).
pub async fn service(
    state: std::sync::Arc<crate::state::AppState>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let mut last_state = "";
    let mut last_publish = 0i64;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(POLL_MS)) => {}
            _ = shutdown.recv() => return,
        }
        if !crate::runtime_mode::is_igt() || crate::rrls::is_rrls() {
            continue;
        }
        let Some(router) = state.topology_router.get() else {
            continue;
        };
        let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
        let rt = &state.igt.thrust_stream;
        for frame in rt.frames(now) {
            let packet = sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("GT_THRUST"),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                // the station controller's identity and network-time stamp:
                // the FC admits GT_THRUST like LAUNCH_SITE
                &router.sender(),
                crate::system_clock::control_packet_timestamp_ms(router),
                std::sync::Arc::from(frame),
            );
            if let Err(error) = packet.and_then(|p| router.tx_queue(p)) {
                log::warn!("GT_THRUST not queued: {error:?}");
            }
        }
        let view_state = rt.view(now).map_or("", |v| v.state);
        if view_state != last_state || now - last_publish >= 1_000 {
            last_state = view_state;
            last_publish = now;
            // the websocket follows the watch; the GS_IGT recording row is
            // for FC mode changes, not stream counters
            let _ = state.igt.publish();
        }
    }
}

#[path = "thrust_stream_link.rs"]
pub(crate) mod link;

#[cfg(test)]
#[path = "thrust_stream_tests.rs"]
mod tests;
