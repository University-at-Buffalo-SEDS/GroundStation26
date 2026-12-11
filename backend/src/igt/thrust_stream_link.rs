//! The thrust stream over a modelled radio (docs/integrated-ground-test.md
//! 13.4): the station's own [`Runtime`] builds every frame from a burn fed as
//! the stand's load, a modelled FC holds what arrives and reports its status
//! every 200 ms, both directions lose frames independently at `loss` with
//! 50-400 ms latency, and a radio cut drops everything after it. The result is
//! which batches the FC fills from the predicted curve (due before they
//! arrived) and whether ten in a row missed (the FC falls back to the
//! predicted curve for the rest of the flight).
//!
//! Nothing here touches a radio: the frames go to the model only. The
//! protocol test (`loss_sweep_keeps_the_stream_inside_the_playback_delay`)
//! and the Simulator's ground-test run (crate::sim_runs) both fly it.
use super::*;

/// One run over the modelled link.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LinkRun {
    /// Batches due after the predicted ignition that missed their play time
    /// (the FC fills them from the predicted curve), in order.
    pub filled: Vec<u16>,
    /// The first batch of the first ten-in-a-row miss: from there the FC flies
    /// the predicted curve for the rest of the flight.
    pub fell_back_at: Option<u16>,
    /// Batches in the stream (to the END batch).
    pub batches: u16,
    /// Frames per second over the stream.
    pub frames_per_s: f64,
    /// Station frames sent and delivered.
    pub frames_sent: usize,
    pub frames_delivered: usize,
}

impl LinkRun {
    /// Whether ten batches in a row missed.
    pub(crate) fn fell_back(&self) -> bool {
        self.fell_back_at.is_some()
    }
}

/// A batch's play time on the burn clock (s from the predicted ignition).
pub(crate) fn batch_burn_s(batch: u16) -> f64 {
    (STREAM_START_MS as f64 + f64::from(batch) * BATCH_MS as f64 - PREDICTED_IGNITION_MS as f64)
        / 1000.0
}

/// A GT_THRUST_STATUS as the FC sends it (session, state, config held,
/// predicted batches held, live batches held contiguously).
pub(super) fn status_bytes(
    session: u8,
    state: u8,
    config: bool,
    pred_next: u16,
    live_next: u16,
) -> [u8; STATUS_BYTES] {
    let mut p = [0u8; STATUS_BYTES];
    p[0] = session;
    p[1] = state | if config { 1 << 3 } else { 0 };
    p[2..4].copy_from_slice(&live_next.to_le_bytes());
    p[4..6].copy_from_slice(&live_next.to_le_bytes());
    p[6..8].copy_from_slice(&pred_next.to_le_bytes());
    p[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
    p[10..12].copy_from_slice(&1234i16.to_le_bytes());
    p[12..14].copy_from_slice(&2u16.to_le_bytes());
    p
}

/// The batch sequence numbers a GT_THRUST frame carries (kind, a, b).
pub(super) fn frame_seqs(frame: &[u8; FRAME_BYTES]) -> (u8, u16, Option<u16>) {
    let a = u16::from_le_bytes([frame[2], frame[3]]);
    let b = u16::from_le_bytes([frame[4], frame[5]]);
    (frame[0], a, (frame[0] & HAS_B != 0).then_some(b))
}

/// Feeds the stand's load at 50 Hz (kg, station clock) from Launch: the burn
/// `thrust_n(t)` (t from the predicted ignition) over `baseline_kg`.
pub(super) fn feed_load(
    rt: &Runtime,
    launch: i64,
    until_ms: i64,
    baseline_kg: f64,
    thrust_n: &dyn Fn(f64) -> f64,
) {
    for t in (0..until_ms).step_by(20) {
        let burn_t = (t - PREDICTED_IGNITION_MS as i64) as f64 / 1000.0;
        rt.observe_load(launch + t + 7, baseline_kg + thrust_n(burn_t) / G0);
    }
}

/// The whole protocol for `upload` and the stand burn `thrust_n` over a link
/// losing `loss` (0..1) of the frames each way, cut entirely from
/// `cut_after_ms` after Launch when given, the random draws from `seed`.
pub(crate) fn run(
    upload: Upload,
    thrust_n: &dyn Fn(f64) -> f64,
    loss: f64,
    cut_after_ms: Option<i64>,
    seed: u64,
) -> LinkRun {
    let mut rng = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let pred_batches = upload.pred.len() as u16;
    let rt = Runtime::default();
    let session = rt.begin(upload);
    let launch = 5_000_000;
    rt.on_launch(launch);
    feed_load(&rt, launch, 30_000, 0.0, thrust_n);
    let fc_t0 = launch + 150; // the Launch's own uplink latency
    let mut held = [None::<i64>; LIVE_MAX as usize];
    let mut uplink: Vec<(i64, [u8; FRAME_BYTES])> = Vec::new();
    let mut downlink: Vec<(i64, [u8; STATUS_BYTES])> = Vec::new();
    let (mut frames, mut delivered) = (0usize, 0usize);
    let mut t = launch;
    let end_t = launch + 30_000;
    let cut = |at: i64| cut_after_ms.is_some_and(|c| at - launch >= c);
    while t < end_t {
        for ms in (t..t + POLL_MS as i64).step_by(10) {
            uplink.retain(|(at, f)| {
                if *at > ms {
                    return true;
                }
                if !cut(*at) {
                    delivered += 1;
                    let (_, a, b) = frame_seqs(f);
                    for s in std::iter::once(a).chain(b) {
                        if let Some(slot) = held.get_mut(s as usize) {
                            slot.get_or_insert(ms);
                        }
                    }
                }
                false
            });
            downlink.retain(|(at, s)| {
                if *at > ms {
                    return true;
                }
                if !cut(*at) {
                    rt.observe_status(s, ms);
                }
                false
            });
        }
        // the FC's status every 200 ms
        if (t - launch) % 200 == 0 {
            let next = held.iter().position(|h| h.is_none()).unwrap_or(held.len()) as u16;
            let high = held
                .iter()
                .rposition(|h| h.is_some())
                .map_or(0, |i| i as u16 + 1);
            if rand() >= loss {
                let mut s = status_bytes(session, 3, true, pred_batches, next);
                s[4..6].copy_from_slice(&high.to_le_bytes());
                downlink.push((t + 50 + (rand() * 350.0) as i64, s));
            }
        }
        for f in rt.frames(t) {
            frames += 1;
            if rand() >= loss {
                uplink.push((t + 50 + (rand() * 350.0) as i64, f));
            }
        }
        t += POLL_MS as i64;
    }
    let end = rt
        .inner
        .lock()
        .unwrap()
        .live
        .as_ref()
        .and_then(|l| l.end)
        .unwrap_or(LIVE_MAX - 1);
    let missed: Vec<bool> = (0..=end)
        .map(|b| {
            let play = fc_t0 + DELAY_MS as i64 + STREAM_START_MS as i64 + b as i64 * BATCH_MS;
            let due_after_ignition =
                STREAM_START_MS as i64 + (b as i64 + 1) * BATCH_MS > PREDICTED_IGNITION_MS as i64;
            due_after_ignition && held[b as usize].is_none_or(|at| at > play)
        })
        .collect();
    let fell_back_at = missed
        .windows(10)
        .position(|w| w.iter().all(|m| *m))
        .map(|i| i as u16);
    let stream_s = (end as f64 + 1.0) * BATCH_MS as f64 / 1000.0 + 2.0;
    LinkRun {
        filled: missed
            .iter()
            .enumerate()
            .filter(|(_, m)| **m)
            .map(|(b, _)| b as u16)
            .collect(),
        fell_back_at,
        batches: end + 1,
        frames_per_s: frames as f64 / stream_s,
        frames_sent: frames,
        frames_delivered: delivered,
    }
}
