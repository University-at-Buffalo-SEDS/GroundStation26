//! The live adapter of the one chamber pressure source rule
//! (`crate::chamber_source`, docs/integration/htfp-live-ingest.md section
//! 3.1): the DAQ chamber PT (`COMBUSTION_CHAMBER_PRESSURE` from `DAQ`) when it
//! is installed and healthy, else the HTFP chamber PT (`pressure_role`
//! `chamber`), chosen per fire as it happens and latched like the tank
//! source: a fire switches from the DAQ PT to the HTFP PT at most once, never
//! back.
//!
//! Display and record only. The HTFP chamber value never feeds Abort,
//! automatic abort, the DAQ's dead chamber PT check (`chamber_no_signal`),
//! sequencing or any safety task: this module only reads the DAQ's own
//! chamber rows from the live display broadcast and the DAQ's no-signal fault
//! through one lock-free store ([`note_daq_no_signal`]), and nothing reads
//! its choice but the HTFP status, the ingest replies and the operator
//! messages.
use crate::chamber_source::{self as rule, ChamberSource, Health, PressureRole};
use crate::tank_source::{FAULT_LOOKBACK_MS, FIRE_POST_MS, FIRE_PRE_MS};
use serde::Serialize;
use std::sync::atomic::{AtomicI64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Daq,
    Htfp,
    None,
}
impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Daq => "DAQ chamber PT",
            Self::Htfp => "HTFP chamber PT",
            Self::None => "none",
        }
    }
    fn of(choice: &ChamberSource) -> Self {
        match choice.source.as_str() {
            rule::DAQ => Self::Daq,
            rule::HTFP => Self::Htfp,
            _ => Self::None,
        }
    }
}

static DAQ_NO_SIGNAL_AT: AtomicI64 = AtomicI64::new(i64::MIN);

/// The DAQ reported its chamber PT without signal (DAQ_INPUT_HEALTH
/// `chamber_no_signal` active, a chamber PT installed). Called from the DAQ
/// input-health ingress after its own alerting: one relaxed store, no lock.
pub(crate) fn note_daq_no_signal() {
    DAQ_NO_SIGNAL_AT.store(
        crate::telemetry_task::procedure_clock::timestamp_ms(),
        Ordering::Relaxed,
    );
}
pub(crate) fn daq_no_signal() -> Option<i64> {
    let at = DAQ_NO_SIGNAL_AT.load(Ordering::Relaxed);
    (at != i64::MIN).then_some(at)
}

/// The live `chamber_pressure_source`: the rule's fields plus the fire it
/// belongs to and what is streaming now.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Choice {
    #[serde(flatten)]
    pub selected: ChamberSource,
    /// T0 of the fire this choice belongs to (None outside a fire window).
    pub fire_t0_utc_ms: Option<i64>,
    /// The fire window has closed and this is the fire's recorded choice.
    pub fire_final: bool,
    pub daq_present: bool,
    pub htfp_present: bool,
}

impl Choice {
    #[cfg(test)]
    pub fn source(&self) -> Source {
        Source::of(&self.selected)
    }
}

#[derive(Clone, Debug)]
struct Fire {
    t0: i64,
    selected: ChamberSource,
    closed: bool,
}

#[derive(Default, Debug)]
pub struct Selector {
    /// The last DAQ chamber pressure reading (a value or an over-range marker).
    daq_last: Option<i64>,
    /// The station's chamber PT setting as the DAQ rows carry it.
    daq_installed: Option<bool>,
    daq_over_range_at: Option<i64>,
    /// Start of the current run of out-of-nominal range status rows.
    daq_invalid_since: Option<i64>,
    daq_invalid_at: Option<i64>,
    /// Arrival of the last HTFP batch carrying chamber pressure.
    htfp_last: Option<i64>,
    htfp_role: PressureRole,
    fire: Option<Fire>,
}

fn present(last: Option<i64>, now: i64) -> bool {
    last.is_some_and(|t| now - t <= rule::ABSENT_MS)
}

impl Selector {
    /// A DAQ `COMBUSTION_CHAMBER_PRESSURE` value (None: not installed or no
    /// reading; ±inf: over range).
    pub fn observe_daq_pressure(&mut self, now: i64, psi: Option<f32>) {
        let Some(psi) = psi.filter(|p| !p.is_nan()) else {
            return;
        };
        self.daq_last = Some(now);
        if psi.is_infinite() {
            self.daq_over_range_at = Some(now);
        }
    }

    /// A DAQ `COMBUSTION_CHAMBER_RANGE_STATUS` value (1: outside the PT's
    /// nominal range); out of range for a whole second is invalid.
    pub fn observe_daq_range_status(&mut self, now: i64, status: Option<f32>) {
        match status {
            Some(s) if s == 1.0 => {
                let since = *self.daq_invalid_since.get_or_insert(now);
                if now - since >= rule::ABSENT_MS {
                    self.daq_invalid_at = Some(now);
                }
            }
            Some(s) if s == 0.0 => self.daq_invalid_since = None,
            _ => {}
        }
    }

    /// A DAQ `COMBUSTION_CHAMBER_PT_INSTALLED` value.
    pub fn observe_daq_installed(&mut self, installed: bool) {
        self.daq_installed = Some(installed);
    }

    /// An HTFP batch arrived with this pressure role.
    pub fn observe_htfp(&mut self, role: PressureRole) {
        self.htfp_role = role;
    }

    /// An HTFP batch recorded `readings` chamber values.
    pub fn observe_htfp_chamber(&mut self, now: i64, readings: usize) {
        if readings > 0 {
            self.htfp_last = Some(now);
        }
    }

    fn htfp_present(&self, now: i64) -> bool {
        self.htfp_role == PressureRole::Chamber && present(self.htfp_last, now)
    }

    /// Both sources' health for problems seen at or after `since`;
    /// `no_signal`: the DAQ's last chamber no-signal report.
    fn health(&self, now: i64, since: i64, no_signal: Option<i64>) -> (Health, Health) {
        let seen = |at: Option<i64>| at.is_some_and(|t| t >= since && t <= now);
        let daq = if self.daq_installed == Some(false) {
            Health::NotInstalled
        } else if !present(self.daq_last, now) {
            Health::Absent
        } else if seen(self.daq_over_range_at) {
            Health::OverRange
        } else if seen(no_signal) {
            Health::NoSignal
        } else if seen(self.daq_invalid_at) {
            Health::Invalid
        } else {
            Health::Healthy
        };
        let htfp = if self.htfp_role != PressureRole::Chamber {
            Health::DisabledAtSource
        } else if !present(self.htfp_last, now) {
            Health::Absent
        } else {
            Health::Healthy
        };
        (daq, htfp)
    }

    fn pick(&self, now: i64, since: i64, no_signal: Option<i64>) -> ChamberSource {
        let (daq, htfp) = self.health(now, since, no_signal);
        rule::choose(daq, htfp)
    }

    /// The current choice, and an operator message when it changed.
    pub fn evaluate(&mut self, now: i64, t0: Option<i64>) -> (Choice, Option<String>) {
        self.evaluate_with(now, t0, daq_no_signal())
    }

    /// [`Selector::evaluate`] with the DAQ's last no-signal report given.
    pub fn evaluate_with(
        &mut self,
        now: i64,
        t0: Option<i64>,
        no_signal: Option<i64>,
    ) -> (Choice, Option<String>) {
        let mut message = None;
        let window = t0.filter(|t0| now >= t0 - FIRE_PRE_MS && now <= t0 + FIRE_POST_MS);
        if let Some(t0) = window {
            let since = t0 - FIRE_PRE_MS - FAULT_LOOKBACK_MS;
            let mut fire = match self.fire.take() {
                // A corrected T0 (the first T+ anchor) is the same fire.
                Some(fire) if !fire.closed || fire.t0 == t0 => Fire { t0, ..fire },
                _ => {
                    let selected = self.pick(now, since, no_signal);
                    message = Some(format!(
                        "Fire chamber pressure source: {} ({}).",
                        Source::of(&selected).label(),
                        selected.reason
                    ));
                    Fire {
                        t0,
                        selected,
                        closed: false,
                    }
                }
            };
            fire.closed = false;
            let now_selected = self.pick(now, since, no_signal);
            let switch = match Source::of(&fire.selected) {
                // Never back: once on the HTFP PT, the fire stays there.
                Source::Htfp => false,
                Source::Daq => Source::of(&now_selected) == Source::Htfp,
                Source::None => Source::of(&now_selected) != Source::None,
            };
            if switch {
                let mut selected = now_selected;
                if Source::of(&fire.selected) == Source::Daq {
                    selected.reason = format!(
                        "{} (from T{:+.1} s, for the rest of this fire)",
                        selected.reason,
                        (now - t0) as f64 / 1000.0
                    );
                }
                message = Some(format!(
                    "Fire chamber pressure source switched to {} ({}).",
                    Source::of(&selected).label(),
                    selected.reason
                ));
                fire.selected = selected;
            } else if Source::of(&fire.selected) == Source::of(&now_selected)
                && Source::of(&fire.selected) == Source::Daq
            {
                // Still on the DAQ PT (healthy or suspect): how it looks now.
                fire.selected = now_selected;
            } else {
                // Latched: keep the source and its reason, show both now.
                fire.selected.daq = now_selected.daq;
                fire.selected.htfp = now_selected.htfp;
            }
            self.fire = Some(fire);
        } else if let Some(fire) = self.fire.as_mut().filter(|f| !f.closed) {
            fire.closed = true;
            message = Some(format!(
                "Fire chamber pressure recorded from {} ({}).",
                Source::of(&fire.selected).label(),
                fire.selected.reason
            ));
        }
        let (selected, fire_t0, fire_final) = match (&self.fire, window) {
            (Some(fire), Some(_)) => (fire.selected.clone(), Some(fire.t0), false),
            (Some(fire), None) if fire.closed && t0 == Some(fire.t0) => {
                (fire.selected.clone(), Some(fire.t0), true)
            }
            _ => (
                self.pick(now, now - FAULT_LOOKBACK_MS, no_signal),
                None,
                false,
            ),
        };
        let choice = Choice {
            selected,
            fire_t0_utc_ms: fire_t0,
            fire_final,
            daq_present: present(self.daq_last, now),
            htfp_present: self.htfp_present(now),
        };
        (choice, message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000;

    /// A DAQ chamber PT reading every 20 ms from `from` to `to`.
    fn daq(sel: &mut Selector, from: i64, to: i64) {
        sel.observe_daq_installed(true);
        let mut t = from;
        while t <= to {
            sel.observe_daq_pressure(t, Some(15.0));
            sel.observe_daq_range_status(t, Some(0.0));
            t += 20;
        }
    }

    fn htfp(sel: &mut Selector, now: i64, role: PressureRole) {
        sel.observe_htfp(role);
        sel.observe_htfp_chamber(now, usize::from(role == PressureRole::Chamber) * 100);
    }

    #[test]
    fn a_healthy_daq_pt_is_the_fire_source_and_the_htfp_the_secondary() {
        let mut sel = Selector::default();
        daq(&mut sel, T0 - 16_000, T0 - 15_000);
        htfp(&mut sel, T0 - 15_000, PressureRole::Chamber);
        let (choice, message) = sel.evaluate_with(T0 - 15_000, Some(T0), None);
        assert_eq!(choice.source(), Source::Daq);
        assert_eq!(choice.selected.secondary.as_deref(), Some("htfp"));
        assert!(choice.daq_present && choice.htfp_present);
        assert!(message.unwrap().contains("DAQ chamber PT"));
        // The window closes: the fire's record.
        daq(&mut sel, T0 - 14_980, T0 + 20_000);
        htfp(&mut sel, T0 + 20_000, PressureRole::Chamber);
        let (_, message) = sel.evaluate_with(T0 + 20_001, Some(T0), None);
        assert!(
            message
                .unwrap()
                .starts_with("Fire chamber pressure recorded from DAQ chamber PT")
        );
        let (choice, message) = sel.evaluate_with(T0 + 20_100, Some(T0), None);
        assert!(choice.fire_final && message.is_none());
    }

    #[test]
    fn daq_no_signal_in_the_burn_switches_to_the_htfp_once_never_back() {
        let mut sel = Selector::default();
        daq(&mut sel, T0 - 2_000, T0);
        htfp(&mut sel, T0, PressureRole::Chamber);
        assert_eq!(
            sel.evaluate_with(T0, Some(T0), None).0.source(),
            Source::Daq
        );
        // The DAQ raises chamber_no_signal at T+1.5 s.
        daq(&mut sel, T0 + 20, T0 + 1_500);
        htfp(&mut sel, T0 + 1_500, PressureRole::Chamber);
        let (choice, message) = sel.evaluate_with(T0 + 1_500, Some(T0), Some(T0 + 1_500));
        assert_eq!(choice.source(), Source::Htfp);
        assert_eq!(choice.selected.daq, Health::NoSignal);
        assert_eq!(choice.selected.secondary.as_deref(), Some("daq"));
        assert!(choice.selected.reason.contains("T+1.5 s"));
        assert!(message.unwrap().contains("switched to HTFP chamber PT"));
        // The DAQ looks fine again later: the fire stays on the HTFP PT.
        daq(&mut sel, T0 + 1_520, T0 + 5_000);
        htfp(&mut sel, T0 + 5_000, PressureRole::Chamber);
        let (choice, message) = sel.evaluate_with(T0 + 5_000, Some(T0), None);
        assert_eq!(choice.source(), Source::Htfp);
        assert!(message.is_none());
    }

    #[test]
    fn daq_problems_and_the_htfp_role() {
        // Not installed: the HTFP chamber PT when in the chamber role.
        let mut sel = Selector::default();
        daq(&mut sel, 0, 2_000);
        sel.observe_daq_installed(false);
        htfp(&mut sel, 2_000, PressureRole::Chamber);
        let (choice, _) = sel.evaluate_with(2_000, None, None);
        assert_eq!(
            (choice.source(), choice.selected.daq),
            (Source::Htfp, Health::NotInstalled)
        );
        // The HTFP in the tank role or off is never a chamber candidate.
        for role in [PressureRole::OxTank, PressureRole::Off] {
            htfp(&mut sel, 2_000, role);
            let (choice, _) = sel.evaluate_with(2_000, None, None);
            assert_eq!(choice.source(), Source::None);
            assert_eq!(choice.selected.htfp, Health::DisabledAtSource);
            assert!(!choice.htfp_present);
        }
        // Over range, and out of nominal range for a second.
        let mut sel = Selector::default();
        daq(&mut sel, 0, 1_000);
        sel.observe_daq_pressure(1_000, Some(f32::INFINITY));
        let (choice, _) = sel.evaluate_with(1_000, None, None);
        assert_eq!(choice.selected.daq, Health::OverRange);
        assert!(choice.selected.chamber_pt_suspect, "no HTFP: suspect DAQ");
        let mut sel = Selector::default();
        daq(&mut sel, 0, 1_000);
        for t in (1_000..=2_000).step_by(20) {
            sel.observe_daq_range_status(t, Some(1.0));
            sel.observe_daq_pressure(t, Some(-3.0));
        }
        assert_eq!(
            sel.evaluate_with(2_000, None, None).0.selected.daq,
            Health::Invalid
        );
        // Silent DAQ: absent.
        let (choice, _) = sel.evaluate_with(4_000, None, None);
        assert_eq!(choice.selected.daq, Health::Absent);
        assert!(!choice.daq_present);
    }
}
