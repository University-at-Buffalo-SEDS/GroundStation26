//! A board clock that runs behind network time (time sync not converged, for
//! example after the station's clock was stepped by hours) makes every one of
//! its stamps look old by the same amount: `receipt - source` is its true age
//! plus the board's lag. Freshness checks built on that difference then drop
//! a live stream as stale.
//!
//! The lag is measured per sender as the smallest apparent age seen while the
//! sender streams without a break: transport delay only ever adds to an age,
//! so the floor is the clock's lag (as `network_health::observe_clock` shows
//! it, raw). The station cannot tell a lagging clock from a transport queue
//! by one floor, but a clock offset is steady and a growing or draining queue
//! is not. So the floor is subtracted only when it is steady:
//!
//! - after `LEARN_MS` of continuous traffic (no gap over `GAP_MS`, same
//!   time-base epoch), and
//! - while the floors of the last two complete `WINDOW_MS` windows and of the
//!   running window all lie within `AGREE_MS` of each other (a queue that
//!   grows or drains by more than that over about 10 s is never forgiven,
//!   and forgiveness stops in the window where it starts changing), and
//! - never more than `MAX_LAG_MS` and never more than the age itself.
//!
//! The applied lag is the smallest of those three floors, so it follows a
//! real lag up or down once the windows agree on the new value. The price: a
//! queue that changes by less than `AGREE_MS` over about 10 s is
//! indistinguishable from a clock and can be forgiven up to `MAX_LAG_MS`.
//!
//! A gap or a new epoch relearns from zero, so the first `LEARN_MS` of a
//! backlog delivered after an outage still look as old as they are. A stream
//! that stops is never freshened: no packet, no sample.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// Each floor is the minimum over one window of this length.
const WINDOW_MS: u64 = 5_000;
/// Silence this long restarts learning.
const GAP_MS: u64 = 1_000;
/// Continuous traffic needed before the floor is trusted (two windows).
const LEARN_MS: u64 = 10_000;
/// Window floors further apart than this are a changing queue, not a clock.
pub(crate) const AGREE_MS: i64 = 200;
/// Never forgive more than this (the valve report window).
pub(crate) const MAX_LAG_MS: i64 = 5_000;
/// Apparent ages above this are not evidence of a lag.
const MAX_OBSERVED_AGE_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug)]
struct Lag {
    epoch: u16,
    since_ms: u64,
    last_ms: u64,
    window_ms: u64,
    /// Floor of the running window so far.
    current: i64,
    /// Floors of the last two complete windows (newest first).
    previous: Option<i64>,
    older: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Lags(HashMap<String, Lag>);

impl Lags {
    /// Notes one apparent age of `sender` at `now_ms` (monotonic) and returns
    /// the lag to subtract from it (0 unless learned and steady; never above
    /// `age_ms`).
    pub(crate) fn observe(&mut self, sender: &str, epoch: u16, age_ms: i64, now_ms: u64) -> i64 {
        if !(0..=MAX_OBSERVED_AGE_MS).contains(&age_ms) {
            return 0;
        }
        let fresh = Lag {
            epoch,
            since_ms: now_ms,
            last_ms: now_ms,
            window_ms: now_ms,
            current: age_ms,
            previous: None,
            older: None,
        };
        let lag = self.0.entry(sender.to_string()).or_insert(fresh);
        if lag.epoch != epoch || now_ms.saturating_sub(lag.last_ms) > GAP_MS || now_ms < lag.last_ms
        {
            *lag = fresh;
        }
        lag.last_ms = now_ms;
        if now_ms.saturating_sub(lag.window_ms) >= WINDOW_MS {
            lag.older = lag.previous;
            lag.previous = Some(lag.current);
            lag.current = age_ms;
            lag.window_ms = now_ms;
        } else {
            lag.current = lag.current.min(age_ms);
        }
        if now_ms.saturating_sub(lag.since_ms) < LEARN_MS {
            return 0;
        }
        let (Some(older), Some(previous)) = (lag.older, lag.previous) else {
            return 0;
        };
        let floor = older.min(previous).min(lag.current);
        let top = older.max(previous).max(lag.current);
        if top - floor > AGREE_MS {
            return 0;
        }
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
    #[cfg(test)]
    if let Some(lag) = ISOLATED.with(|isolated| {
        isolated
            .borrow_mut()
            .as_mut()
            .map(|(lags, now)| lags.observe(sender, epoch, age_ms, *now))
    }) {
        return lag;
    }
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
thread_local! {
    /// A table and clock of this test thread's own, instead of the process-wide ones.
    static ISOLATED: std::cell::RefCell<Option<(Lags, u64)>> = const { std::cell::RefCell::new(None) };
}

/// While alive, [`lag_ms`] on this thread uses a fresh table of its own and
/// the monotonic time set with [`Isolated::set_now_ms`] (tests only).
#[cfg(test)]
pub(crate) struct Isolated(());

#[cfg(test)]
pub(crate) fn isolate_for_test(now_ms: u64) -> Isolated {
    ISOLATED.with(|isolated| *isolated.borrow_mut() = Some((Lags::default(), now_ms)));
    Isolated(())
}

#[cfg(test)]
impl Isolated {
    pub(crate) fn set_now_ms(&self, now_ms: u64) {
        ISOLATED.with(|isolated| {
            if let Some((_, now)) = isolated.borrow_mut().as_mut() {
                *now = now_ms;
            }
        });
    }
}

#[cfg(test)]
impl Drop for Isolated {
    fn drop(&mut self) {
        ISOLATED.with(|isolated| *isolated.borrow_mut() = None);
    }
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

    /// 50 Hz from `from` for `ms`; every lag returned, with its age.
    fn lags_of(l: &mut Lags, from: u64, ms: u64, age: impl Fn(u64) -> i64) -> Vec<(u64, i64, i64)> {
        (from..from + ms)
            .step_by(20)
            .map(|t| (t, age(t), l.observe("VB", 1, age(t), t)))
            .collect()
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

    #[test]
    fn a_steady_2_5_s_lag_is_forgiven_once_the_windows_agree() {
        let mut l = Lags::default();
        // Synthetic: 2.5 s clock lag, 5-40 ms transport jitter.
        let age = |t: u64| 2_500 + 5 + (t * 7 / 20 % 8) as i64 * 5;
        let seen = lags_of(&mut l, 0, 20_000, age);
        // Two complete windows are needed first.
        assert!(seen.iter().filter(|s| s.0 < LEARN_MS).all(|s| s.2 == 0));
        for &(t, age, lag) in seen.iter().filter(|s| s.0 >= LEARN_MS) {
            assert_eq!(lag, 2_505, "at {t} ms");
            assert!(
                (0..=40).contains(&(age - lag)),
                "at {t} ms the rest is jitter"
            );
        }
    }

    #[test]
    fn a_steadily_growing_delay_is_not_forgiven() {
        // A queue growing 100 ms a second, from 0.5 s to 4.5 s over 40 s.
        let mut l = Lags::default();
        let seen = lags_of(&mut l, 0, 40_000, |t| 500 + (t / 10) as i64);
        assert!(seen.iter().all(|s| s.2 == 0), "nothing forgiven");
        // On top of a learned steady lag, the growth keeps its full age.
        let mut l = Lags::default();
        lags_of(&mut l, 0, 12_000, |_| 2_500);
        for (t, age, lag) in lags_of(&mut l, 12_000, 30_000, |t| {
            2_500 + ((t - 12_000) / 10) as i64
        }) {
            assert!(lag <= 2_500, "at {t} ms");
            assert!(
                lag == 0 || age - lag >= ((t - 12_000) / 10) as i64,
                "at {t} ms"
            );
        }
        // Growth slower than the agreement band (10 ms a second, 100 ms
        // over 10 s) cannot be told from a clock: it is followed, at most
        // the floor of the oldest window behind, never above the cap.
        let mut l = Lags::default();
        for (t, age, lag) in lags_of(&mut l, 0, 60_000, |t| 2_000 + (t / 100) as i64) {
            assert!(
                lag <= MAX_LAG_MS && (lag == 0 || age - lag >= 100),
                "at {t} ms"
            );
        }
    }

    #[test]
    fn a_lag_that_steps_up_and_holds_is_followed_once_the_windows_agree() {
        let mut l = Lags::default();
        lags_of(&mut l, 0, 12_000, |_| 300);
        assert_eq!(l.observe("VB", 1, 300, 12_000), 300);
        // The board's lag steps to 900 ms and stays there.
        let seen = lags_of(&mut l, 12_020, 20_000, |_| 900);
        // While the windows straddle the step, at most the old lag is
        // forgiven (the rise counts in full) or nothing at all...
        let first = seen.iter().position(|s| s.2 == 900).expect("followed");
        assert!(seen[..first].iter().all(|s| s.2 == 0 || s.2 == 300));
        // ...and within three windows of the step the new lag applies in full.
        assert!(
            seen[first].0 <= 12_000 + 3 * WINDOW_MS,
            "at {}",
            seen[first].0
        );
        assert!(seen[first..].iter().all(|s| s.2 == 900), "follows the rise");
    }

    #[test]
    fn a_draining_backlog_is_not_forgiven() {
        // A backlog draining 100 ms a second, from 4.5 s to 0.5 s over 40 s,
        // with no gap: never mistaken for a clock lag.
        let mut l = Lags::default();
        let seen = lags_of(&mut l, 0, 40_000, |t| 4_500 - (t / 10) as i64);
        assert!(seen.iter().all(|s| s.2 == 0), "nothing forgiven");
        // A drain that starts after a steady stretch stops the forgiveness
        // within the window where it falls past the agreement band.
        let mut l = Lags::default();
        lags_of(&mut l, 0, 12_000, |_| 4_000);
        let seen = lags_of(&mut l, 12_000, 20_000, |t| {
            4_000 - ((t - 12_000) / 10) as i64
        });
        assert!(
            seen.iter()
                .filter(|s| s.1 < 4_000 - AGREE_MS)
                .all(|s| s.2 == 0),
            "forgiven while draining"
        );
    }

    #[test]
    fn a_stream_that_stops_and_resumes_is_relearned() {
        let mut l = Lags::default();
        lags_of(&mut l, 0, 12_000, |_| 2_500);
        // After 1.5 s of silence the next packet is not forgiven at all.
        assert_eq!(l.observe("VB", 1, 2_500, 13_500), 0);
    }
}
