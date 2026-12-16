//! Full fill and dump test supervisor. Pure: no transport, clocks or files.
//!
//! The operator's confirmed Start is the one explicit action that closes Dump
//! and Vent ([`CLOSE_RELIEF`]) and then begins the existing station-run fill.
//! The operator's Open Dump and Vent press is the only other valve request
//! (the station runs it through the existing Cancel fill path). Everything
//! else here observes and records: no timer, threshold or state change ever
//! asks for a valve. The supervisor never arms anything; the station skips the
//! fill's Armed milestone while a test owns the fill.
use crate::{Sample, VALVE_REPORT_FRESH_MS, ValveState};
use serde::{Deserialize, Serialize};

/// The valve requests of the confirmed Start: Vent (1) and Dump (2) closed.
pub const CLOSE_RELIEF: [(usize, bool); 2] = [(1, false), (2, false)];
/// Dump and Vent must both report closed within this long of the Start.
pub const CLOSE_CONFIRM_MS: u64 = 10_000;
/// The fill must begin (the engine in its fill setup) within this long of the
/// closed reports. Covers the fill's own automatic zero before it starts.
pub const FILL_BEGIN_MS: u64 = 60_000;
/// Fill and dump should each take less; past this a warning is shown (only).
pub const PHASE_WARNING_MS: u64 = 20 * 60_000;
/// Pressure at zero this long while the mass stays above the empty threshold:
/// ask the operator (frost or drift). Nothing is sent.
pub const DRIFT_MS: u64 = 2 * 60_000;
/// The capture limit: the run ends as timed out (nothing is sent).
pub const MAX_RUN_MS: u64 = 6 * 3_600_000;
/// Largest gap between empty-rule samples, and from the newest one to now.
pub const SAMPLE_GAP_MS: u64 = 500;
/// One recorded point per this interval for the result plots.
pub const SERIES_INTERVAL_MS: u64 = 1_000;
/// Most recorded points (six hours at one per second).
pub const SERIES_MAX: usize = 21_600;

/// When the tank counts as empty. A station setting; defaults per the design.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EmptyRule {
    /// Fill-source mass at or below this, in the target's sign, against the
    /// fill's own tare.
    pub mass_kg: f32,
    /// Tank pressure at or below this.
    pub pressure_psi: f32,
    /// Both held this long with fresh samples.
    pub hold_ms: u64,
    /// Mass below this (in the target's sign) is a load-cell fault, never
    /// empty: a dead or miswired cell can read large negative values.
    pub fault_mass_kg: f32,
}
impl Default for EmptyRule {
    fn default() -> Self {
        Self {
            mass_kg: 0.10,
            pressure_psi: 5.0,
            hold_ms: 10_000,
            fault_mass_kg: -0.5,
        }
    }
}
impl EmptyRule {
    pub fn validate(&self) -> Result<(), String> {
        if !self.mass_kg.is_finite()
            || !(0.0..=1.0).contains(&self.mass_kg)
            || !self.pressure_psi.is_finite()
            || !(0.0..=50.0).contains(&self.pressure_psi)
            || !(5_000..=120_000).contains(&self.hold_ms)
            || !self.fault_mass_kg.is_finite()
            || !(-5.0..=0.0).contains(&self.fault_mass_kg)
        {
            return Err(
                "Empty rule: mass 0 to 1 kg, pressure 0 to 50 psi, hold 5 to 120 s, fault mass -5 to 0 kg"
                    .into(),
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Dump and Vent close requested; waiting for both closed reports.
    Closing,
    /// Both closed; the station is starting the existing fill.
    StartingFill,
    /// The existing fill runs (or is paused by the operator).
    Filling,
    /// Fill complete and settled, all valves closed. No timeout; never dumps
    /// by itself.
    HoldFull,
    /// Dump and Vent opened (operator press, Cancel, manual Dump or the
    /// existing fault relief); recording until empty.
    Dumping,
    /// An ABORT happened. The test sends nothing and keeps recording.
    AbortedRecording,
    /// Terminal: the empty rule held. Dump and Vent stay open.
    Empty,
    /// Terminal: the operator ended the test during the dump.
    Ended,
    /// Terminal: the operator ended the test before any dump.
    Cancelled,
    /// Terminal: the Start could not complete (the station then opens Dump and Vent once).
    Failed,
    /// Terminal: the six-hour capture limit.
    TimedOut,
    /// Terminal: the station restarted during the run (never resumed).
    Interrupted,
}
impl State {
    pub fn terminal(self) -> bool {
        matches!(
            self,
            Self::Empty
                | Self::Ended
                | Self::Cancelled
                | Self::Failed
                | Self::TimedOut
                | Self::Interrupted
        )
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Closing => "Closing Dump and Vent",
            Self::StartingFill => "Starting fill",
            Self::Filling => "Filling",
            Self::HoldFull => "Holding full",
            Self::Dumping => "Dumping",
            Self::AbortedRecording => "Aborted: recording",
            Self::Empty => "Empty",
            Self::Ended => "Ended",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
            Self::TimedOut => "Timed out",
            Self::Interrupted => "Interrupted",
        }
    }
}

/// What opened Dump and Vent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DumpBy {
    /// The test's Open Dump and Vent press.
    Operator,
    /// Cancel fill (same opening).
    Cancel,
    /// The operator opened Dump by hand at the hold.
    ManualDump,
    /// The existing fault relief of the fill.
    FillFault,
}

/// The fill engine as the supervisor sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineView {
    Idle,
    /// Fill setup, filling, or the fill's mass trim.
    Filling,
    /// The operator (or a failure) paused the fill closed.
    FillPaused,
    /// Cancel: supplies closed, Dump and Vent open (setup or done).
    Relieving,
    /// The existing fault relief (Dump and Vent requested open).
    Fault,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub now_ms: u64,
    pub engine: EngineView,
    /// The station's ABORT latch (operator, automatic or link-loss abort).
    pub abort: bool,
    /// Fill-source mass against the fill's tare, already in the target's
    /// sign. None when unavailable, invalid or reported unhealthy.
    pub mass: Option<Sample>,
    /// Tank pressure. None when unavailable or invalid.
    pub pressure: Option<Sample>,
    pub vent: Option<ValveState>,
    pub dump: Option<ValveState>,
}

/// One-shot messages for the operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Warning(String),
    Info(String),
}

/// Why the readings cannot declare empty right now. Holds the state (nothing
/// is sent) and is shown to the operator.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorFault {
    /// Mass below the rule's fault limit: a load-cell fault, never empty.
    MassBelowLimit { mass_kg: f32, limit_kg: f32 },
    /// The mass stayed bit-identical over a whole hold: a dead input.
    MassFrozen,
    /// The tank pressure stayed bit-identical over a whole hold: a dead or
    /// floating transducer, never empty.
    PressureFrozen,
}
impl SensorFault {
    pub fn text(self) -> String {
        match self {
            Self::MassBelowLimit { mass_kg, limit_kg } => format!(
                "Sensor fault: mass {mass_kg:.2} kg is below the {limit_kg:.2} kg fault limit \
                 (load cell fault). Empty is not declared; recording continues."
            ),
            Self::MassFrozen => "Sensor fault: the mass did not change over the whole hold \
                 (dead input). Empty is not declared; recording continues."
                .into(),
            Self::PressureFrozen => {
                "Sensor fault: the tank pressure did not change over the whole \
                 hold (dead or floating transducer). Empty is not declared; recording continues."
                    .into()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    /// Seconds since the Start.
    pub t_s: u32,
    pub mass_kg: Option<f32>,
    pub pressure_psi: Option<f32>,
}

/// Recorded times and values. Times are the supervisor's clock (ms).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    pub started_ms: u64,
    pub closed_ms: Option<u64>,
    pub fill_started_ms: Option<u64>,
    pub full_ms: Option<u64>,
    pub dump_ms: Option<u64>,
    pub abort_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub mass_at_fill_start_kg: Option<f32>,
    pub mass_at_full_kg: Option<f32>,
    pub pressure_at_full_psi: Option<f32>,
    pub mass_at_dump_kg: Option<f32>,
    pub peak_mass_kg: Option<f32>,
    pub peak_pressure_psi: Option<f32>,
    pub final_mass_kg: Option<f32>,
    pub final_pressure_psi: Option<f32>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Freshness {
    last_at: Option<u64>,
    gap: bool,
}
impl Freshness {
    /// The sample is fresh and no gap above [`SAMPLE_GAP_MS`] has opened
    /// since the previous one.
    fn fresh(&mut self, sample: Option<Sample>, now: u64) -> Option<f32> {
        let Some(sample) = sample.filter(|s| s.value.is_finite() && s.at_ms <= now) else {
            self.gap = true;
            return None;
        };
        if self.last_at.is_none_or(|last| sample.at_ms > last) {
            if self
                .last_at
                .is_some_and(|last| sample.at_ms - last > SAMPLE_GAP_MS)
            {
                self.gap = true;
            }
            self.last_at = Some(sample.at_ms);
        }
        if now - sample.at_ms > SAMPLE_GAP_MS {
            self.gap = true;
            return None;
        }
        Some(sample.value)
    }
    fn take_gap(&mut self) -> bool {
        std::mem::take(&mut self.gap)
    }
}

#[derive(Clone, Debug)]
pub struct Controller {
    state: State,
    state_since: u64,
    target_kg: f32,
    rule: EmptyRule,
    pub timeline: Timeline,
    dump_by: Option<DumpBy>,
    /// The state the ABORT interrupted.
    aborted_from: Option<State>,
    reason: Option<String>,
    fill_warned: bool,
    dump_warned: bool,
    fill_phase_since: Option<u64>,
    mass_fresh: Freshness,
    pressure_fresh: Freshness,
    hold_since: Option<u64>,
    hold_min: f32,
    hold_max: f32,
    hold_pressure_min: f32,
    hold_pressure_max: f32,
    frozen: bool,
    pressure_frozen: bool,
    mass_below_limit: Option<f32>,
    drift_since: Option<u64>,
    drift_prompt: bool,
    mass_available: bool,
    pressure_available: bool,
    last_mass: Option<f32>,
    last_pressure: Option<f32>,
    series: Vec<Point>,
    next_point_ms: u64,
}

fn valve_closed(v: Option<ValveState>, now: u64) -> bool {
    v.is_some_and(|v| !v.open && v.at_ms <= now && now - v.at_ms <= VALVE_REPORT_FRESH_MS)
}
fn valve_open(v: Option<ValveState>, now: u64) -> bool {
    v.is_some_and(|v| v.open && v.at_ms <= now && now - v.at_ms <= VALVE_REPORT_FRESH_MS)
}
fn max_opt(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

impl Controller {
    /// The confirmed Start. The caller has checked the station gates (mode,
    /// idle engine, permissions) and sends [`CLOSE_RELIEF`] on success.
    pub fn start(now_ms: u64, target_kg: f32, rule: EmptyRule) -> Result<Self, String> {
        rule.validate()?;
        if !target_kg.is_finite() || target_kg == 0.0 {
            return Err("Set a nitrous fill target before the fill and dump test".into());
        }
        Ok(Self {
            state: State::Closing,
            state_since: now_ms,
            target_kg,
            rule,
            timeline: Timeline {
                started_ms: now_ms,
                ..Timeline::default()
            },
            dump_by: None,
            aborted_from: None,
            reason: None,
            fill_warned: false,
            dump_warned: false,
            fill_phase_since: None,
            mass_fresh: Freshness::default(),
            pressure_fresh: Freshness::default(),
            hold_since: None,
            hold_min: f32::INFINITY,
            hold_max: f32::NEG_INFINITY,
            hold_pressure_min: f32::INFINITY,
            hold_pressure_max: f32::NEG_INFINITY,
            frozen: false,
            pressure_frozen: false,
            mass_below_limit: None,
            drift_since: None,
            drift_prompt: false,
            mass_available: false,
            pressure_available: false,
            last_mass: None,
            last_pressure: None,
            series: Vec::new(),
            next_point_ms: now_ms,
        })
    }
    pub fn state(&self) -> State {
        self.state
    }
    pub fn state_since_ms(&self) -> u64 {
        self.state_since
    }
    pub fn target_kg(&self) -> f32 {
        self.target_kg
    }
    pub fn rule(&self) -> EmptyRule {
        self.rule
    }
    pub fn dump_by(&self) -> Option<DumpBy> {
        self.dump_by
    }
    pub fn aborted_from(&self) -> Option<State> {
        self.aborted_from
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    pub fn series(&self) -> &[Point] {
        &self.series
    }
    pub fn drift_prompt(&self) -> bool {
        self.drift_prompt
    }
    pub fn mass_available(&self) -> bool {
        self.mass_available
    }
    pub fn pressure_available(&self) -> bool {
        self.pressure_available
    }
    pub fn mass_frozen(&self) -> bool {
        self.frozen
    }
    pub fn pressure_frozen(&self) -> bool {
        self.pressure_frozen
    }
    /// The sensor fault holding the state now, if any (most severe first).
    pub fn sensor_fault(&self) -> Option<SensorFault> {
        if let Some(mass_kg) = self.mass_below_limit {
            return Some(SensorFault::MassBelowLimit {
                mass_kg,
                limit_kg: self.rule.fault_mass_kg,
            });
        }
        if self.frozen {
            return Some(SensorFault::MassFrozen);
        }
        self.pressure_frozen.then_some(SensorFault::PressureFrozen)
    }
    pub fn last_mass(&self) -> Option<f32> {
        self.last_mass
    }
    pub fn last_pressure(&self) -> Option<f32> {
        self.last_pressure
    }
    /// Time held inside the empty rule so far.
    pub fn empty_hold_ms(&self, now: u64) -> u64 {
        self.hold_since.map_or(0, |since| now.saturating_sub(since))
    }
    /// The phase warning is showing (fill or dump past [`PHASE_WARNING_MS`]).
    pub fn phase_warning(&self) -> Option<&'static str> {
        match self.state {
            State::Filling | State::StartingFill if self.fill_warned => {
                Some("The fill has taken more than 20 minutes")
            }
            State::Dumping | State::AbortedRecording if self.dump_warned => {
                Some("The dump has taken more than 20 minutes")
            }
            _ => None,
        }
    }
    /// Average fill rate, start of fill to full (kg/s).
    pub fn fill_rate_kg_s(&self) -> Option<f32> {
        let t = &self.timeline;
        let secs = (t.full_ms? as f64 - t.fill_started_ms? as f64) / 1000.0;
        let gained = t.mass_at_full_kg? - t.mass_at_fill_start_kg.unwrap_or(0.0);
        (secs > 0.0).then(|| (gained as f64 / secs) as f32)
    }
    /// Average dump rate, Dump open to the end (kg/s, positive).
    pub fn dump_rate_kg_s(&self) -> Option<f32> {
        let t = &self.timeline;
        let secs = (t.ended_ms? as f64 - t.dump_ms? as f64) / 1000.0;
        let lost = t.mass_at_dump_kg? - t.final_mass_kg?;
        (secs > 0.0).then(|| (lost as f64 / secs) as f32)
    }

    fn enter(&mut self, state: State, now: u64) {
        self.state = state;
        self.state_since = now;
        self.hold_since = None;
        self.drift_since = None;
        if state.terminal() {
            self.timeline.ended_ms = Some(now);
            self.timeline.final_mass_kg = self.last_mass;
            self.timeline.final_pressure_psi = self.last_pressure;
        }
    }
    fn begin_dump(&mut self, by: DumpBy, now: u64) {
        self.dump_by = Some(by);
        self.timeline.dump_ms = Some(now);
        self.timeline.mass_at_dump_kg = self.last_mass;
        self.dump_warned = false;
        self.drift_prompt = false;
        self.enter(State::Dumping, now);
    }
    fn fail(&mut self, now: u64, reason: &str) -> Vec<Notice> {
        self.reason = Some(reason.into());
        self.enter(State::Failed, now);
        vec![Notice::Warning(format!(
            "Fill and dump test failed: {reason}"
        ))]
    }

    /// The fill's mass trim settled within tolerance with every valve closed.
    /// `mass` is in the target's sign, like [`Observation::mass`].
    pub fn fill_completed(&mut self, now: u64, mass: Option<f32>, pressure: Option<f32>) {
        if self.state != State::Filling {
            return;
        }
        self.timeline.full_ms = Some(now);
        self.timeline.mass_at_full_kg = mass.or(self.last_mass);
        self.timeline.pressure_at_full_psi = pressure.or(self.last_pressure);
        self.enter(State::HoldFull, now);
    }
    /// The station could not start the fill after the closed reports.
    pub fn fill_refused(&mut self, now: u64, reason: &str) -> Vec<Notice> {
        if matches!(self.state, State::Closing | State::StartingFill) {
            self.fail(now, &format!("the fill was not started: {reason}"))
        } else {
            Vec::new()
        }
    }
    /// Whether the operator's Open Dump and Vent press is accepted now.
    pub fn open_dump_refusal(&self) -> Option<&'static str> {
        (self.state != State::HoldFull)
            .then_some("Open Dump and Vent is offered once the fill is complete and holding full")
    }
    /// The station ran the press through the existing Cancel fill path.
    pub fn open_dump(&mut self, now: u64) -> Result<(), &'static str> {
        if let Some(reason) = self.open_dump_refusal() {
            return Err(reason);
        }
        self.begin_dump(DumpBy::Operator, now);
        Ok(())
    }
    /// Why End test is refused now, if it is.
    pub fn end_refusal(&self, engine: EngineView) -> Option<&'static str> {
        match self.state {
            // Only a fill that is actually running blocks End; an engine that
            // stopped by itself (reset, refused) never leaves End stuck.
            State::Filling if engine == EngineView::Filling => {
                Some("Pause or cancel the fill before ending the test")
            }
            // The fill's preparation may already be accepted and would still
            // open the supply after an End: wait until it begins (then Pause
            // or Cancel) or fails (at most 60 s).
            State::StartingFill => Some("The fill is starting; End is offered once it begins"),
            s if s.terminal() => Some("The test has ended"),
            _ => None,
        }
    }
    /// The operator's End test. Sends nothing.
    pub fn end(&mut self, now: u64, engine: EngineView) -> Result<(), &'static str> {
        if let Some(reason) = self.end_refusal(engine) {
            return Err(reason);
        }
        let next = match self.state {
            State::Dumping | State::AbortedRecording => State::Ended,
            _ => State::Cancelled,
        };
        self.reason = Some(if self.drift_prompt {
            "Ended by the operator after pressure reached zero with mass above the threshold".into()
        } else {
            "Ended by the operator".into()
        });
        self.enter(next, now);
        Ok(())
    }
    /// The station restarted: the run is never resumed.
    pub fn interrupt(&mut self, now: u64) {
        if !self.state.terminal() {
            self.reason = Some("The station restarted during the test".into());
            self.enter(State::Interrupted, now);
        }
    }

    /// One station tick. Returns operator notices only; never a valve request.
    pub fn tick(&mut self, obs: Observation) -> Vec<Notice> {
        let now = obs.now_ms;
        if self.state.terminal() {
            return Vec::new();
        }
        let mut notices = Vec::new();
        // Readings (and their freshness) for display, the plots and the rule.
        let mass = self.mass_fresh.fresh(obs.mass, now);
        let pressure = self.pressure_fresh.fresh(obs.pressure, now);
        let mass_gap = self.mass_fresh.take_gap();
        let pressure_gap = self.pressure_fresh.take_gap();
        self.mass_available = mass.is_some();
        self.pressure_available = pressure.is_some();
        if mass.is_some() {
            self.last_mass = mass;
        }
        if pressure.is_some() {
            self.last_pressure = pressure;
        }
        self.timeline.peak_mass_kg = max_opt(self.timeline.peak_mass_kg, mass);
        self.timeline.peak_pressure_psi = max_opt(self.timeline.peak_pressure_psi, pressure);
        if now >= self.next_point_ms && self.series.len() < SERIES_MAX {
            self.series.push(Point {
                t_s: ((now - self.timeline.started_ms) / 1000) as u32,
                mass_kg: mass,
                pressure_psi: pressure,
            });
            self.next_point_ms = now + SERIES_INTERVAL_MS;
        }

        if now.saturating_sub(self.timeline.started_ms) >= MAX_RUN_MS {
            self.reason = Some("The six-hour capture limit was reached".into());
            self.enter(State::TimedOut, now);
            notices.push(Notice::Warning(
                "Fill and dump test timed out at the six-hour capture limit; nothing was sent"
                    .into(),
            ));
            return notices;
        }
        if obs.abort && self.state != State::AbortedRecording {
            self.aborted_from = Some(self.state);
            self.timeline.abort_ms = Some(now);
            let dumping = self.state == State::Dumping;
            self.enter(State::AbortedRecording, now);
            if !dumping {
                self.dump_warned = false;
            }
            notices.push(Notice::Warning(
                "ABORT: the fill and dump test sends nothing and keeps recording".into(),
            ));
            return notices;
        }

        match self.state {
            State::Closing => {
                if matches!(obs.engine, EngineView::Filling) {
                    self.note_fill_start(now);
                } else if valve_closed(obs.vent, now) && valve_closed(obs.dump, now) {
                    self.timeline.closed_ms = Some(now);
                    self.enter(State::StartingFill, now);
                } else if now - self.state_since >= CLOSE_CONFIRM_MS {
                    notices.extend(self.fail(
                        now,
                        "Dump and Vent did not both report closed within 10 s; the fill was not begun",
                    ));
                }
            }
            State::StartingFill => {
                if matches!(obs.engine, EngineView::Filling) {
                    self.note_fill_start(now);
                } else if now - self.state_since >= FILL_BEGIN_MS {
                    notices.extend(self.fail(now, "the fill did not begin within 60 s"));
                }
            }
            State::Filling => match obs.engine {
                EngineView::Relieving => self.begin_dump(DumpBy::Cancel, now),
                EngineView::Fault => self.begin_dump(DumpBy::FillFault, now),
                _ => {
                    if !self.fill_warned
                        && self
                            .fill_phase_since
                            .is_some_and(|since| now - since >= PHASE_WARNING_MS)
                    {
                        self.fill_warned = true;
                        notices.push(Notice::Warning(
                            "Fill and dump test: the fill has taken more than 20 minutes".into(),
                        ));
                    }
                }
            },
            State::HoldFull => match obs.engine {
                EngineView::Relieving => self.begin_dump(DumpBy::Cancel, now),
                EngineView::Fault => self.begin_dump(DumpBy::FillFault, now),
                EngineView::Filling => self.enter(State::Filling, now),
                _ if valve_open(obs.dump, now) => self.begin_dump(DumpBy::ManualDump, now),
                _ => {}
            },
            State::Dumping | State::AbortedRecording => {
                let since = self
                    .timeline
                    .dump_ms
                    .or(self.timeline.abort_ms)
                    .unwrap_or(now);
                if !self.dump_warned && now.saturating_sub(since) >= PHASE_WARNING_MS {
                    self.dump_warned = true;
                    notices.push(Notice::Warning(
                        "Fill and dump test: the dump has taken more than 20 minutes".into(),
                    ));
                }
                notices.extend(self.evaluate_empty(now, mass, pressure, mass_gap || pressure_gap));
            }
            _ => {}
        }
        notices
    }
    fn note_fill_start(&mut self, now: u64) {
        self.timeline.closed_ms.get_or_insert(now);
        self.timeline.fill_started_ms = Some(now);
        self.timeline.mass_at_fill_start_kg = self.last_mass;
        self.fill_phase_since = Some(now);
        self.enter(State::Filling, now);
    }
    fn evaluate_empty(
        &mut self,
        now: u64,
        mass: Option<f32>,
        pressure: Option<f32>,
        gap: bool,
    ) -> Vec<Notice> {
        let mut notices = Vec::new();
        let (Some(mass), Some(pressure)) = (mass, pressure) else {
            // Stale or invalid data never counts as empty.
            self.hold_since = None;
            self.drift_since = None;
            return notices;
        };
        if mass < self.rule.fault_mass_kg {
            // A large negative mass is a load-cell fault, never empty (with a
            // floating PT near 0 psi it would otherwise look empty).
            self.hold_since = None;
            self.drift_since = None;
            if self.mass_below_limit.is_none() {
                notices.push(Notice::Warning(format!(
                    "Fill and dump test: {}",
                    SensorFault::MassBelowLimit {
                        mass_kg: mass,
                        limit_kg: self.rule.fault_mass_kg,
                    }
                    .text()
                )));
            }
            self.mass_below_limit = Some(mass);
            return notices;
        }
        self.mass_below_limit = None;
        let pressure_zero = pressure <= self.rule.pressure_psi;
        let mass_empty = mass <= self.rule.mass_kg;
        // Drift: pressure at zero for a long time while the mass stays up.
        if pressure_zero && !mass_empty && !gap {
            let since = *self.drift_since.get_or_insert(now);
            if !self.drift_prompt && now - since >= DRIFT_MS {
                self.drift_prompt = true;
                notices.push(Notice::Info(format!(
                    "Pressure zero, mass {mass:.2} kg: End test?"
                )));
            }
        } else {
            self.drift_since = None;
        }
        if gap || !pressure_zero || !mass_empty {
            self.hold_since = None;
            return notices;
        }
        if self.hold_since.is_none() {
            self.hold_since = Some(now);
            self.hold_min = mass;
            self.hold_max = mass;
            self.hold_pressure_min = pressure;
            self.hold_pressure_max = pressure;
        }
        self.hold_min = self.hold_min.min(mass);
        self.hold_max = self.hold_max.max(mass);
        self.hold_pressure_min = self.hold_pressure_min.min(pressure);
        self.hold_pressure_max = self.hold_pressure_max.max(pressure);
        if now - self.hold_since.unwrap_or(now) >= self.rule.hold_ms {
            // A load cell and a pressure transducer always show some noise;
            // an unchanging value over the whole hold is a dead input, never
            // empty.
            let mass_frozen = self.hold_min.to_bits() == self.hold_max.to_bits();
            let pressure_frozen =
                self.hold_pressure_min.to_bits() == self.hold_pressure_max.to_bits();
            if mass_frozen || pressure_frozen {
                self.frozen = mass_frozen;
                self.pressure_frozen = pressure_frozen;
                self.hold_since = None;
                return notices;
            }
            self.frozen = false;
            self.pressure_frozen = false;
            self.reason = Some("Mass and pressure held inside the empty rule".into());
            self.enter(State::Empty, now);
            notices.push(Notice::Info(
                "Fill and dump test: tank empty. Dump and Vent stay open; results saved.".into(),
            ));
        }
        notices
    }
}

#[cfg(test)]
#[path = "fill_dump_tests.rs"]
mod tests;
