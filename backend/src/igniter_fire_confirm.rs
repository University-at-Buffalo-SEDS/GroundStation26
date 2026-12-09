//! "Igniter fired" confirmation: every igniter fire attempt and its outcome,
//! from the Actuator Board's igniter current sense. Display and record only:
//! nothing here gates, sequences, aborts or fires.
//!
//! Each attempt ends in exactly one of three outcomes, each a log line, an
//! information notification and a recorded message (`record`):
//! * sent: `Igniter fire attempt: <evidence>; ...` when fire evidence arms a
//!   new window;
//! * current seen: `Igniter fired: current rose to X A (estimated)`;
//! * no current seen: `Igniter fire attempted, no current seen: ...` (or
//!   `..., current not checked: ...` without readings) when the window ends.
//!
//! Fire evidence (any of them arms one window, later ones extend it):
//! the operator's Igniter (on) command, the HITL IgniterSequence command, a
//! Launch / GroundStationLaunch dispatch (the AB starts its igniter
//! 4.25 s after admission and holds it 10 s, ActuatorBoard26 main_task.c),
//! and the AB's own umbilical status reporting the igniter output on.
//!
//! Rise rule (docs/igniter-sense.md "Fired confirmation"):
//! * Baseline: the median of the fresh sense samples received in the 5 s
//!   before the fire evidence (at least 3, i.e. ~0.6 s of the 5 Hz stream).
//!   The sensor is an ACS71240 run off-spec at 3V3 and its zero point is not
//!   calibrated, so only a change from the idle reading means anything. With
//!   too few samples there is no baseline and no confirmation.
//! * Rise: |estimate - baseline| >= 1.0 A on 2 consecutive fresh samples
//!   inside the window. 1.0 A is ~53 ADC counts (44 mV), many times the few
//!   counts of ADC/sensor noise; a continuity/idle current is milliamps and
//!   stays far below it; an igniter firing current is amperes (the 2026-11-16
//!   static fire read 96-232 counts, 1.8-4.4 A). The margins hold for a scale
//!   error of +-15 % either way (tests below). Either polarity counts: the
//!   static fire read a rise (current IP+ to IP-, as drawn), but a reworked or
//!   rewired sensor may read the other way. Two consecutive samples reject a
//!   single spike.
//! * Window: 16 s from the latest fire evidence (4.25 s sequence delay +
//!   10 s igniter on time + margin). One outcome per window: evidence after a
//!   confirmation (the AB reporting the igniter it was told to fire) only
//!   extends it, so a baseline taken with the current on never re-arms.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Minimum change from the idle baseline that counts as the firing current.
pub(crate) const RISE_THRESHOLD_A: f32 = 1.0;
/// Consecutive fresh samples at or above the threshold.
pub(crate) const CONFIRM_SAMPLES: u32 = 2;
/// Idle samples considered for the baseline, before the fire evidence.
pub(crate) const BASELINE_WINDOW: Duration = Duration::from_secs(5);
/// Fewest idle samples that make a baseline.
pub(crate) const MIN_BASELINE_SAMPLES: usize = 3;
/// How long after the fire evidence a rise is attributed to it.
pub(crate) const FIRE_WINDOW: Duration = Duration::from_secs(16);
/// Recent samples kept (5 Hz for well over the baseline window).
const RECENT_CAPACITY: usize = 64;

struct Armed {
    since: Instant,
    until: Instant,
    baseline: Option<f32>,
    above: u32,
    peak: f32,
    /// The rise was seen: the window only absorbs further evidence.
    confirmed: bool,
    /// Fresh samples inside the window and their largest change from idle.
    samples: u32,
    largest: f32,
}

/// What armed a fire window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence {
    IgniterCommand,
    IgniterSequence,
    Launch,
    BoardReport,
}

impl Evidence {
    fn text(self) -> &'static str {
        match self {
            Evidence::IgniterCommand => "Igniter command sent",
            Evidence::IgniterSequence => "Igniter sequence command sent",
            Evidence::Launch => "Launch command sent",
            Evidence::BoardReport => "Actuator Board reports the igniter on",
        }
    }
}

/// A new attempt (fire evidence outside any open window).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Attempt {
    /// An idle baseline exists, so the current can be checked.
    pub baseline: bool,
}

/// A window that ended without the rise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Missed {
    pub baseline: bool,
    /// Fresh samples received inside the window.
    pub samples: u32,
    /// Their largest change from idle (A, estimated).
    pub largest_a: f32,
}

/// Pairs fire evidence with the current-sense rise. Pure; the caller supplies
/// the clock and reports the outcomes.
#[derive(Default)]
pub(crate) struct FireConfirm {
    recent: VecDeque<(Instant, f32)>,
    armed: Option<Armed>,
}

impl FireConfirm {
    /// A fire was commanded or reported at `now`. Returns the new attempt, or
    /// None when it belongs to the open window (which it extends). Call
    /// `expire` first so an ended window reports its outcome.
    pub(crate) fn fire_evidence(&mut self, now: Instant) -> Option<Attempt> {
        if let Some(armed) = self.armed.as_mut().filter(|armed| now <= armed.until) {
            // Same fire (command, then the AB's report): keep the idle
            // baseline taken before the first evidence.
            armed.until = armed.until.max(now + FIRE_WINDOW);
            return None;
        }
        let mut idle: Vec<f32> = self
            .recent
            .iter()
            .filter(|(at, _)| *at <= now && now.duration_since(*at) <= BASELINE_WINDOW)
            .map(|(_, amps)| *amps)
            .collect();
        let baseline = (idle.len() >= MIN_BASELINE_SAMPLES).then(|| {
            idle.sort_by(f32::total_cmp);
            let mid = idle.len() / 2;
            if idle.len() % 2 == 0 {
                (idle[mid - 1] + idle[mid]) / 2.0
            } else {
                idle[mid]
            }
        });
        self.armed = Some(Armed {
            since: now,
            until: now + FIRE_WINDOW,
            baseline,
            above: 0,
            peak: 0.0,
            confirmed: false,
            samples: 0,
            largest: 0.0,
        });
        Some(Attempt {
            baseline: baseline.is_some(),
        })
    }

    /// Ends a window whose time is up at `now`: the attempt's "no current
    /// seen" outcome, or None (nothing open, still open, or confirmed).
    pub(crate) fn expire(&mut self, now: Instant) -> Option<Missed> {
        let armed = self.armed.take_if(|armed| now > armed.until)?;
        (!armed.confirmed).then_some(Missed {
            baseline: armed.baseline.is_some(),
            samples: armed.samples,
            largest_a: armed.largest,
        })
    }

    /// One received sense sample: `amps` is the estimate of a fresh sample,
    /// None for anything else (stale, rail, fault). Returns the rise above
    /// idle (A) when this sample confirms the armed fire.
    pub(crate) fn sample(&mut self, at: Instant, amps: Option<f32>) -> Option<f32> {
        let Some(amps) = amps.filter(|amps| amps.is_finite()) else {
            if let Some(armed) = self.armed.as_mut() {
                armed.above = 0;
                armed.peak = 0.0;
            }
            return None;
        };
        if self.recent.len() == RECENT_CAPACITY {
            self.recent.pop_front();
        }
        self.recent.push_back((at, amps));
        let armed = self.armed.as_mut().filter(|armed| at <= armed.until)?;
        if armed.confirmed {
            return None;
        }
        let baseline = armed.baseline.filter(|_| at >= armed.since)?;
        let rise = (amps - baseline).abs();
        armed.samples += 1;
        armed.largest = armed.largest.max(rise);
        if rise >= RISE_THRESHOLD_A {
            armed.above += 1;
            armed.peak = armed.peak.max(rise);
        } else {
            armed.above = 0;
            armed.peak = 0.0;
        }
        if armed.above < CONFIRM_SAMPLES {
            return None;
        }
        armed.confirmed = true;
        Some(armed.peak)
    }
}

/// Operator text for a new attempt.
pub(crate) fn attempt_message(evidence: Evidence, attempt: Attempt) -> String {
    let window = FIRE_WINDOW.as_secs();
    if attempt.baseline {
        format!(
            "Igniter fire attempt: {}; watching the igniter current for {window} s",
            evidence.text()
        )
    } else {
        format!(
            "Igniter fire attempt: {}; no igniter current readings before it, so the current cannot be checked",
            evidence.text()
        )
    }
}

/// Operator text for a confirmed fire.
pub(crate) fn message(rise_a: f32) -> String {
    format!("Igniter fired: current rose to {rise_a:.1} A (estimated)")
}

/// Operator text for an attempt whose window ended without the rise.
pub(crate) fn missed_message(missed: Missed) -> String {
    if !missed.baseline {
        "Igniter fire attempted, current not checked: no igniter current readings before the attempt".into()
    } else if missed.samples == 0 {
        "Igniter fire attempted, current not checked: no igniter current readings during the attempt".into()
    } else {
        format!(
            "Igniter fire attempted, no current seen: largest change from idle {:.1} A (estimated); {RISE_THRESHOLD_A:.1} A on {CONFIRM_SAMPLES} consecutive samples needed",
            missed.largest_a
        )
    }
}

/// One outcome: the station journal, the operator's notification (Notification
/// Center and the live popup) and the recording's `messages` table (with the
/// live flight review log).
fn record(state: &crate::state::AppState, text: String, warn: bool) {
    if warn {
        log::warn!("{text}");
    } else {
        log::info!("{text}");
    }
    let now_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    crate::flight_review::note(
        now_ms,
        crate::flight_review::LiveEntry::Message(text.clone()),
    );
    state.add_notification(text.clone());
    crate::web::persist_message_db_only(state, text);
}

/// Records fire evidence (a command or the AB's igniter-on report).
pub(crate) fn note_fire(state: &crate::state::AppState, evidence: Evidence) {
    let now = Instant::now();
    let (missed, attempt) = {
        let mut tracker = state.igniter_sense.lock().unwrap();
        let missed = tracker.fire.expire(now);
        (missed, tracker.fire.fire_evidence(now))
    };
    if let Some(missed) = missed {
        record(state, missed_message(missed), true);
    }
    if let Some(attempt) = attempt {
        record(state, attempt_message(evidence, attempt), false);
    }
}

/// A sense sample's outcomes (already computed under the tracker lock).
pub(crate) fn report(state: &crate::state::AppState, fired: Option<f32>, missed: Option<Missed>) {
    if let Some(missed) = missed {
        record(state, missed_message(missed), true);
    }
    if let Some(rise) = fired {
        record(state, message(rise), false);
    }
}

/// Periodic: ends a window when the sense stream has stopped.
pub(crate) fn service(state: &crate::state::AppState) {
    let missed = state
        .igniter_sense
        .lock()
        .unwrap()
        .fire
        .expire(Instant::now());
    report(state, None, missed);
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: f32 = 0.05;
    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// Feeds 5 Hz idle samples for 3 s ending at `end`.
    fn idle(confirm: &mut FireConfirm, start: Instant, noise: &[f32]) -> Instant {
        let mut at = start;
        for i in 0..15 {
            assert_eq!(
                confirm.sample(at, Some(IDLE + noise[i % noise.len()])),
                None
            );
            at += MS(200);
        }
        at
    }

    #[test]
    fn fire_and_rise_raise_one_notification() {
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0, 0.08, -0.08]);
        c.fire_evidence(t);
        // Sequence: the igniter comes on ~4.25 s later.
        let mut at = t + MS(200);
        let mut fired = Vec::new();
        for i in 0..80 {
            let amps = if i < 21 { IDLE } else { IDLE + 5.9 };
            if let Some(rise) = c.sample(at, Some(amps)) {
                fired.push(rise);
            }
            at += MS(200);
        }
        assert_eq!(fired.len(), 1, "exactly one confirmation");
        assert!((fired[0] - 5.9).abs() < 0.01);
        assert_eq!(
            message(fired[0]),
            "Igniter fired: current rose to 5.9 A (estimated)"
        );
        // A later AB report of the same fire with the current still on: it
        // belongs to the confirmed attempt (no new attempt, no baseline taken
        // with the current on), and the attempt has no "no current" outcome.
        let report = t + MS(5_000);
        assert_eq!(c.fire_evidence(report), None);
        assert_eq!(c.sample(report + MS(100), Some(IDLE + 5.9)), None);
        assert_eq!(c.expire(report + FIRE_WINDOW), None, "window still open");
        assert_eq!(c.expire(report + FIRE_WINDOW + MS(1)), None);
        // The next fire is a new attempt (no samples in the 5 s before it
        // here, so no baseline).
        assert_eq!(
            c.fire_evidence(report + FIRE_WINDOW + MS(400)),
            Some(Attempt { baseline: false })
        );
    }

    #[test]
    fn reversed_polarity_counts_and_board_report_extends_the_window() {
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0]);
        c.fire_evidence(t);
        c.fire_evidence(t + Duration::from_secs(10));
        let at = t + Duration::from_secs(20);
        assert_eq!(c.sample(at, Some(IDLE - 3.0)), None);
        assert_eq!(c.sample(at + MS(200), Some(IDLE - 3.0)), Some(3.0));
    }

    #[test]
    fn fire_without_rise_ends_as_no_current_seen() {
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0, 0.1]);
        let attempt = c.fire_evidence(t).unwrap();
        assert_eq!(
            attempt_message(Evidence::Launch, attempt),
            "Igniter fire attempt: Launch command sent; watching the igniter current for 16 s"
        );
        // As the station runs it: each sample, then the window check.
        let mut outcomes = Vec::new();
        for i in 1..=100 {
            let at = t + MS(200 * i);
            assert_eq!(c.sample(at, Some(IDLE + 0.1)), None);
            outcomes.extend(c.expire(at).map(|m| (i, m.samples)));
        }
        // The window ends after 16 s (80 samples), reported once, on the 81st.
        assert_eq!(outcomes, [(81, 80)]);
        let mut c2 = FireConfirm::default();
        let t = idle(&mut c2, Instant::now(), &[0.0]);
        c2.fire_evidence(t);
        for i in 1..=80 {
            assert_eq!(c2.sample(t + MS(200 * i), Some(IDLE + 0.1)), None);
        }
        assert_eq!(c2.expire(t + FIRE_WINDOW), None, "still open at 16 s");
        let got = c2.expire(t + FIRE_WINDOW + MS(1)).unwrap();
        assert_eq!((got.baseline, got.samples), (true, 80));
        assert!((got.largest_a - 0.1).abs() < 1e-4);
        assert_eq!(
            missed_message(got),
            "Igniter fire attempted, no current seen: largest change from idle 0.1 A (estimated); 1.0 A on 2 consecutive samples needed"
        );
        assert_eq!(c2.expire(t + 2 * FIRE_WINDOW), None, "one outcome");
        // The sense stream stopped after the fire: nothing to judge by.
        let mut c3 = FireConfirm::default();
        let t = idle(&mut c3, Instant::now(), &[0.0]);
        c3.fire_evidence(t);
        let got = c3.expire(t + FIRE_WINDOW + MS(1)).unwrap();
        assert_eq!(
            missed_message(got),
            "Igniter fire attempted, current not checked: no igniter current readings during the attempt"
        );
    }

    #[test]
    fn rise_without_fire_raises_nothing() {
        let mut c = FireConfirm::default();
        let mut at = idle(&mut c, Instant::now(), &[0.0]);
        for _ in 0..20 {
            assert_eq!(c.sample(at, Some(IDLE + 6.0)), None);
            at += MS(200);
        }
        // A rise long after the window does not belong to an old fire.
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0]);
        c.fire_evidence(t);
        let late = t + FIRE_WINDOW + MS(200);
        assert_eq!(c.sample(late, Some(IDLE + 6.0)), None);
        assert_eq!(c.sample(late + MS(200), Some(IDLE + 6.0)), None);
    }

    #[test]
    fn noise_spikes_and_invalid_samples_raise_nothing() {
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0, 0.3, -0.3, 0.2]);
        c.fire_evidence(t);
        let mut at = t;
        for i in 0..70 {
            at += MS(200);
            // Single-sample spikes, ADC noise just under the threshold and
            // invalid samples between two high readings never confirm.
            let amps = match i % 5 {
                0 => Some(IDLE + 4.0),
                1 => None,
                2 => Some(IDLE + 4.0),
                3 => Some(IDLE + 0.95),
                _ => Some(IDLE - 0.95),
            };
            assert_eq!(c.sample(at, amps), None, "sample {i}");
        }
    }

    /// Margins of one replay of the 2026-11-16 static fire (A, estimated).
    #[derive(Debug)]
    struct Margins {
        weakest_fire: f32,
        worst_idle: f32,
    }

    /// The 2026-11-16 static fire as the station recorded it (raw ADC counts,
    /// receive times in ms), with the counts-to-amperes scale multiplied by
    /// `scale` (0.85: the estimate reads 15 % low, 1.15: 15 % high). The
    /// recording opens 144 ms before the Launch dispatch, so the station's
    /// earlier idle stream is stood in for by a real 2 min idle stretch from
    /// the same recording (its noisiest), placed just before the first fire
    /// sample.
    fn replay_static_fire(scale: f32) -> Margins {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "test-fixtures/igniter-sense-static-fire-2026-11-16.json"
        ))
        .unwrap();
        let rows = |key: &str| -> Vec<(u64, f32)> {
            fixture[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    let counts = row[1].as_f64().unwrap() as f32;
                    (
                        row[0].as_u64().unwrap(),
                        crate::igniter_sense::estimated_amps(counts, None) * scale,
                    )
                })
                .collect()
        };
        let (idle, fire) = (rows("idle"), rows("fire"));
        let dispatch = fixture["launch_dispatch_ms"].as_u64().unwrap();
        let idle_end = idle.last().unwrap().0 + 200;
        let start = Instant::now();
        let at = |ms: u64| start + MS(ms);

        // Idle: fire evidence between any two idle samples (every one of the
        // 596) never confirms; each such window ends as "no current seen".
        let mut levels: Vec<f32> = idle.iter().map(|(_, a)| *a).collect();
        levels.sort_by(f32::total_cmp);
        let median = levels[levels.len() / 2];
        let mut worst_idle = 0.0_f32;
        let mut windows = 0;
        for i in MIN_BASELINE_SAMPLES..idle.len() {
            let mut c = FireConfirm::default();
            for (ms, amps) in &idle[i.saturating_sub(30)..i] {
                assert_eq!(c.sample(at(*ms), Some(*amps)), None);
            }
            let fired_at = at(idle[i].0 - 100);
            assert_eq!(c.fire_evidence(fired_at), Some(Attempt { baseline: true }));
            for (ms, amps) in &idle[i..] {
                assert_eq!(
                    c.sample(at(*ms), Some(*amps)),
                    None,
                    "idle {ms} ms x{scale}"
                );
            }
            let Some(missed) = c.expire(fired_at + FIRE_WINDOW + MS(1)) else {
                panic!("idle window {i} has no outcome");
            };
            assert!(missed.baseline);
            if idle[i..].len() >= 70 {
                // A whole 16 s window of samples.
                windows += 1;
                worst_idle = worst_idle.max(missed.largest_a);
            }
        }
        assert!(windows > 400, "{windows} full idle windows");

        // The fire: Launch dispatch, igniter on ~4.3 s later, open at ~9.4 s
        // when the motor lit.
        let mut c = FireConfirm::default();
        for (ms, amps) in &idle {
            c.sample(at(*ms), Some(*amps));
        }
        let mut confirmed = Vec::new();
        let mut on = Vec::new();
        let mut dispatched = false;
        for (ms, amps) in &fire {
            if *ms > dispatch && !dispatched {
                assert!(c.fire_evidence(at(idle_end + dispatch)).is_some());
                dispatched = true;
            }
            if let Some(rise) = c.sample(at(idle_end + ms), Some(*amps)) {
                confirmed.push((ms - dispatch, rise));
            }
            if (amps - median).abs() >= RISE_THRESHOLD_A {
                on.push((amps - median).abs());
            }
        }
        assert_eq!(
            confirmed.len(),
            1,
            "exactly one confirmation x{scale}: {confirmed:?}"
        );
        let (after_ms, rise) = confirmed[0];
        // Second igniter-on sample, 4.49 s after the dispatch.
        assert!((4_400..4_600).contains(&after_ms), "{after_ms} ms");
        assert!((rise - 3.65 * scale).abs() < 0.05, "rise {rise} A x{scale}");
        // A confirmed attempt has no "no current seen" outcome.
        assert_eq!(c.expire(at(idle_end + dispatch) + 2 * FIRE_WINDOW), None);
        // 25 igniter-on samples (~5 s), all of them above the threshold.
        assert_eq!(on.len(), 25, "x{scale}");
        let weakest_fire = on.iter().copied().fold(f32::INFINITY, f32::min);
        let margins = Margins {
            weakest_fire,
            worst_idle,
        };
        eprintln!(
            "static fire x{scale}: weakest fire sample {:.2} A ({:.2}x the {RISE_THRESHOLD_A} A threshold), worst idle change {:.2} A ({:.2}x)",
            margins.weakest_fire,
            margins.weakest_fire / RISE_THRESHOLD_A,
            margins.worst_idle,
            margins.worst_idle / RISE_THRESHOLD_A
        );
        margins
    }

    #[test]
    fn real_static_fire_confirms_with_margin_and_idle_never_does() {
        let m = replay_static_fire(1.0);
        // Weakest 96 counts = 1.83 A; idle at most 0.2 A from its baseline.
        assert!(m.weakest_fire > 1.75 * RISE_THRESHOLD_A, "{m:?}");
        assert!(m.worst_idle < RISE_THRESHOLD_A / 4.0, "{m:?}");
    }

    /// The scale is the datasheet's, unchecked against a known current (about
    /// +-15 %, docs/igniter-sense.md "Uncertainty"). The threshold is fixed in
    /// amperes, so a scale error moves fire and idle alike: reading 15 % low
    /// the weakest fire sample is still 1.5x the threshold, reading 15 % high
    /// idle still stays under a quarter of it.
    #[test]
    fn real_static_fire_holds_for_a_15_percent_scale_error_either_way() {
        let low = replay_static_fire(0.85);
        assert!(low.weakest_fire > 1.5 * RISE_THRESHOLD_A, "{low:?}");
        assert!(low.worst_idle < RISE_THRESHOLD_A / 4.0, "{low:?}");
        let high = replay_static_fire(1.15);
        assert!(high.weakest_fire > 2.0 * RISE_THRESHOLD_A, "{high:?}");
        assert!(high.worst_idle < RISE_THRESHOLD_A / 4.0, "{high:?}");
    }

    #[test]
    fn no_idle_baseline_means_no_confirmation() {
        // Fire before the sense stream had idle samples: an offset reading
        // cannot be told from a firing current.
        let mut c = FireConfirm::default();
        let t = Instant::now();
        c.sample(t, Some(IDLE));
        let attempt = c.fire_evidence(t + MS(100)).unwrap();
        assert_eq!(
            attempt_message(Evidence::IgniterCommand, attempt),
            "Igniter fire attempt: Igniter command sent; no igniter current readings before it, so the current cannot be checked"
        );
        assert_eq!(c.sample(t + MS(200), Some(IDLE + 6.0)), None);
        assert_eq!(c.sample(t + MS(400), Some(IDLE + 6.0)), None);
        let missed = c.expire(t + MS(100) + FIRE_WINDOW + MS(1)).unwrap();
        assert_eq!(
            missed_message(missed),
            "Igniter fire attempted, current not checked: no igniter current readings before the attempt"
        );
    }
}
