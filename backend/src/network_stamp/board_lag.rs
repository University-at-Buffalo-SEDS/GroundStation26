//! A board clock that runs behind network time (time sync not converged, for
//! example after the station's clock was stepped by hours) makes every one of
//! its stamps look old by the same amount: `receipt - source` is its true age
//! plus the board's lag. Freshness checks built on that difference then drop
//! a live stream as stale.
//!
//! The lag is measured per sender as the smallest apparent age seen while the
//! sender streams without a break: transport delay only ever adds to an age,
//! so the floor is the clock's lag (as `network_health::observe_clock` shows
//! it). It is subtracted only once it has held over `LEARN_MS` of continuous
//! traffic, at most `MAX_LAG_MS`, and it is relearned from zero after a gap or
//! a new time-base epoch, so the first `LEARN_MS` of a backlog delivered after
//! an outage still look as old as they are; a drain or a growing queue that
//! lasts longer can be forgiven up to `MAX_LAG_MS` (accepted trade-off). A
//! stream that stops is never freshened: no packet, no sample.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Each floor is the minimum over the current and the previous bucket.
const BUCKET_MS: u64 = 5_000;
/// Silence this long restarts learning.
const GAP_MS: u64 = 1_000;
/// Continuous traffic needed before the floor is trusted.
const LEARN_MS: u64 = 10_000;
/// Never forgive more than this (the valve report window).
pub(crate) const MAX_LAG_MS: i64 = 5_000;
/// Apparent ages above this are not evidence of a lag.
const MAX_OBSERVED_AGE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug)]
struct Lag {
    epoch: u16,
    since_ms: u64,
    last_ms: u64,
    bucket_ms: u64,
    current: i64,
    previous: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Lags(HashMap<String, Lag>);

impl Lags {
    /// Notes one apparent age of `sender` at `now_ms` (monotonic) and returns
    /// the lag to subtract from it (0 until learned; never above `age_ms`).
    pub(crate) fn observe(&mut self, sender: &str, epoch: u16, age_ms: i64, now_ms: u64) -> i64 {
        if !(0..=MAX_OBSERVED_AGE_MS).contains(&age_ms) {
            return 0;
        }
        let fresh = Lag {
            epoch,
            since_ms: now_ms,
            last_ms: now_ms,
            bucket_ms: now_ms,
            current: age_ms,
            previous: None,
        };
        let lag = self.0.entry(sender.to_string()).or_insert(fresh);
        if lag.epoch != epoch || now_ms.saturating_sub(lag.last_ms) > GAP_MS || now_ms < lag.last_ms
        {
            *lag = fresh;
        }
        lag.last_ms = now_ms;
        if now_ms.saturating_sub(lag.bucket_ms) >= BUCKET_MS {
            lag.previous = Some(lag.current);
            lag.current = age_ms;
            lag.bucket_ms = now_ms;
        } else {
            lag.current = lag.current.min(age_ms);
        }
        if now_ms.saturating_sub(lag.since_ms) < LEARN_MS {
            return 0;
        }
        let floor = lag.previous.map_or(lag.current, |p| p.min(lag.current));
        floor.clamp(0, MAX_LAG_MS).min(age_ms)
    }
}

fn lags() -> &'static Mutex<Lags> {
    static LAGS: std::sync::OnceLock<Mutex<Lags>> = std::sync::OnceLock::new();
    LAGS.get_or_init(Default::default)
}

fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The learned lag of `sender` for an apparent age, process-wide.
pub(crate) fn lag_ms(sender: &str, epoch: u16, age_ms: i64) -> i64 {
    let lag = lags().lock().unwrap_or_else(|p| p.into_inner()).observe(
        sender,
        epoch,
        age_ms,
        monotonic_ms(),
    );
    if lag > 500 {
        log::debug!("{sender} clock {lag} ms behind network time; freshness uses the measured lag");
    }
    lag
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 50 Hz from `from` for `ms`, every packet `age` old; the last result.
    fn stream(l: &mut Lags, epoch: u16, from: u64, ms: u64, age: impl Fn(u64) -> i64) -> i64 {
        let mut out = 0;
        let mut t = from;
        while t < from + ms {
            out = l.observe("VB", epoch, age(t), t);
            t += 20;
        }
        out
    }

    #[test]
    fn a_steady_board_lag_is_learned_after_continuous_traffic() {
        let mut l = Lags::default();
        // Board 2.5 s behind, 5-40 ms transport jitter.
        let age = |t: u64| 2_500 + 5 + (t / 20 % 8) as i64 * 5;
        assert_eq!(stream(&mut l, 1, 0, 9_000, age), 0, "not learned yet");
        let lag = stream(&mut l, 1, 9_000, 3_000, age);
        assert_eq!(lag, 2_505);
        assert!(age(12_000) - lag <= 40, "corrected age is the jitter");
    }

    #[test]
    fn a_gap_or_new_epoch_relearns_and_a_backlog_still_looks_old() {
        let mut l = Lags::default();
        stream(&mut l, 1, 0, 12_000, |_| 2_500);
        assert_eq!(l.observe("VB", 1, 2_500, 12_000), 2_500);
        // 3 s silence, then a 2 s-old backlog: nothing forgiven.
        assert_eq!(l.observe("VB", 1, 4_500, 15_000), 0);
        assert_eq!(stream(&mut l, 1, 15_020, 5_000, |_| 4_500), 0);
        // A new epoch (the board stepped) starts over too.
        let mut l = Lags::default();
        stream(&mut l, 1, 0, 12_000, |_| 2_500);
        assert_eq!(l.observe("VB", 2, 2_500, 12_020), 0);
    }

    #[test]
    fn the_lag_is_capped_and_follows_the_floor_down() {
        let mut l = Lags::default();
        assert_eq!(stream(&mut l, 1, 0, 12_000, |_| 8_000), MAX_LAG_MS);
        let mut l = Lags::default();
        stream(&mut l, 1, 0, 12_000, |_| 2_500);
        // Time sync converges: the lag falls with it within one bucket pair.
        assert_eq!(stream(&mut l, 1, 12_000, 11_000, |_| 10), 10);
        // A late packet (delay on top of the lag) keeps its delay.
        assert_eq!(l.observe("VB", 1, 1_010, 23_020), 10);
        // Ages outside the plausible range never feed the floor.
        assert_eq!(l.observe("VB", 1, -50, 23_040), 0);
        assert_eq!(l.observe("VB", 1, 120_000, 23_060), 0);
    }
}
