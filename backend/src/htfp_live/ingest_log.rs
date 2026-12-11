//! What the HTFP ingest saw, for diagnosing gaps from either side: the last
//! batch outcomes (heartbeats and refusals included), refusals per reason,
//! and the stream's silences (> `SILENCE_MS` without any request) with the
//! backfill that arrived for them. Logging is rate-limited: per-batch lines
//! and a per-minute summary at debug, refusals at warn, a silence at warn
//! and its end at info.
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

/// Batch outcomes kept for `GET /api/ingest/live/HTFP/status`.
pub const RECENT_BATCHES: usize = 50;
/// A live stream that sends nothing for longer than this is silent.
pub const SILENCE_MS: i64 = 2_000;
/// At most one per-batch debug line per this many ms (the rest are counted).
const BATCH_LOG_MS: i64 = 1_000;
/// At most one warning per refusal reason per this many ms.
const REFUSAL_LOG_MS: i64 = 5_000;
const SUMMARY_MS: i64 = 60_000;

/// One ingest request as the station answered it.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct BatchOutcome {
    /// GS network time the request was answered.
    pub received_utc_ms: i64,
    /// Null when the body could not be read as a batch.
    pub stream_id: Option<String>,
    pub seq: Option<u64>,
    /// The batch was simulated data (`simulated` or a `SIM-` stream).
    pub simulated: bool,
    /// Samples in the batch (0: a heartbeat).
    pub samples: usize,
    pub accepted: usize,
    pub duplicates: usize,
    /// The HTTP status of the reply.
    pub http_status: u16,
    /// The reply's `status` (`ok`, `error`).
    pub status: &'static str,
    /// The reply's `code` on a refusal.
    pub code: Option<&'static str>,
    /// Time the station took to answer (authorization included).
    pub duration_ms: f64,
}

/// A silence of the live stream.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Gap {
    pub stream_id: Option<String>,
    /// The last request before the silence (GS network time).
    pub started_utc_ms: i64,
    /// The first request after it (null while it lasts).
    pub ended_utc_ms: Option<i64>,
    /// Its length so far, or in total once it ended.
    pub gap_ms: i64,
    /// Samples accepted later whose `utc_ms` lies inside the silence (a
    /// resend of what the HTFP could not deliver).
    pub backfilled_samples: usize,
}

impl Gap {
    fn covers(&self, utc_ms: i64) -> bool {
        utc_ms > self.started_utc_ms && self.ended_utc_ms.is_none_or(|end| utc_ms < end)
    }
}

#[derive(Default)]
struct Log {
    recent: VecDeque<BatchOutcome>,
    last_request_ms: Option<i64>,
    last_stream: Option<String>,
    /// The silence going on now (announced by `check_silence`).
    current: Option<Gap>,
    last_gap: Option<Gap>,
    refused_by_code: BTreeMap<String, u64>,
    batch_log_ms: i64,
    batch_log_suppressed: u64,
    refusal_log: HashMap<&'static str, (i64, u64)>,
    summary_since_ms: Option<i64>,
    summary: [u64; 4],
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);

fn log() -> MutexGuard<'static, Option<Log>> {
    LOG.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records one answered request; `accepted_utc_ms` are the samples it
/// recorded (for the backfill of the last silence).
pub(super) fn record(outcome: BatchOutcome, accepted_utc_ms: &[i64]) {
    let mut guard = log();
    let l = guard.get_or_insert_with(Log::default);
    let now = outcome.received_utc_ms;
    // The end of a silence (whether or not the tick announced it).
    if let Some(last) = l.last_request_ms
        && now - last > SILENCE_MS
    {
        let mut gap = l.current.take().unwrap_or(Gap {
            stream_id: l.last_stream.clone(),
            started_utc_ms: last,
            ended_utc_ms: None,
            gap_ms: 0,
            backfilled_samples: 0,
        });
        gap.ended_utc_ms = Some(now);
        gap.gap_ms = now - gap.started_utc_ms;
        gap.backfilled_samples = accepted_utc_ms.iter().filter(|t| gap.covers(**t)).count();
        log::info!(
            "HTFP stream {} resumed after {} ms of silence ({}); backfill: {}",
            outcome.stream_id.as_deref().unwrap_or("?"),
            gap.gap_ms,
            if outcome.stream_id == gap.stream_id {
                "same stream"
            } else {
                "new stream"
            },
            if gap.backfilled_samples > 0 {
                format!("{} samples from inside the silence", gap.backfilled_samples)
            } else {
                "none in this batch".into()
            }
        );
        l.last_gap = Some(gap);
    } else if let Some(gap) = l.last_gap.as_mut() {
        // A later resend fills the last silence.
        let n = accepted_utc_ms.iter().filter(|t| gap.covers(**t)).count();
        if n > 0 {
            gap.backfilled_samples += n;
            log::debug!(
                "HTFP backfill: {n} samples into the {} ms silence ({} so far)",
                gap.gap_ms,
                gap.backfilled_samples
            );
        }
    }
    l.last_request_ms = Some(now);
    if outcome.stream_id.is_some() {
        l.last_stream = outcome.stream_id.clone();
    }
    // Refusals: counted per reason and warned, rate-limited per reason.
    let refused = outcome.status != "ok";
    if refused {
        let code = outcome.code.unwrap_or("error");
        *l.refused_by_code.entry(code.to_string()).or_default() += 1;
        let (last_warn, suppressed) = l.refusal_log.entry(code).or_insert((i64::MIN, 0));
        if now.saturating_sub(*last_warn) >= REFUSAL_LOG_MS {
            log::warn!(
                "HTFP ingest refused ({} {code}): stream {} seq {:?}, {} samples, {:.1} ms{}",
                outcome.http_status,
                outcome.stream_id.as_deref().unwrap_or("?"),
                outcome.seq,
                outcome.samples,
                outcome.duration_ms,
                if *suppressed > 0 {
                    format!(" ({suppressed} more {code} refusals since the last warning)")
                } else {
                    String::new()
                }
            );
            *last_warn = now;
            *suppressed = 0;
        } else {
            *suppressed += 1;
        }
    }
    // Every batch at debug, at most one line per second.
    if now.saturating_sub(l.batch_log_ms) >= BATCH_LOG_MS {
        log::debug!(
            "HTFP batch{}: stream {} seq {:?}, {} samples, {} accepted, {} duplicates, {} {}, {:.1} ms ({} batches not logged)",
            if outcome.simulated {
                " (SIMULATED)"
            } else {
                ""
            },
            outcome.stream_id.as_deref().unwrap_or("?"),
            outcome.seq,
            outcome.samples,
            outcome.accepted,
            outcome.duplicates,
            outcome.http_status,
            outcome.code.unwrap_or(outcome.status),
            outcome.duration_ms,
            l.batch_log_suppressed
        );
        l.batch_log_ms = now;
        l.batch_log_suppressed = 0;
    } else {
        l.batch_log_suppressed += 1;
    }
    // Per-minute summary.
    let since = *l.summary_since_ms.get_or_insert(now);
    l.summary[0] += 1;
    l.summary[1] += outcome.samples as u64;
    l.summary[2] += outcome.accepted as u64;
    l.summary[3] += u64::from(refused);
    if now - since >= SUMMARY_MS {
        log::debug!(
            "HTFP ingest, last {} s: {} batches, {} samples sent, {} accepted, {} refused",
            (now - since) / 1000,
            l.summary[0],
            l.summary[1],
            l.summary[2],
            l.summary[3]
        );
        l.summary = [0; 4];
        l.summary_since_ms = Some(now);
    }
    if l.recent.len() == RECENT_BATCHES {
        l.recent.pop_front();
    }
    l.recent.push_back(outcome);
}

/// Announces a silence once it passes `SILENCE_MS` (the service tick).
pub(super) fn check_silence(now: i64) {
    let mut guard = log();
    let Some(l) = guard.as_mut() else {
        return;
    };
    let Some(last) = l.last_request_ms else {
        return;
    };
    if now - last > SILENCE_MS && l.current.is_none() {
        log::warn!(
            "HTFP stream {} silent: no request for {} ms",
            l.last_stream.as_deref().unwrap_or("?"),
            now - last
        );
        l.current = Some(Gap {
            stream_id: l.last_stream.clone(),
            started_utc_ms: last,
            ended_utc_ms: None,
            gap_ms: now - last,
            backfilled_samples: 0,
        });
    }
}

/// What `GET /api/ingest/live/HTFP` reports.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    /// The silence going on now, in ms (null while the stream sends, or
    /// before any request).
    pub current_gap_ms: Option<i64>,
    /// The last silence that ended.
    pub last_gap: Option<Gap>,
    /// Refused requests since the station started, per reply `code`.
    pub refused_by_code: BTreeMap<String, u64>,
    /// The last `RECENT_BATCHES` requests, oldest first.
    pub recent_batches: Vec<BatchOutcome>,
}

pub(super) fn snapshot(now: i64) -> Snapshot {
    let guard = log();
    let Some(l) = guard.as_ref() else {
        return Snapshot::default();
    };
    Snapshot {
        current_gap_ms: l
            .last_request_ms
            .map(|last| now - last)
            .filter(|gap| *gap > SILENCE_MS),
        last_gap: l.last_gap.clone(),
        refused_by_code: l.refused_by_code.clone(),
        recent_batches: l.recent.iter().cloned().collect(),
    }
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *log() = None;
}
