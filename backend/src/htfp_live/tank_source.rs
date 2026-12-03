//! The live adapter of the one tank pressure source rule (`crate::tank_source`,
//! docs/integration/htfp-live-ingest.md section 3): the Valve Board PT
//! (`OX_TANK_PRESSURE` from `VB`) when it is present and healthy, else the
//! HTFP tank PT, chosen per fire as it happens and latched: a fire switches
//! from the Valve Board PT to the HTFP PT at most once, never back.
//!
//! Display and record only. Nothing here feeds overpressure, abort, fill or
//! any other safety decision. What this module takes from
//! `gse/overpressure.rs` (the Valve Board fault note and the station's Valve
//! Board PT trust, [`VbTrust`]) is read lock-free and never waits.
use crate::tank_source::{
    self as rule, FAULT_LOOKBACK_MS, FIRE_POST_MS, FIRE_PRE_MS, Health, Phase, TankSource, Tracker,
};
use serde::Serialize;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};

/// Selected-source trace (sender `GS`): `[psi, source code]`.
pub const SELECTED_DATA_TYPE: &str = "TANK_PRESSURE_SELECTED_PSI";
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
    fn of(choice: &TankSource) -> Self {
        match choice.source.as_str() {
            rule::VALVE_BOARD => Self::ValveBoard,
            rule::HTFP => Self::Htfp,
            _ => Self::None,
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

/// The station's Valve Board tank PT trust (`gse/overpressure.rs`,
/// `ox_tank_pt_untrusted_reason`), read lock-free per evaluation. While it is
/// untrusted because the PT is floating, or invalid, implausible or untrusted
/// by the Valve Board itself, the Valve Board PT is not healthy for the fire:
/// `floating`, or `sensor_fault` for the others. Just after a start
/// (`Startup`, about 0 psi) or with no fresh reading (`Stale`, which `absent`
/// covers) it is left to the readings, so a fire start never flips on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VbTrust {
    Startup = 0,
    Trusted = 1,
    Stale = 2,
    Floating = 3,
    Invalid = 4,
    Implausible = 5,
    ValveBoardUntrusted = 6,
}
impl VbTrust {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Trusted,
            2 => Self::Stale,
            3 => Self::Floating,
            4 => Self::Invalid,
            5 => Self::Implausible,
            6 => Self::ValveBoardUntrusted,
            _ => Self::Startup,
        }
    }
    /// The station's `ox_tank_pt_untrusted_reason` value.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Startup => "untrusted_startup",
            Self::Trusted => "trusted",
            Self::Stale => "stale",
            Self::Floating => "floating",
            Self::Invalid => "invalid",
            Self::Implausible => "implausible",
            Self::ValveBoardUntrusted => "valve_board_untrusted",
        }
    }
    /// The readings' class this trust imposes, if any.
    fn floating(self) -> bool {
        self == Self::Floating
    }
    /// A sensor fault this trust imposes.
    fn sensor_fault(self) -> bool {
        matches!(
            self,
            Self::Invalid | Self::Implausible | Self::ValveBoardUntrusted
        )
    }
}
/// The station's trust of the Valve Board tank PT (no lock).
pub(crate) fn vb_trust(state: &crate::state::AppState) -> VbTrust {
    state.gse.overpressure.tank_source_trust()
}

/// The live `tank_pressure_source`: the rule's fields plus the fire it
/// belongs to and what is streaming now.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Choice {
    #[serde(flatten)]
    pub selected: TankSource,
    /// T0 of the fire this choice belongs to (None outside a fire window).
    pub fire_t0_utc_ms: Option<i64>,
    /// The fire window has closed and this is the fire's recorded choice.
    pub fire_final: bool,
    pub valve_board_present: bool,
    pub htfp_present: bool,
}

impl Choice {
    pub fn source(&self) -> Source {
        Source::of(&self.selected)
    }
}

#[derive(Clone, Debug)]
struct Fire {
    t0: i64,
    selected: TankSource,
    closed: bool,
}

#[derive(Default, Debug)]
pub struct Selector {
    vb: Tracker,
    htfp: Tracker,
    /// Arrival of the last HTFP batch carrying tank pressure.
    htfp_arrival: Option<i64>,
    htfp_disabled: bool,
    /// The launch clock's T0 at the last evaluation (judges floating and flat).
    t0: Option<i64>,
    fire: Option<Fire>,
    last_selected_bin: Option<(Source, i64)>,
    last_choice: Option<Source>,
}

impl Selector {
    /// One Valve Board `OX_TANK_PRESSURE` reading (None: over range/invalid).
    pub fn observe_valve_board(&mut self, now: i64, psi: Option<f32>) {
        self.vb
            .observe(now, psi.map(f64::from), Phase::of(now, self.t0));
    }

    /// An HTFP batch arrived; `pressure_disabled` is its source flag.
    pub fn observe_htfp(&mut self, _now: i64, pressure_disabled: bool) {
        self.htfp_disabled = pressure_disabled;
    }

    /// The HTFP tank readings of a batch (sample network UTC ms, psi).
    pub fn observe_htfp_tank(&mut self, now: i64, readings: impl IntoIterator<Item = (i64, f32)>) {
        let mut any = false;
        for (t, psi) in readings {
            self.htfp
                .observe(t, Some(f64::from(psi)), Phase::of(t, self.t0));
            any = true;
        }
        if any {
            self.htfp_arrival = Some(now);
        }
    }

    fn htfp_present(&self, now: i64) -> bool {
        !self.htfp_disabled
            && self
                .htfp_arrival
                .is_some_and(|t| now - t <= rule::ABSENT_MS)
    }

    /// Both sources' health for problems seen at or after `since`, with the
    /// station's Valve Board PT trust now.
    fn health(
        &self,
        now: i64,
        since: i64,
        fault: Option<(i64, char)>,
        trust: VbTrust,
    ) -> (Health, Health) {
        let vb = Health::classify(
            !self.vb.present(now),
            fault.is_some_and(|(at, _)| at >= since && at <= now) || trust.sensor_fault(),
            self.vb
                .problem_since(since)
                .or(trust.floating().then_some(Health::Floating)),
        );
        let htfp = if self.htfp_disabled {
            Health::DisabledAtSource
        } else {
            Health::classify(
                !self.htfp_present(now),
                false,
                self.htfp.problem_since(since),
            )
        };
        (vb, htfp)
    }

    fn pick(&self, now: i64, since: i64, fault: Option<(i64, char)>, trust: VbTrust) -> TankSource {
        let (vb, htfp) = self.health(now, since, fault, trust);
        let mut choice = rule::choose(vb, htfp);
        if trust.sensor_fault() || trust.floating() {
            choice.reason = format!(
                "{} [station Valve Board PT trust: {}]",
                choice.reason,
                trust.reason()
            );
        }
        choice
    }

    /// The current choice, and an operator message when it changed (the
    /// fire's source was picked or switched, or its window closed).
    /// `trust`: the station's Valve Board PT trust ([`vb_trust`]).
    pub fn evaluate(
        &mut self,
        now: i64,
        t0: Option<i64>,
        trust: VbTrust,
    ) -> (Choice, Option<String>) {
        self.evaluate_full(now, t0, board_fault(), trust)
    }

    /// [`Selector::evaluate`] with the Valve Board's last fault report given
    /// and the Valve Board PT trusted (tests).
    #[cfg(test)]
    pub fn evaluate_with(
        &mut self,
        now: i64,
        t0: Option<i64>,
        fault: Option<(i64, char)>,
    ) -> (Choice, Option<String>) {
        self.evaluate_full(now, t0, fault, VbTrust::Trusted)
    }

    /// [`Selector::evaluate`] with the fault report and the trust given.
    pub fn evaluate_full(
        &mut self,
        now: i64,
        t0: Option<i64>,
        fault: Option<(i64, char)>,
        trust: VbTrust,
    ) -> (Choice, Option<String>) {
        self.t0 = t0;
        let mut message = None;
        let window = t0.filter(|t0| now >= t0 - FIRE_PRE_MS && now <= t0 + FIRE_POST_MS);
        if let Some(t0) = window {
            // Faults and reading problems count from 60 s before the window.
            let since = t0 - FIRE_PRE_MS - FAULT_LOOKBACK_MS;
            let mut fire = match self.fire.take() {
                // A corrected T0 (the first T+ anchor) is the same fire.
                Some(fire) if !fire.closed || fire.t0 == t0 => Fire { t0, ..fire },
                _ => {
                    let selected = self.pick(now, since, fault, trust);
                    message = Some(format!(
                        "Fire tank pressure source: {} ({}).",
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
            let now_selected = self.pick(now, since, fault, trust);
            let switch = match Source::of(&fire.selected) {
                // Never back: once on the HTFP PT, the fire stays there.
                Source::Htfp => false,
                Source::ValveBoard => Source::of(&now_selected) == Source::Htfp,
                Source::None => Source::of(&now_selected) != Source::None,
            };
            if switch {
                let mut selected = now_selected;
                if Source::of(&fire.selected) == Source::ValveBoard {
                    selected.reason = format!(
                        "{} (from T{:+.1} s, for the rest of this fire)",
                        selected.reason,
                        (now - t0) as f64 / 1000.0
                    );
                }
                message = Some(format!(
                    "Fire tank pressure source switched to {} ({}).",
                    Source::of(&selected).label(),
                    selected.reason
                ));
                fire.selected = selected;
            } else if Source::of(&fire.selected) == Source::of(&now_selected) {
                // Still on the Valve Board PT (healthy or suspect), or the
                // HTFP's: how each source looks now.
                if Source::of(&fire.selected) == Source::ValveBoard {
                    fire.selected = now_selected;
                } else {
                    fire.selected.valve_board = now_selected.valve_board;
                    fire.selected.htfp = now_selected.htfp;
                }
            } else {
                // Latched on a source that is gone now: keep it, show both.
                fire.selected.valve_board = now_selected.valve_board;
                fire.selected.htfp = now_selected.htfp;
            }
            self.fire = Some(fire);
        } else if let Some(fire) = self.fire.as_mut().filter(|f| !f.closed) {
            fire.closed = true;
            message = Some(format!(
                "Fire tank pressure recorded from {} ({}).",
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
                self.pick(now, now - FAULT_LOOKBACK_MS, fault, trust),
                None,
                false,
            ),
        };
        let choice = Choice {
            selected,
            fire_t0_utc_ms: fire_t0,
            fire_final,
            valve_board_present: self.vb.present(now),
            htfp_present: self.htfp_present(now),
        };
        self.last_choice = Some(choice.source());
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

    /// A streaming HTFP with a healthy tank PT up to `now`.
    fn htfp(sel: &mut Selector, now: i64) {
        sel.observe_htfp(now, false);
        sel.observe_htfp_tank(
            now,
            (now - 100..=now)
                .step_by(10)
                .map(|t| (t, 600.0 + (t % 7) as f32)),
        );
    }

    #[test]
    fn healthy_valve_board_is_the_fire_source() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        htfp(&mut sel, T0 - 15_000);
        let (choice, message) = sel.evaluate_with(T0 - 15_000, Some(T0), None);
        assert_eq!(choice.source(), Source::ValveBoard);
        assert_eq!(choice.fire_t0_utc_ms, Some(T0));
        assert_eq!(choice.selected.secondary.as_deref(), Some("htfp"));
        assert!(!choice.selected.tank_pt_suspect);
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
        assert_eq!(choice.source(), Source::ValveBoard);
    }

    #[test]
    fn valve_board_fault_in_the_window_switches_to_htfp_and_latches() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 16_000, T0 - 1_000);
        htfp(&mut sel, T0 - 1_000);
        assert_eq!(
            sel.evaluate_with(T0 - 1_000, Some(T0), None).0.source(),
            Source::ValveBoard
        );
        // The board reports its PT invalid at T+1 s.
        let fault = Some((T0 + 1_000, 'F'));
        vb(&mut sel, T0 - 950, T0 + 1_000);
        htfp(&mut sel, T0 + 1_000);
        let (choice, message) = sel.evaluate_with(T0 + 1_000, Some(T0), fault);
        assert_eq!(choice.source(), Source::Htfp);
        assert_eq!(choice.selected.valve_board, Health::SensorFault);
        assert!(
            choice.selected.reason.contains("T+1.0 s"),
            "{}",
            choice.selected.reason
        );
        assert!(message.unwrap().contains("switched to HTFP PT"));
        // A healthy VB later never switches the fire back.
        vb(&mut sel, T0 + 1_050, T0 + 5_000);
        htfp(&mut sel, T0 + 5_000);
        assert_eq!(
            sel.evaluate_with(T0 + 5_000, Some(T0), None).0.source(),
            Source::Htfp
        );
    }

    #[test]
    fn faulted_valve_board_before_the_window_starts_the_fire_on_htfp() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        htfp(&mut sel, T0 - 15_000);
        let fault = Some((T0 - 40_000, 'I'));
        let (choice, _) = sel.evaluate_with(T0 - 15_000, Some(T0), fault);
        assert_eq!(choice.source(), Source::Htfp);
        // HTFP pressure disabled at the source: the faulted VB is all there
        // is, used and marked suspect.
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        sel.observe_htfp(T0 - 15_000, true);
        let (choice, _) = sel.evaluate_with(T0 - 15_000, Some(T0), fault);
        assert_eq!(choice.source(), Source::ValveBoard);
        assert_eq!(choice.selected.htfp, Health::DisabledAtSource);
        assert!(choice.selected.tank_pt_suspect);
        assert!(choice.selected.reason.contains("suspect"));
        // The JSON names match the burn report's.
        let json = serde_json::to_value(&choice).unwrap();
        assert_eq!(json["source"], "valve_board");
        assert_eq!(json["htfp"], "disabled_at_source");
        assert_eq!(json["valve_board"], "sensor_fault");
        assert_eq!(json["tank_pt_suspect"], true);
    }

    #[test]
    fn flat_rail_floating_and_absent_valve_board_are_problems() {
        // Bit-identical through T0 for 3 s: flat, only once the burn starts.
        let mut sel = Selector::default();
        sel.evaluate_with(T0 - 3_000, Some(T0), None);
        for i in 0..=40 {
            sel.observe_valve_board(T0 - 3_000 + i * 50, Some(612.5));
        }
        htfp(&mut sel, T0 - 1_000);
        assert_eq!(
            sel.evaluate_with(T0 - 1_000, Some(T0), None).0.source(),
            Source::ValveBoard,
            "repeating itself at rest is not flat"
        );
        for i in 41..=80 {
            sel.observe_valve_board(T0 - 3_000 + i * 50, Some(612.5));
        }
        htfp(&mut sel, T0 + 1_000);
        let (choice, _) = sel.evaluate_with(T0 + 1_000, Some(T0), None);
        assert_eq!(choice.source(), Source::Htfp);
        assert_eq!(choice.selected.valve_board, Health::Flat);

        // Half the readings of a second at a rail: railed.
        let mut sel = Selector::default();
        for i in 0..10 {
            sel.observe_valve_board(i * 50, Some(500.0 + i as f32));
        }
        sel.observe_valve_board(500, Some(1_995.0));
        assert_eq!(
            sel.evaluate_with(500, None, None).0.selected.valve_board,
            Health::Healthy
        );
        for i in 11..=22 {
            sel.observe_valve_board(i * 50, if i % 2 == 0 { None } else { Some(1_995.0) });
        }
        let (choice, _) = sel.evaluate_with(1_100, None, None);
        assert_eq!(choice.selected.valve_board, Health::Railed);

        // A vented reading is fine at rest but floating before T0 in a fire window.
        let mut sel = Selector::default();
        for t in 0..30 {
            sel.observe_valve_board(T0 - 50_000 + t * 50, Some(2.0 + (t % 3) as f32));
        }
        assert_eq!(
            sel.evaluate_with(T0 - 48_550, None, None)
                .0
                .selected
                .valve_board,
            Health::Healthy
        );
        let mut sel = Selector::default();
        sel.evaluate_with(T0 - 3_000, Some(T0), None);
        for t in 0..30 {
            sel.observe_valve_board(T0 - 3_000 + t * 50, Some(2.0 + (t % 3) as f32));
        }
        htfp(&mut sel, T0 - 1_550);
        let (choice, message) = sel.evaluate_with(T0 - 1_550, Some(T0), None);
        assert_eq!(choice.source(), Source::Htfp, "{}", choice.selected.reason);
        assert_eq!(choice.selected.valve_board, Health::Floating);
        assert!(message.unwrap().contains("switched to HTFP PT"));

        // Nothing at all.
        let mut sel = Selector::default();
        let (choice, _) = sel.evaluate_with(10_000, None, None);
        assert_eq!(choice.source(), Source::None);
        assert_eq!(
            (choice.selected.valve_board, choice.selected.htfp),
            (Health::Absent, Health::Absent)
        );
    }

    #[test]
    fn twenty_psi_of_noise_floats_only_before_t0_never_at_rest() {
        // The Valve Board PT's noise: up to ±20 psi, connected or floating.
        let noisy = |t: i64, psi: f32| psi + ((t / 50 * 37).rem_euclid(41) - 20) as f32;
        // A vented tank at rest reads 0 ± 20 psi: healthy, not floating.
        let mut sel = Selector::default();
        for t in (0..3_000).step_by(50) {
            sel.observe_valve_board(t, Some(noisy(t, 0.0)));
        }
        assert_eq!(
            sel.evaluate_with(2_950, None, None).0.selected.valve_board,
            Health::Healthy
        );
        // The full tank with that noise, through the window: healthy.
        let mut sel = Selector::default();
        sel.evaluate_with(T0 - 15_000, Some(T0), None);
        for t in (T0 - 15_000..T0 + 3_000).step_by(50) {
            sel.observe_valve_board(t, Some(noisy(t, 700.0)));
        }
        htfp(&mut sel, T0 + 2_950);
        let (choice, _) = sel.evaluate_with(T0 + 2_950, Some(T0), None);
        assert_eq!(
            choice.source(),
            Source::ValveBoard,
            "{}",
            choice.selected.reason
        );
        assert_eq!(choice.selected.valve_board, Health::Healthy);
        // Floating (0 ± 20 psi) in the window before T0: floating.
        let mut sel = Selector::default();
        sel.evaluate_with(T0 - 15_000, Some(T0), None);
        for t in (T0 - 15_000..T0 - 13_000).step_by(50) {
            sel.observe_valve_board(t, Some(noisy(t, 0.0)));
        }
        htfp(&mut sel, T0 - 13_050);
        let (choice, _) = sel.evaluate_with(T0 - 13_050, Some(T0), None);
        assert_eq!(choice.selected.valve_board, Health::Floating);
        assert_eq!(choice.source(), Source::Htfp);
    }

    #[test]
    fn selected_trace_is_decimated_per_source() {
        let mut sel = Selector::default();
        assert!(sel.selected_due(Source::Htfp, 0));
        assert!(!sel.selected_due(Source::Htfp, 19));
        assert!(sel.selected_due(Source::Htfp, 20));
        assert!(sel.selected_due(Source::ValveBoard, 21));
    }

    /// The station's Valve Board PT trust feeds the Valve Board PT health:
    /// floating, or a sensor fault for invalid, implausible and the Valve
    /// Board's own [U]; a start (about 0 psi) or a stale reading does not.
    #[test]
    fn station_trust_marks_the_valve_board_pt_unhealthy_only_when_not_real() {
        for (trust, health) in [
            (VbTrust::Trusted, Health::Healthy),
            (VbTrust::Startup, Health::Healthy),
            (VbTrust::Stale, Health::Healthy),
            (VbTrust::Floating, Health::Floating),
            (VbTrust::Invalid, Health::SensorFault),
            (VbTrust::Implausible, Health::SensorFault),
            (VbTrust::ValveBoardUntrusted, Health::SensorFault),
        ] {
            let mut sel = Selector::default();
            vb(&mut sel, T0 - 20_000, T0 - 15_000);
            htfp(&mut sel, T0 - 15_000);
            let (choice, message) = sel.evaluate_full(T0 - 15_000, Some(T0), None, trust);
            assert_eq!(choice.selected.valve_board, health, "{trust:?}");
            let expected = if health == Health::Healthy {
                Source::ValveBoard
            } else {
                Source::Htfp
            };
            assert_eq!(choice.source(), expected, "{trust:?}");
            if health != Health::Healthy {
                assert!(
                    choice.selected.reason.contains(trust.reason())
                        && message.unwrap().contains("HTFP PT"),
                    "{trust:?}: {}",
                    choice.selected.reason
                );
                assert_eq!(choice.selected.secondary.as_deref(), Some("valve_board"));
            }
        }
        // No HTFP: the Valve Board PT is used anyway, suspect.
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        let (choice, _) = sel.evaluate_full(T0 - 15_000, Some(T0), None, VbTrust::Floating);
        assert_eq!(choice.source(), Source::ValveBoard);
        assert!(choice.selected.tank_pt_suspect);
        // Outside a fire the same rule is shown, unlatched.
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 70_000, T0 - 60_000);
        htfp(&mut sel, T0 - 60_000);
        let (choice, _) = sel.evaluate_full(T0 - 60_000, None, None, VbTrust::Invalid);
        assert_eq!(choice.source(), Source::Htfp);
        let (choice, _) = sel.evaluate_full(T0 - 60_000, None, None, VbTrust::Trusted);
        assert_eq!(choice.source(), Source::ValveBoard);
    }

    /// A fire on the trusted Valve Board PT switches once to the HTFP PT when
    /// the station stops trusting it in the window, and never back.
    #[test]
    fn losing_station_trust_in_the_fire_window_switches_once() {
        let mut sel = Selector::default();
        vb(&mut sel, T0 - 20_000, T0 - 15_000);
        htfp(&mut sel, T0 - 15_000);
        let (choice, _) = sel.evaluate_full(T0 - 15_000, Some(T0), None, VbTrust::Trusted);
        assert_eq!(choice.source(), Source::ValveBoard);
        vb(&mut sel, T0 - 14_950, T0 - 5_000);
        htfp(&mut sel, T0 - 5_000);
        let (choice, message) = sel.evaluate_full(T0 - 5_000, Some(T0), None, VbTrust::Implausible);
        assert_eq!(choice.source(), Source::Htfp);
        assert!(
            message
                .unwrap()
                .starts_with("Fire tank pressure source switched to HTFP PT")
        );
        vb(&mut sel, T0 - 4_950, T0 - 1_000);
        htfp(&mut sel, T0 - 1_000);
        let (choice, message) = sel.evaluate_full(T0 - 1_000, Some(T0), None, VbTrust::Trusted);
        assert_eq!(choice.source(), Source::Htfp, "never back");
        assert!(message.is_none());
    }

    #[test]
    fn trust_round_trips_through_its_atomic_encoding() {
        for trust in [
            VbTrust::Startup,
            VbTrust::Trusted,
            VbTrust::Stale,
            VbTrust::Floating,
            VbTrust::Invalid,
            VbTrust::Implausible,
            VbTrust::ValveBoardUntrusted,
        ] {
            assert_eq!(VbTrust::from_u8(trust as u8), trust);
        }
        assert_eq!(
            VbTrust::from_u8(0),
            VbTrust::Startup,
            "nothing published yet"
        );
    }
}
