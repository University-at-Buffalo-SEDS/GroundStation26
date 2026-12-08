//! "Igniter fired" confirmation: one information notification when an
//! igniter fire was commanded AND the Actuator Board's igniter current sense
//! then rose. Display only: nothing here gates, sequences, aborts or fires.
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
//!   stays far below it; an igniter firing current is amperes (the firmware
//!   simulator models a 2.5 ohm igniter on the 14.8 V pack, ~6 A). Either
//!   polarity counts: the 2026-11-16 static fire read a rise (current IP+ to
//!   IP-, as drawn), but a reworked or rewired sensor may read the other
//!   way. Two consecutive samples reject a single spike.
//! * Window: 16 s from the latest fire evidence (4.25 s sequence delay +
//!   10 s igniter on time + margin). One notification per armed window.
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
}

/// Pairs fire evidence with the current-sense rise. Pure; the caller supplies
/// the clock and raises the notification.
#[derive(Default)]
pub(crate) struct FireConfirm {
    recent: VecDeque<(Instant, f32)>,
    armed: Option<Armed>,
}

impl FireConfirm {
    /// A fire was commanded or reported at `now`.
    pub(crate) fn fire_evidence(&mut self, now: Instant) {
        if let Some(armed) = self.armed.as_mut().filter(|armed| now <= armed.until) {
            // Same fire (command, then the AB's report): keep the idle
            // baseline taken before the first evidence.
            armed.until = armed.until.max(now + FIRE_WINDOW);
            return;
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
        });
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
        let armed = self.armed.as_mut()?;
        if at > armed.until {
            self.armed = None;
            return None;
        }
        let baseline = armed.baseline.filter(|_| at >= armed.since)?;
        let rise = (amps - baseline).abs();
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
        let peak = armed.peak;
        self.armed = None;
        Some(peak)
    }
}

/// Operator text for a confirmed fire.
pub(crate) fn message(rise_a: f32) -> String {
    format!("Igniter fired: current rose to {rise_a:.1} A (estimated)")
}

/// Records fire evidence (a command or the AB's igniter-on report).
pub(crate) fn note_fire(state: &crate::state::AppState) {
    state
        .igniter_sense
        .lock()
        .unwrap()
        .fire
        .fire_evidence(Instant::now());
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
        // A later AB report of the same fire with the current still on: none.
        c.fire_evidence(at);
        assert_eq!(c.sample(at + MS(200), Some(IDLE + 5.9)), None);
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
    fn fire_without_rise_raises_nothing() {
        let mut c = FireConfirm::default();
        let t = idle(&mut c, Instant::now(), &[0.0, 0.1]);
        c.fire_evidence(t);
        let mut at = t;
        for _ in 0..100 {
            at += MS(200);
            assert_eq!(c.sample(at, Some(IDLE + 0.1)), None);
        }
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

    /// The 2026-11-16 static fire as the station recorded it (raw ADC counts,
    /// receive times in ms). The recording opens 144 ms before the Launch
    /// dispatch, so the station's earlier idle stream is stood in for by a
    /// real 2 min idle stretch from the same recording (its noisiest), placed
    /// just before the first fire sample.
    #[test]
    fn real_static_fire_confirms_with_margin_and_idle_never_does() {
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
                        crate::igniter_sense::estimated_amps(counts, None),
                    )
                })
                .collect()
        };
        let (idle, fire) = (rows("idle"), rows("fire"));
        let dispatch = fixture["launch_dispatch_ms"].as_u64().unwrap();
        let idle_end = idle.last().unwrap().0 + 200;
        let start = Instant::now();
        let at = |ms: u64| start + MS(ms);

        // Idle noise: far under the threshold, and fire evidence at any idle
        // moment never confirms.
        let mut levels: Vec<f32> = idle.iter().map(|(_, a)| *a).collect();
        levels.sort_by(f32::total_cmp);
        let median = levels[levels.len() / 2];
        let worst = levels
            .iter()
            .map(|a| (a - median).abs())
            .fold(0.0, f32::max);
        assert!(worst < RISE_THRESHOLD_A / 3.0, "idle noise {worst} A");
        let mut c = FireConfirm::default();
        for (i, (ms, amps)) in idle.iter().enumerate() {
            if i % 25 == 24 {
                c.fire_evidence(at(*ms));
            }
            assert_eq!(c.sample(at(*ms), Some(*amps)), None, "idle {ms} ms");
        }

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
                c.fire_evidence(at(idle_end + dispatch));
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
            "exactly one confirmation: {confirmed:?}"
        );
        let (after_ms, rise) = confirmed[0];
        // Second igniter-on sample, 4.49 s after the dispatch.
        assert!((4_400..4_600).contains(&after_ms), "{after_ms} ms");
        assert_eq!(
            message(rise),
            "Igniter fired: current rose to 3.6 A (estimated)"
        );
        // 25 igniter-on samples (~5 s), the weakest (1.8 A) still 1.8x the
        // threshold.
        assert_eq!(on.len(), 25);
        let weakest = on.iter().copied().fold(f32::INFINITY, f32::min);
        assert!(weakest > 1.75 * RISE_THRESHOLD_A, "weakest {weakest} A");
    }

    #[test]
    fn no_idle_baseline_means_no_confirmation() {
        // Fire before the sense stream had idle samples: an offset reading
        // cannot be told from a firing current.
        let mut c = FireConfirm::default();
        let t = Instant::now();
        c.sample(t, Some(IDLE));
        c.fire_evidence(t + MS(100));
        assert_eq!(c.sample(t + MS(200), Some(IDLE + 6.0)), None);
        assert_eq!(c.sample(t + MS(400), Some(IDLE + 6.0)), None);
    }
}
