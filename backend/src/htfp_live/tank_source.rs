//! One ox-tank pressure source per fire (docs/integration/htfp-live-ingest.md,
//! "Tank pressure source"): the Valve Board PT (`OX_TANK_PRESSURE` from `VB`)
//! when it is present and healthy, else the HTFP tank PT. The two are never
//! summed or averaged; the other stays recorded as a secondary trace.
//!
//! Display and record only. Nothing here feeds overpressure, abort, fill or
//! any other safety decision, and the Valve Board fault note this module
//! takes from `gse/overpressure.rs` is a lock-free store that never waits.
use serde::Serialize;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

/// Selected-source trace (sender `GS`): `[psi, source code]`.
pub const SELECTED_DATA_TYPE: &str = "TANK_PRESSURE_SELECTED_PSI";
/// The fire window, as the DAQ launch file: T0 - 15 s to T0 + 20 s.
pub const PRE_ROLL_MS: i64 = 15_000;
pub const POST_MS: i64 = 20_000;
/// A source is present when its last sample is at most this old.
pub const PRESENT_MS: i64 = 1_000;
/// Before a window, a Valve Board fault this recent disqualifies it.
pub const FAULT_RECENT_MS: i64 = 60_000;
/// The VB PT reads 0-2000 psi: beyond these it is at a rail.
pub const RAIL_LOW_PSI: f32 = -25.0;
pub const RAIL_HIGH_PSI: f32 = 1_990.0;
/// Consecutive railed readings that make the PT railed.
pub const RAIL_SAMPLES: u32 = 5;
/// In a fire window the tank is pressurized: under this for this long, the
/// input is floating (a disconnected input reads about 0).
pub const FLOATING_PSI: f32 = 20.0;
pub const FLOATING_MS: i64 = 1_000;
/// Bit-identical readings for this long (and at least this many) are flat.
pub const FLAT_MS: i64 = 3_000;
pub const FLAT_MIN_SAMPLES: u32 = 10;
/// Selected-trace decimation (the DAQ load-cell display rate).
pub const SELECTED_BIN_MS: i64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ValveBoard,
    Htfp,
    None,
}
impl Source {
    pub fn code(self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::ValveBoard => 1.0,
            Self::Htfp => 2.0,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::ValveBoard => "Valve Board PT",
            Self::Htfp => "HTFP PT",
            Self::None => "none",
        }
    }
}

static BOARD_FAULT_AT: AtomicI64 = AtomicI64::new(i64::MIN);
static BOARD_FAULT_CODE: AtomicU32 = AtomicU32::new(0);

/// A Valve Board tank PT fault report (F invalid, S stale, I implausible).
/// Called from the overpressure WARNING ingress: two relaxed stores, no lock.
pub(crate) fn note_board_fault(code: char) {
    if !"FSI".contains(code) {
        return;
    }
    BOARD_FAULT_CODE.store(code as u32, Ordering::Relaxed);
    BOARD_FAULT_AT.store(
        crate::telemetry_task::procedure_clock::timestamp_ms(),
        Ordering::Relaxed,
    );
}
pub(crate) fn board_fault() -> Option<(i64, char)> {
    let at = BOARD_FAULT_AT.load(Ordering::Relaxed);
    let code = char::from_u32(BOARD_FAULT_CODE.load(Ordering::Relaxed))?;
    (at != i64::MIN).then_some((at, code))
}

fn fault_name(code: char) -> &'static str {
    match code {
        'F' => "invalid (F)",
        'S' => "stale (S)",
        _ => "implausible (I)",
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Choice {
    pub source: Source,
    pub reason: String,
    /// T0 of the fire this choice belongs to (None outside a fire window).
    pub fire_t0_utc_ms: Option<i64>,
    /// The fire window has closed and this is the fire's recorded choice.
    pub fire_final: bool,
    pub valve_board_present: bool,
    pub valve_board_problem: Option<String>,
    pub htfp_present: bool,
    pub htfp_pressure_disabled: bool,
}

#[derive(Clone, Debug)]
struct Fire {
    t0: i64,
    source: Source,
    reason: String,
    closed: bool,
}

#[derive(Default, Debug)]
pub struct Selector {
    vb_last: Option<i64>,
    /// (since, value, samples) of the current run of identical readings.
    vb_run: Option<(i64, f32, u32)>,
    vb_bad: Option<(i64, String)>,
    vb_rail_run: u32,
    vb_low_since: Option<i64>,
    htfp_last: Option<i64>,
    htfp_disabled: bool,
    fire: Option<Fire>,
    last_selected_bin: Option<(Source, i64)>,
    last_choice: Option<Source>,
}

impl Selector {
    /// One Valve Board `OX_TANK_PRESSURE` reading (None: over range/invalid).
    pub fn observe_valve_board(&mut self, now: i64, psi: Option<f32>) {
        self.vb_last = Some(now);
        let Some(psi) = psi.filter(|p| p.is_finite()) else {
            self.vb_bad = Some((now, "Valve Board PT reading invalid or over range".into()));
            self.vb_run = None;
            self.vb_low_since = None;
            return;
        };
        if (RAIL_LOW_PSI..RAIL_HIGH_PSI).contains(&psi) {
            self.vb_rail_run = 0;
        } else {
            self.vb_rail_run += 1;
            if self.vb_rail_run >= RAIL_SAMPLES {
                self.vb_bad = Some((now, format!("Valve Board PT at a rail ({psi:.0} psi)")));
            }
        }
        if psi < FLOATING_PSI {
            self.vb_low_since.get_or_insert(now);
        } else {
            self.vb_low_since = None;
        }
        match &mut self.vb_run {
            Some((since, value, count)) if value.to_bits() == psi.to_bits() => {
                *count += 1;
                if now - *since >= FLAT_MS && *count >= FLAT_MIN_SAMPLES {
                    self.vb_bad = Some((
                        now,
                        format!(
                            "Valve Board PT flat at {psi:.1} psi for {:.1} s",
                            (now - *since) as f64 / 1000.0
                        ),
                    ));
                }
            }
            _ => self.vb_run = Some((now, psi, 1)),
        }
    }

    /// An HTFP batch: whether it carried tank pressure, and the source flag.
    pub fn observe_htfp(&mut self, now: i64, pressure_disabled: bool) {
        self.htfp_last = Some(now);
        self.htfp_disabled = pressure_disabled;
    }

    fn vb_present(&self, now: i64) -> bool {
        self.vb_last.is_some_and(|t| now - t <= PRESENT_MS)
    }
    fn htfp_available(&self, now: i64) -> bool {
        !self.htfp_disabled && self.htfp_last.is_some_and(|t| now - t <= PRESENT_MS)
    }
    /// Why the Valve Board PT is not usable for events at or after `since`.
    fn vb_problem(&self, now: i64, since: i64, fault: Option<(i64, char)>) -> Option<String> {
        self.vb_problem_in(now, since, fault, false)
    }
    /// `in_window`: inside a fire window, where a low reading is floating.
    fn vb_problem_in(
        &self,
        now: i64,
        since: i64,
        fault: Option<(i64, char)>,
        in_window: bool,
    ) -> Option<String> {
        if in_window && let Some(low) = self.vb_low_since.filter(|low| now - low >= FLOATING_MS) {
            return Some(format!(
                "Valve Board PT floating (under {FLOATING_PSI:.0} psi for {:.1} s in the fire window)",
                (now - low) as f64 / 1000.0
            ));
        }
        if let Some((_, code)) = fault.filter(|(at, _)| *at >= since && *at <= now) {
            return Some(format!(
                "Valve Board reported its tank PT {}",
                fault_name(code)
            ));
        }
        if let Some((_, why)) = self.vb_bad.as_ref().filter(|(at, _)| *at >= since) {
            return Some(why.clone());
        }
        (!self.vb_present(now)).then(|| "no Valve Board OX_TANK_PRESSURE in the last 1 s".into())
    }

    fn pick(
        &self,
        now: i64,
        since: i64,
        fault: Option<(i64, char)>,
        in_window: bool,
    ) -> (Source, String) {
        match self.vb_problem_in(now, since, fault, in_window) {
            None => (
                Source::ValveBoard,
                "Valve Board PT present and healthy".into(),
            ),
            Some(problem) if self.htfp_available(now) => {
                (Source::Htfp, format!("{problem}; HTFP PT used"))
            }
            Some(problem) if self.vb_present(now) => (
                Source::ValveBoard,
                format!("{problem}, but no HTFP tank pressure is available"),
            ),
            Some(problem) => (
                Source::None,
                format!(
                    "{problem}; HTFP tank pressure {}",
                    if self.htfp_disabled {
                        "disabled at the source"
                    } else {
                        "not streaming"
                    }
                ),
            ),
        }
    }

    /// The current choice, and an operator message when it changed (the
    /// fire's source was picked or switched, or its window closed).
    pub fn evaluate(&mut self, now: i64, t0: Option<i64>) -> (Choice, Option<String>) {
        self.evaluate_with(now, t0, board_fault())
    }

    /// [`Selector::evaluate`] with the Valve Board's last fault report given.
    pub fn evaluate_with(
        &mut self,
        now: i64,
        t0: Option<i64>,
        fault: Option<(i64, char)>,
    ) -> (Choice, Option<String>) {
        let mut message = None;
        let window = t0.filter(|t0| now >= t0 - PRE_ROLL_MS && now <= t0 + POST_MS);
        if let Some(t0) = window {
            let since_window = t0 - PRE_ROLL_MS;
            let fire = match self.fire.take() {
                // A corrected T0 (the first T+ anchor) is the same fire.
                Some(fire) if !fire.closed || fire.t0 == t0 => Fire { t0, ..fire },
                _ => {
                    let (source, reason) = self.pick(now, now - FAULT_RECENT_MS, fault, true);
                    message = Some(format!(
                        "Fire tank pressure source: {} ({reason}).",
                        source.label()
                    ));
                    Fire {
                        t0,
                        source,
                        reason,
                        closed: false,
                    }
                }
            };
            let mut fire = fire;
            fire.closed = false;
            let problem = self.vb_problem_in(now, since_window, fault, true);
            let switch = match fire.source {
                Source::ValveBoard => problem.is_some() && self.htfp_available(now),
                Source::None => true,
                Source::Htfp => false,
            };
            if switch {
                let (source, reason) = if fire.source == Source::None {
                    self.pick(now, since_window, fault, true)
                } else {
                    (
                        Source::Htfp,
                        format!(
                            "{} at T{:+.1} s; HTFP PT for the rest of this fire",
                            problem.unwrap_or_default(),
                            (now - t0) as f64 / 1000.0
                        ),
                    )
                };
                if source != fire.source {
                    message = Some(format!(
                        "Fire tank pressure source switched to {} ({reason}).",
                        source.label()
                    ));
                    fire.source = source;
                    fire.reason = reason;
                }
            }
            self.fire = Some(fire);
        } else if let Some(fire) = self.fire.as_mut().filter(|f| !f.closed) {
            fire.closed = true;
            message = Some(format!(
                "Fire tank pressure recorded from {} ({}).",
                fire.source.label(),
                fire.reason
            ));
        }
        let (source, reason, fire_t0, fire_final) = match (&self.fire, window) {
            (Some(fire), Some(_)) => (fire.source, fire.reason.clone(), Some(fire.t0), false),
            (Some(fire), None) if fire.closed && t0 == Some(fire.t0) => {
                (fire.source, fire.reason.clone(), Some(fire.t0), true)
            }
            _ => {
                let (source, reason) = self.pick(now, now - FAULT_RECENT_MS, fault, false);
                (source, reason, None, false)
            }
        };
        self.last_choice = Some(source);
        let choice = Choice {
            source,
            reason,
            fire_t0_utc_ms: fire_t0,
            fire_final,
            valve_board_present: self.vb_present(now),
            valve_board_problem: self.vb_problem(now, now - FAULT_RECENT_MS, fault),
            htfp_present: self.htfp_last.is_some_and(|t| now - t <= PRESENT_MS),
            htfp_pressure_disabled: self.htfp_disabled,
        };
        (choice, message)
    }

    /// True when a selected-trace row from `source` at `t_ms` is due
    /// (one per [`SELECTED_BIN_MS`]).
    pub fn selected_due(&mut self, source: Source, t_ms: i64) -> bool {
        let bin = t_ms.div_euclid(SELECTED_BIN_MS);
        if self.last_selected_bin == Some((source, bin)) {
            return false;
        }
        self.last_selected_bin = Some((source, bin));
        true
    }

    /// The source chosen by the last [`Selector::evaluate`].
    pub fn current(&self) -> Source {
        self.last_choice.unwrap_or(Source::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000;

    /// A healthy, noisy Valve Board PT from `from` to `to` every 50 ms.
    fn vb(sel: &mut Selector, from: i64, to: i64) {
        let mut t = from;
        while t <= to {
            sel.observe_valve_board(t, Some(500.0 + ((t / 50) % 3) as f32 * 0.6));
            t += 50;
        }
    }

    #[test]
    fn healthy_valve_board_is_the_fire_source() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        sel.observe_htfp(T0 - 15_000, false);
        let (choice, message) = sel.evaluate_with(T0 - 15_000, Some(T0), None);
        assert_eq!(choice.source, Source::ValveBoard);
        assert_eq!(choice.fire_t0_utc_ms, Some(T0));
        assert!(message.unwrap().contains("Valve Board PT"));
        // Window closes: the fire's record names one source.
        vb(&mut sel, T0 - 14_950, T0 + 20_000);
        let (_, message) = sel.evaluate_with(T0 + 20_001, Some(T0), None);
        assert!(
            message
                .unwrap()
                .starts_with("Fire tank pressure recorded from Valve Board PT")
        );
        let (choice, message) = sel.evaluate_with(T0 + 20_100, Some(T0), None);
        assert!(choice.fire_final && message.is_none());
        assert_eq!(choice.source, Source::ValveBoard);
    }

    #[test]
    fn valve_board_fault_in_the_window_switches_to_htfp_and_latches() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 16_000, T0 - 1_000);
        sel.observe_htfp(T0 - 1_000, false);
        assert_eq!(
            sel.evaluate_with(T0 - 1_000, Some(T0), None).0.source,
            Source::ValveBoard
        );
        // The board reports its PT invalid at T+1 s.
        let fault = Some((T0 + 1_000, 'F'));
        vb(&mut sel, T0 - 950, T0 + 1_000);
        sel.observe_htfp(T0 + 1_000, false);
        let (choice, message) = sel.evaluate_with(T0 + 1_000, Some(T0), fault);
        assert_eq!(choice.source, Source::Htfp);
        assert!(choice.reason.contains("invalid (F)"), "{}", choice.reason);
        assert!(message.unwrap().contains("switched to HTFP PT"));
        // A healthy VB later never switches the fire back.
        vb(&mut sel, T0 + 1_050, T0 + 5_000);
        sel.observe_htfp(T0 + 5_000, false);
        assert_eq!(
            sel.evaluate_with(T0 + 5_000, Some(T0), fault).0.source,
            Source::Htfp
        );
    }

    #[test]
    fn faulted_valve_board_before_the_window_starts_the_fire_on_htfp() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        sel.observe_htfp(T0 - 15_000, false);
        let fault = Some((T0 - 40_000, 'I'));
        let (choice, _) = sel.evaluate_with(T0 - 15_000, Some(T0), fault);
        assert_eq!(choice.source, Source::Htfp);
        // HTFP pressure disabled at the source: the faulted VB is all there is.
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        sel.observe_htfp(T0 - 15_000, true);
        let (choice, _) = sel.evaluate_with(T0 - 15_000, Some(T0), fault);
        assert_eq!(choice.source, Source::ValveBoard);
        assert!(choice.htfp_pressure_disabled);
        assert!(choice.reason.contains("no HTFP tank pressure"));
    }

    #[test]
    fn flat_rail_and_absent_valve_board_are_problems() {
        let mut sel = Selector::default();
        for i in 0..80 {
            sel.observe_valve_board(i * 50, Some(612.5));
        }
        sel.observe_htfp(4_000, false);
        let (choice, _) = sel.evaluate_with(4_000, None, None);
        assert_eq!(choice.source, Source::Htfp);
        assert!(choice.reason.contains("flat"), "{}", choice.reason);

        let mut sel = Selector::default();
        sel.observe_valve_board(0, Some(1_995.0));
        assert!(
            sel.evaluate_with(0, None, None)
                .0
                .valve_board_problem
                .is_none()
        );
        for t in 1..RAIL_SAMPLES as i64 {
            sel.observe_valve_board(t * 50, Some(1_995.0 + t as f32));
        }
        let (choice, _) = sel.evaluate_with(250, None, None);
        assert!(choice.valve_board_problem.unwrap().contains("rail"));
        // A vented reading is fine at rest but floating in a fire window.
        let mut sel = Selector::default();
        for t in 0..30 {
            sel.observe_valve_board(T0 - 3_000 + t * 50, Some(2.0 + (t % 3) as f32));
        }
        sel.observe_htfp(T0 - 1_550, false);
        assert!(
            sel.evaluate_with(T0 - 1_550, None, None)
                .0
                .valve_board_problem
                .is_none()
        );
        let (choice, message) = sel.evaluate_with(T0 - 1_550, Some(T0), None);
        assert_eq!(choice.source, Source::Htfp, "{}", choice.reason);
        assert!(
            message
                .unwrap()
                .starts_with("Fire tank pressure source: HTFP PT")
        );
        let mut sel = Selector::default();
        sel.observe_valve_board(0, None);
        assert!(
            sel.evaluate_with(0, None, None)
                .0
                .valve_board_problem
                .is_some()
        );

        let mut sel = Selector::default();
        let (choice, _) = sel.evaluate_with(10_000, None, None);
        assert_eq!(choice.source, Source::None);
        assert!(choice.reason.contains("not streaming"));
    }

    #[test]
    fn selected_trace_is_decimated_per_source() {
        let mut sel = Selector::default();
        assert!(sel.selected_due(Source::Htfp, 0));
        assert!(!sel.selected_due(Source::Htfp, 19));
        assert!(sel.selected_due(Source::Htfp, 20));
        assert!(sel.selected_due(Source::ValveBoard, 21));
    }
}
