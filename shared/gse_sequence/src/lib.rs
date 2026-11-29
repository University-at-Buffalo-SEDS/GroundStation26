//! Deterministic ground-fill sequencing. This crate performs no hardware I/O.
use serde::{Deserialize, Serialize};
pub mod cold_flow;
pub mod fill_resume;
pub mod fill_trim;
pub mod qd_wait;
pub mod qualification;
pub mod turbocharge;

/// Order is pilot, vent, dump, nitrogen, nitrous. Ignition/retraction are never tested.
pub const RELIEVED: [bool; 5] = [false, true, true, false, false];
pub const VALVE_ACK_TIMEOUT_MS: u64 = 5000;
/// Fill-side (umbilical) valve reports confirm a valve for this long after
/// their capture. Boards report every 500 ms; the window rides out reports
/// the gateway drops under load instead of flickering to unconfirmed.
pub const VALVE_REPORT_FRESH_MS: u64 = 5000;
/// Fill-side boards count as recently heard (connectivity) for this long.
pub const FILL_BOARD_RECENT_MS: u64 = 5000;

pub const CLOSED: [bool; 5] = [false; 5];
pub const FILL_READY: [bool; 5] = [false, true, false, false, false];

pub const MAX_NITROGEN_STEPS: usize = 32;
/// Pressure samples the engine needs across the last second before an
/// operator Dump may end at zero. The engine takes one sample per tick and the
/// station ticks every 200 ms, so a full second holds five or six.
pub const DUMP_ZERO_MIN_SAMPLES: usize = 4;
/// Largest gap between those samples (and from the newest to now).
pub const DUMP_ZERO_MAX_GAP_MS: u64 = 500;
/// Every non-safety sequence failure notification starts with this text.
pub const FAILURE_PAUSE_PREFIX: &str = "Sequence paused:";
/// A supply that still reports open after its close deadline is a hazard only
/// while tank pressure climbs; a missing pressure reading counts as climbing.
pub const STUCK_SUPPLY_PRESSURE_RISE_PSI: f32 = 5.0;
/// Operator-facing text for a failure that paused (never dumped) the tank.
pub fn failure_pause_notice(reason: &str) -> String {
    format!("{FAILURE_PAUSE_PREFIX} {reason}. Review and Resume or Cancel.")
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NitrogenStep {
    pub target_psi: f32,
    pub settle_ms: u64,
    pub hold_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Independent cold-flow target. Unset disables automatic cold flow.
    pub cold_flow_target_psi: Option<f32>,
    pub nitrogen_target_psi: f32,
    pub nitrogen_steps: Vec<NitrogenStep>,
    pub fill_overfill_kg: f32,
    pub fill_tolerance_kg: f32,
    pub fill_settle_ms: u64,
    /// Lowest and highest nitrous mass (kg, inclusive, in the target's sign)
    /// that permits plumbing retraction, Launch and a Turbocharge start. Not
    /// relative to the target. Configured nitrous targets must lie inside it.
    pub launch_mass_min_kg: f32,
    pub launch_mass_max_kg: f32,
    /// Explicit additional nitrogen mass allowance, in calibrated kg.
    /// None disables Turbocharge; this is not liquid overfill tolerance.
    pub turbocharge_max_added_mass_kg: Option<f32>,
    /// Closed-tank pressure hysteresis; nitrogen still closes at the exact target.
    pub turbocharge_pressure_deadband_psi: f32,
    pub pressure_step_psi: f32,
    pub pressure_ceiling_psi: Option<f32>,
    pub maximum_zero_offset_psi: Option<f32>,
    pub dry_self_test_confirmed: bool,
    pub grouped_panel: bool,
    /// Tank overpressure relief: at or above this valve-board psi, in every
    /// mode and state before Launch, close both supplies, open dump/vent and
    /// put the Actuator Board in its Abort safe state.
    pub overpressure_relief_psi: f32,
    /// Tank overpressure abort: Actuator Board Abort at once (if not already
    /// sent), open the main (pilot) valve, then Abort.
    pub overpressure_abort_psi: f32,
    /// How long the main (pilot) valve stays open before the Abort.
    pub overpressure_pilot_ms: u64,
    /// Optional physical tank rating; both thresholds must stay below it.
    pub tank_rating_psi: Option<f32>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            cold_flow_target_psi: None,
            nitrogen_target_psi: 500.0,
            nitrogen_steps: Vec::new(),
            fill_overfill_kg: 0.05,
            fill_tolerance_kg: 0.07,
            fill_settle_ms: 3000,
            launch_mass_min_kg: 4.0,
            launch_mass_max_kg: 9.0,
            turbocharge_max_added_mass_kg: None,
            turbocharge_pressure_deadband_psi: 12.0,
            pressure_step_psi: 50.0,
            pressure_ceiling_psi: None,
            maximum_zero_offset_psi: None,
            dry_self_test_confirmed: false,
            grouped_panel: true,
            overpressure_relief_psi: 850.0,
            overpressure_abort_psi: 950.0,
            overpressure_pilot_ms: 3000,
            tank_rating_psi: None,
        }
    }
}
impl Config {
    pub fn validate_overpressure(&self) -> Result<(), String> {
        let relief = self.overpressure_relief_psi;
        let abort = self.overpressure_abort_psi;
        if !relief.is_finite() || !abort.is_finite() || relief <= 0.0 || relief >= abort {
            return Err("Overpressure relief must be finite, positive and below the overpressure abort pressure".into());
        }
        if !(500..=10_000).contains(&self.overpressure_pilot_ms) {
            return Err("Overpressure main-valve opening must be 0.5 to 10 seconds".into());
        }
        match self.tank_rating_psi {
            Some(rating) if !rating.is_finite() || rating <= 0.0 => {
                Err("Tank rating must be finite and positive, or unset".into())
            }
            Some(rating) if abort >= rating => Err(
                "Overpressure relief and abort pressures must both be below the tank rating".into(),
            ),
            _ => Ok(()),
        }
    }
    pub fn validate_turbocharge_deadband(&self) -> Result<(), String> {
        let band = self.turbocharge_pressure_deadband_psi;
        if !band.is_finite() || !(8.0..=16.0).contains(&band) {
            return Err("Turbocharge pressure deadband must be between 8 and 16 psi".into());
        }
        Ok(())
    }
    pub fn nitrogen_target_psi(&self) -> f32 {
        self.nitrogen_steps
            .last()
            .map_or(self.nitrogen_target_psi, |step| step.target_psi)
    }
    pub fn nitrogen_plan(&self) -> Result<Vec<NitrogenStep>, String> {
        let steps = if self.nitrogen_steps.is_empty() {
            if !self.nitrogen_target_psi.is_finite()
                || self.nitrogen_target_psi <= 0.0
                || !self.pressure_step_psi.is_finite()
                || self.pressure_step_psi <= 0.0
            {
                return Err("Nitrogen target and step must be finite and positive".into());
            }
            let count = (self.nitrogen_target_psi / self.pressure_step_psi).ceil();
            if !count.is_finite() || count > MAX_NITROGEN_STEPS as f32 {
                return Err("Nitrogen test supports at most 32 steps".into());
            }
            (1..=count as usize)
                .map(|index| NitrogenStep {
                    target_psi: (index as f32 * self.pressure_step_psi)
                        .min(self.nitrogen_target_psi),
                    settle_ms: 2000,
                    hold_ms: 5000,
                })
                .collect()
        } else {
            self.nitrogen_steps.clone()
        };
        if steps.is_empty() || steps.len() > MAX_NITROGEN_STEPS {
            return Err("Configure 1 to 32 nitrogen steps".into());
        }
        let mut previous = 0.0;
        let mut total = 0u64;
        for step in &steps {
            if !step.target_psi.is_finite()
                || step.target_psi <= previous
                || !(1000..=600000).contains(&step.settle_ms)
                || !(1000..=600000).contains(&step.hold_ms)
            {
                return Err(
                    "Nitrogen targets must ascend; settle and hold waits must be 1 to 600 seconds"
                        .into(),
                );
            }
            previous = step.target_psi;
            total = total
                .saturating_add(step.settle_ms)
                .saturating_add(step.hold_ms);
        }
        if total > 3_600_000 {
            return Err("Nitrogen settle/hold waits must total at most 1 hour".into());
        }
        Ok(steps)
    }
    pub fn validate_fill_trim(&self) -> Result<(), String> {
        if !self.fill_overfill_kg.is_finite()
            || !(0.0..=0.1).contains(&self.fill_overfill_kg)
            || !self.fill_tolerance_kg.is_finite()
            || self.fill_tolerance_kg <= 0.0
            || self.fill_tolerance_kg > 0.07
            || !(1000..=600000).contains(&self.fill_settle_ms)
        {
            return Err("Fill overshoot must be 0 to 0.1 kg, tolerance above 0 and at most 0.07 kg, and settling 1 to 600 seconds".into());
        }
        Ok(())
    }
    pub fn validate_launch_mass_window(&self) -> Result<(), String> {
        let (min, max) = (self.launch_mass_min_kg, self.launch_mass_max_kg);
        if !min.is_finite() || !max.is_finite() || min <= 0.0 || min >= max {
            return Err("Launch mass window must be finite, with a minimum above 0 kg and below the maximum".into());
        }
        Ok(())
    }
    /// Nitrous mass that permits Launch. A negative target means the load cell
    /// reads reversed, so the mass is compared in the target's sign.
    // Safety catalog (About safety): launch-mass-window. Keep backend/src/safety_catalog_rules.rs in step.
    pub fn launch_mass_ready(&self, mass_kg: f32, target_kg: f32) -> bool {
        self.validate_launch_mass_window().is_ok()
            && mass_kg.is_finite()
            && target_kg.is_finite()
            && target_kg != 0.0
            && (self.launch_mass_min_kg..=self.launch_mass_max_kg)
                .contains(&(mass_kg * target_kg.signum()))
    }

    pub fn pressure_limit(&self, target: f32, margin: f32) -> Result<f32, String> {
        let limit = target + margin;
        if !target.is_finite() || target <= 0.0 || !limit.is_finite() {
            return Err("Pressure target must be finite and positive".into());
        }
        match self.pressure_ceiling_psi {
            Some(cap) if !cap.is_finite() || cap <= 0.0 => {
                Err("Hardware pressure ceiling must be finite and positive".into())
            }
            Some(cap) => Ok(limit.min(cap)),
            None => Ok(limit),
        }
    }
    /// Incomplete limits may be saved, but cannot enable automatic operations.
    pub fn validate_settings(&self) -> Result<(), String> {
        if self.cold_flow_target_psi.is_some_and(|target| {
            !target.is_finite()
                || target <= 0.0
                || self
                    .pressure_ceiling_psi
                    .is_some_and(|ceiling| !ceiling.is_finite() || target >= ceiling)
        }) {
            return Err("Cold-flow target must be finite, positive and below the configured hardware ceiling, or unset".into());
        }
        self.nitrogen_plan()?;
        self.validate_fill_trim()?;
        self.validate_launch_mass_window()?;
        self.validate_turbocharge_deadband()?;
        self.validate_overpressure()?;
        if self
            .turbocharge_max_added_mass_kg
            .is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            return Err(
                "Turbocharge maximum added nitrogen mass must be finite and positive, or unset"
                    .into(),
            );
        }
        if !self.nitrogen_target_psi.is_finite()
            || !self.pressure_step_psi.is_finite()
            || self.pressure_step_psi <= 0.0
            || self.nitrogen_target_psi <= 0.0
            || self
                .pressure_ceiling_psi
                .is_some_and(|v| !v.is_finite() || v <= 0.0)
            || self
                .maximum_zero_offset_psi
                .is_some_and(|v| !v.is_finite() || v < 0.0)
        {
            return Err("Pressure settings must be finite and nonnegative; target and ceiling must be positive".into());
        }
        if self.maximum_zero_offset_psi.is_some() {
            self.validate()?;
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<(), String> {
        self.nitrogen_plan()?;
        self.validate_fill_trim()?;
        self.validate_launch_mass_window()?;
        let target = self.nitrogen_target_psi();
        let ceiling = self.pressure_limit(target, 100.0)?;
        let zero = self
            .maximum_zero_offset_psi
            .ok_or("Set the maximum acceptable empty-tank PT offset")?;
        if !ceiling.is_finite()
            || !self.pressure_step_psi.is_finite()
            || self.pressure_step_psi <= 0.0
            || !zero.is_finite()
            || !self.nitrogen_target_psi.is_finite()
            || zero < 0.0
            || ceiling <= zero
            || self.nitrogen_target_psi <= 0.0
            || target + zero >= ceiling
        {
            return Err("Target plus zero-offset allowance must be below the pressure ceiling; all limits must be finite and positive".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub value: f32,
    pub at_ms: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct ValveState {
    pub open: bool,
    pub at_ms: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct Inputs {
    pub now_ms: u64,
    pub pressure: Option<Sample>,
    pub valves: [Option<ValveState>; 5],
    pub interlock: bool,
    pub prelaunch: bool,
}

/// Copy-only reporting values. Targets are plans; these do not prove physical valve motion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ValveProgressObservation {
    pub target_open: bool,
    pub raw_readback_open: Option<bool>,
    pub fresh_readback_open: Option<bool>,
    pub readback_age_ms: Option<u64>,
    pub causal_since_ms: u64,
    pub awaiting_dispatch: bool,
    pub awaiting_self_readback: bool,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PressureStepProgressObservation {
    pub target_psi: f32,
    pub settle_ms: u64,
    pub hold_ms: u64,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProgressObservation {
    pub phase: Phase,
    pub phase_since_ms: u64,
    pub phase_elapsed_ms: Option<u64>,
    pub command_since_ms: u64,
    pub self_index: usize,
    pub self_pending_mask: u8,
    pub self_waiting: Option<usize>,
    pub nitrogen_step_index: usize,
    pub nitrogen_step_count: usize,
    pub nitrogen_step: Option<PressureStepProgressObservation>,
    pub valves: [ValveProgressObservation; 5],
    pub fresh_pressure_psi: Option<f32>,
    pub nitrogen_absolute_target_psi: Option<f32>,
    pub pressure_age_ms: Option<u64>,
    pub all_valves_confirmed_by_engine: bool,
    pub hold_samples: usize,
    pub hold_reference_psi: Option<f32>,
    /// The nitrogen test's final hold passed and now holds pressure.
    pub test_hold_passed: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Action {
    StartFill,
    PauseFill,
    CancelFill,
    SelfTest,
    NitrogenTest,
    Turbocharge,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    BaselineSetup,
    Baseline,
    SelfSetup,
    SelfOpen,
    SelfHold,
    SelfClose,
    SelfFinish,
    NitrogenSetup,
    Raising,
    Settling,
    Holding,
    Dumping,
    Passed,
    FillSetup,
    Filling,
    PauseSetup,
    Paused,
    CancelSetup,
    Cancelled,
    Fault,
    Turbocharge,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Baseline {
    pub average_psi: f32,
    pub min_psi: f32,
    pub max_psi: f32,
    pub noise_psi: f32,
    pub samples: usize,
}
impl Baseline {
    pub fn is_zero(&self, value: f32) -> bool {
        value.is_finite() && (value - self.average_psi).abs() <= self.noise_psi.max(0.01)
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub phase: Phase,
    pub message: String,
    pub nitrogen_passed: bool,
    pub nitrogen_overridden: bool,
    pub self_test_locked: bool,
    pub current_step_psi: f32,
    pub baseline: Option<Baseline>,
    pub pressure_psi: Option<f32>,
    pub valves: [Option<bool>; 5],
}
#[derive(Default, Debug)]
pub struct Effects {
    pub valves: Vec<(usize, bool)>,
    pub notification: Option<String>,
}

pub struct Engine {
    pub config: Config,
    /// Test fire keeps the original 0.2 kg resume deadband even after a trim
    /// pause below target (see [`Engine::fill_resume_required`]). The station
    /// sets it from its mode.
    pub legacy_resume_deadband: bool,
    /// The operator, not an automatic fill sequence, controls nitrous flow
    /// (e.g. automatic cutoff disabled). A nitrous overfill then warns and
    /// never dumps; tank overpressure relief is enforced separately.
    pub manual_fill_control: bool,
    overfill_warned: bool,
    /// Supplied from the nitrous fill target before requesting StartFill.
    pub nitrous_target_psi: f32,
    nitrous_session: bool,
    // Captured before a new StartFill changes nitrous_session or phase.
    resume_existing_inventory: bool,
    pub status: Status,
    pub claimed: bool,
    phase_since: u64,
    command_since: u64,
    target: [bool; 5],
    samples: Vec<Sample>,
    self_index: usize,
    testing_valves: bool,
    self_ack_since: [u64; 5],
    self_pending: u8,
    self_waiting: Option<usize>,
    nitrogen_plan: Vec<NitrogenStep>,
    nitrogen_step_index: usize,
    hold_reference: Option<f32>,
    hold_samples: usize,
    /// Test phase interrupted by an operator pause. Only a paused valve
    /// self-test or nitrogen test carries this; fill pauses never do.
    paused_from: Option<Phase>,
    /// Reason a non-safety failure paused this sequence. Cleared only by an
    /// explicit operator request (pause, resume, cancel, start) or a fault.
    failure: Option<String>,
    /// Fresh tank pressure when the current pause began closing.
    pause_reference_psi: Option<f32>,
    /// Nitrogen test result held at pressure for the operator's choice.
    test_hold: Option<TestHold>,
    /// The operator chose Dump: wait (without a deadline) for ~0 psi.
    dump_to_zero: bool,
}
/// The nitrogen test ended at pressure and holds it closed for the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", content = "reason", rename_all = "snake_case")]
pub enum TestHold {
    /// Every hold step passed; the tank holds the top-step pressure.
    Passed,
    /// A leak verdict; pressure is held for a leak search.
    Failed(String),
}
impl TestHold {
    pub fn message(&self) -> String {
        match self {
            Self::Passed => {
                "Nitrogen test passed: holding top-step pressure. Choose Cold flow or Dump.".into()
            }
            Self::Failed(reason) => format!(
                "Nitrogen test failed: {reason}. Holding pressure for leak search. Dump when ready."
            ),
        }
    }
}
/// Which qualification test an operator pause interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PausedTest {
    ValveSelfTest,
    NitrogenTest,
}
fn test_phase(phase: Phase) -> bool {
    matches!(
        phase,
        Phase::BaselineSetup
            | Phase::Baseline
            | Phase::SelfSetup
            | Phase::SelfOpen
            | Phase::SelfHold
            | Phase::SelfClose
            | Phase::SelfFinish
            | Phase::NitrogenSetup
            | Phase::Raising
            | Phase::Settling
            | Phase::Holding
            | Phase::Dumping
    )
}
impl Default for Engine {
    fn default() -> Self {
        Self {
            config: Config::default(),
            legacy_resume_deadband: false,
            manual_fill_control: false,
            overfill_warned: false,
            nitrous_target_psi: 750.0,
            nitrous_session: false,
            resume_existing_inventory: false,
            status: Status {
                phase: Phase::Idle,
                message: "Ready for GSE checkout".into(),
                nitrogen_passed: false,
                nitrogen_overridden: false,
                self_test_locked: false,
                current_step_psi: 0.0,
                baseline: None,
                pressure_psi: None,
                valves: [None; 5],
            },
            claimed: false,
            phase_since: 0,
            command_since: 0,
            target: CLOSED,
            samples: Vec::new(),
            self_index: 0,
            testing_valves: false,
            self_ack_since: [0; 5],
            self_pending: 0,
            self_waiting: None,
            nitrogen_plan: Vec::new(),
            nitrogen_step_index: 0,
            hold_reference: None,
            hold_samples: 0,
            paused_from: None,
            failure: None,
            pause_reference_psi: None,
            test_hold: None,
            dump_to_zero: false,
        }
    }
}
impl Engine {
    /// Establish startup outputs only after the caller verifies live routes,
    /// fresh pressure and the operating interlock. A qualified filled tank is
    /// held closed; an empty checkout opens dump and vent.
    pub fn prepare_startup(&mut self, now_ms: u64, hold_filled: bool) -> Effects {
        self.resume_existing_inventory = false;
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.claimed = true;
        self.testing_valves = false;
        self.nitrous_session = hold_filled;
        self.configure(
            if hold_filled {
                Phase::PauseSetup
            } else {
                Phase::CancelSetup
            },
            if hold_filled { CLOSED } else { RELIEVED },
            now_ms,
            "Confirming startup valve configuration",
        )
    }
    pub fn active(&self) -> bool {
        !matches!(
            self.status.phase,
            Phase::Idle | Phase::Passed | Phase::Cancelled | Phase::Fault
        )
    }
    fn fresh_pressure(input: Inputs) -> Option<f32> {
        input
            .pressure
            .filter(|p| {
                p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2000
            })
            .map(|p| p.value)
    }
    fn fill_entry_pressure_ready(&self, pressure: f32, continuing_inventory: bool) -> bool {
        self.status.baseline.as_ref().is_some_and(|baseline| {
            if continuing_inventory {
                pressure.is_finite()
                    && pressure >= 0.0
                    && self
                        .config
                        .pressure_limit(self.nitrous_target_psi, 50.0)
                        .is_ok_and(|limit| limit > self.nitrous_target_psi && pressure < limit)
            } else {
                baseline.is_zero(pressure)
            }
        })
    }
    pub fn allows(&self, action: Action, input: Inputs) -> bool {
        if action == Action::CancelFill {
            return input.prelaunch;
        }
        if !input.prelaunch || !input.interlock {
            return false;
        }
        if action == Action::PauseFill {
            return matches!(
                self.status.phase,
                Phase::FillSetup | Phase::Filling | Phase::Paused
            ) || test_phase(self.status.phase);
        }
        if self.config.validate().is_err() || Self::fresh_pressure(input).is_none() {
            return false;
        }
        match action {
            Action::SelfTest => {
                !self.active()
                    && !self.status.self_test_locked
                    && self.config.dry_self_test_confirmed
            }
            Action::NitrogenTest => !self.active(),
            Action::StartFill => {
                self.config
                    .pressure_limit(self.nitrous_target_psi, 50.0)
                    .is_ok_and(|limit| limit > self.nitrous_target_psi)
                    && (self.status.nitrogen_passed || self.status.nitrogen_overridden)
                    && self.paused_from.is_none()
                    && matches!(self.status.phase, Phase::Passed | Phase::Paused)
                    && self.fill_entry_pressure_ready(
                        Self::fresh_pressure(input).unwrap(),
                        self.nitrous_session && self.status.phase == Phase::Paused,
                    )
            }
            _ => false,
        }
    }
    fn transition(&mut self, phase: Phase, now: u64, message: &str) {
        if phase != Phase::FillSetup {
            self.resume_existing_inventory = false;
        }
        self.status.phase = phase;
        self.phase_since = now;
        self.status.message = message.into();
    }
    fn configure(&mut self, phase: Phase, desired: [bool; 5], now: u64, message: &str) -> Effects {
        if phase == Phase::PauseSetup && self.status.phase != Phase::PauseSetup {
            self.pause_reference_psi = self.status.pressure_psi;
        }
        self.self_waiting = None;
        self.command_since = now;
        self.target = desired;
        self.transition(phase, now, message);
        if phase == Phase::Fault {
            self.self_pending = 0;
            return Effects {
                valves: [3, 4, 0, 1, 2]
                    .into_iter()
                    .map(|i| (i, desired[i]))
                    .collect(),
                notification: None,
            };
        }
        // Each new target gets fresh board valve confirmation, independent of the
        // cached command. Only one operation is outstanding at a time.
        self.self_pending = 0b11111;
        self.self_ack_since = [now; 5];
        self.next_self_command(now)
    }
    fn self_confirmation_phase(&self) -> bool {
        self.status.phase != Phase::Fault
    }
    fn configure_self(
        &mut self,
        phase: Phase,
        desired: [bool; 5],
        input: Inputs,
        message: &str,
    ) -> Effects {
        self.self_pending = 0;
        self.self_waiting = None;
        for (i, &target) in desired.iter().enumerate() {
            let already_confirmed = input.valves[i].is_some_and(|v| {
                v.open == target
                    && v.at_ms <= input.now_ms
                    && if phase == Phase::BaselineSetup {
                        input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                    } else {
                        self.target[i] == target && v.at_ms >= self.self_ack_since[i]
                    }
            });
            if already_confirmed {
                self.self_ack_since[i] = input.valves[i].unwrap().at_ms;
            } else {
                self.self_pending |= 1 << i;
                self.self_ack_since[i] = input.now_ms;
            }
        }
        self.target = desired;
        self.transition(phase, input.now_ms, message);
        self.next_self_command(input.now_ms)
    }
    fn next_self_command(&mut self, now: u64) -> Effects {
        // Establish safe supply states first; never burst both vent/dump moves.
        let order = [3, 4, 0, 1, 2];
        let next = order
            .into_iter()
            .find(|i| self.self_pending & (1 << i) != 0 && !self.target[*i])
            .or_else(|| {
                order
                    .into_iter()
                    .find(|i| self.self_pending & (1 << i) != 0)
            });
        self.self_waiting = next;
        if let Some(i) = next {
            self.self_pending &= !(1 << i);
            self.self_ack_since[i] = now;
            Effects {
                valves: vec![(i, self.target[i])],
                notification: None,
            }
        } else {
            Effects::default()
        }
    }
    /// Why `action` would be refused now, in operator words; None if allowed.
    pub fn refusal_reason(&self, action: Action, input: Inputs) -> Option<String> {
        self.validate_request(action, input).err()
    }
    fn validate_request(&self, action: Action, input: Inputs) -> Result<(), String> {
        if !self.allows(action, input) {
            if !input.prelaunch {
                return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
            }
            if !input.interlock {
                return Err("GSE action blocked: enable the key/software interlock".into());
            }
            if !matches!(action, Action::PauseFill | Action::CancelFill) {
                self.config.validate()?;
                if action == Action::StartFill {
                    let limit = self.config.pressure_limit(self.nitrous_target_psi, 50.0)?;
                    if limit <= self.nitrous_target_psi {
                        return Err(
                            "Nitrous target must be below the hardware pressure ceiling".into()
                        );
                    }
                }
                if Self::fresh_pressure(input).is_none() {
                    return Err("GSE action blocked: a fresh tank PT sample is required".into());
                }
            }
            // Name the step that is actually missing, in the order the operator
            // works through them, instead of a list of everything that might be.
            match action {
                Action::SelfTest if self.active() => {
                    return Err("Self-test blocked: another GSE sequence is running".into())
                }
                Action::SelfTest if self.status.self_test_locked => {
                    return Err("Self-test blocked: self-test is locked after the fill began".into())
                }
                Action::SelfTest if !self.config.dry_self_test_confirmed => {
                    return Err("Self-test blocked: tick \"Unlock dry valve self-test\" to confirm the gas supplies are isolated".into())
                }
                Action::NitrogenTest if self.active() => {
                    return Err("Nitrogen test blocked: another GSE sequence is running".into())
                }
                Action::StartFill if !(self.status.nitrogen_passed || self.status.nitrogen_overridden) => {
                    return Err("Fill blocked: pass the nitrogen test (or override it) before filling".into())
                }
                Action::StartFill if self.paused_from.is_some() => {
                    return Err("Fill blocked: resume or cancel the paused sequence first".into())
                }
                Action::StartFill if !matches!(self.status.phase, Phase::Passed | Phase::Paused) => {
                    return Err(format!(
                        "Fill blocked: the sequence is {:?}; fill starts after the nitrogen test passes",
                        self.status.phase
                    ))
                }
                Action::StartFill if self.status.baseline.is_none() => {
                    return Err("Fill blocked: no zero baseline; capture the tank baseline first".into())
                }
                Action::StartFill => {
                    return Err(
                        "Fill blocked: tank pressure is not at its zero baseline (vent the tank before a new fill)".into(),
                    )
                }
                _ => {}
            }
            return Err(
                "GSE action blocked: check limits, fresh PT, sequence state and interlocks".into(),
            );
        }
        Ok(())
    }

    /// Side-effect-free admission preview, including all existing engine safety gates.
    pub fn fill_resume_required(
        &self,
        input: Inputs,
        mass: Option<Sample>,
        target_mass_kg: f32,
    ) -> Result<bool, String> {
        self.validate_request(Action::StartFill, input)?;
        // A trim pause below target is resumable once the settled mass is
        // short by more than the fill tolerance. The 0.2 kg deadband exists so
        // a completed fill is not topped up for small losses; applied here it
        // left masses between target - 0.2 kg and target - tolerance paused
        // with no way to resume ("Review and Resume" was a no-op).
        if !self.legacy_resume_deadband && self.failure() == Some(fill_trim::SETTLED_BELOW_TARGET) {
            let required = fill_resume::resume_required(input.now_ms, mass, target_mass_kg)?;
            let short = mass.is_some_and(|m| {
                m.value * target_mass_kg.signum()
                    < target_mass_kg.abs() - self.config.fill_tolerance_kg
            });
            return Ok(required || short);
        }
        fill_resume::resume_required(input.now_ms, mass, target_mass_kg)
    }

    /// Explicit fill admission with the selected calibrated kg sample and configured target.
    /// A no-op never claims the engine, changes phase, or produces valve effects.
    pub fn request_fill(
        &mut self,
        input: Inputs,
        mass: Option<Sample>,
        target_mass_kg: f32,
    ) -> Result<fill_resume::FillStart, String> {
        if !self.fill_resume_required(input, mass, target_mass_kg)? {
            return Ok(fill_resume::FillStart::Noop);
        }
        self.request(Action::StartFill, input)
            .map(fill_resume::FillStart::Started)
    }

    pub fn request(&mut self, action: Action, input: Inputs) -> Result<Effects, String> {
        self.validate_request(action, input)?;
        // An explicit operator request acknowledges an earlier failure pause.
        self.failure = None;
        self.resume_existing_inventory = action == Action::StartFill
            && self.status.phase == Phase::Paused
            && self.nitrous_session;
        if action == Action::PauseFill {
            // Re-pausing an already paused test keeps its resume point.
            if test_phase(self.status.phase) {
                self.paused_from = Some(self.status.phase);
            } else if self.status.phase != Phase::Paused {
                self.paused_from = None;
            }
        } else {
            self.paused_from = None;
        }
        self.claimed = true;
        Ok(match action {
            Action::Turbocharge => {
                return Err("Turbocharge requires its qualified inventory controller".into());
            }
            // Cancel (including from a nitrogen-test hold or its Dump) opens
            // dump and vent and ends the sequence; venting continues.
            Action::CancelFill => {
                self.test_hold = None;
                self.dump_to_zero = false;
                self.status.nitrogen_passed = false;
                self.status.nitrogen_overridden = false;
                self.configure(
                    Phase::CancelSetup,
                    RELIEVED,
                    input.now_ms,
                    "Cancelling: closing supplies and opening dump/vent",
                )
            }
            Action::PauseFill => self.configure(
                Phase::PauseSetup,
                CLOSED,
                input.now_ms,
                "Pausing: closing all valves",
            ),
            Action::StartFill => {
                self.nitrous_session = true;
                self.status.self_test_locked = true;
                self.configure(
                    Phase::FillSetup,
                    FILL_READY,
                    input.now_ms,
                    "Configuring for nitrous fill",
                )
            }
            Action::SelfTest | Action::NitrogenTest => {
                self.nitrous_session = false;
                self.nitrogen_plan = self.config.nitrogen_plan()?;
                self.nitrogen_step_index = 0;
                self.status.nitrogen_passed = false;
                self.status.nitrogen_overridden = false;
                self.status.baseline = None;
                self.testing_valves = action == Action::SelfTest;
                self.config.dry_self_test_confirmed = false;
                if !self.testing_valves {
                    self.status.self_test_locked = true;
                }
                self.samples.clear();
                if self.testing_valves {
                    return Ok(self.configure_self(
                        Phase::BaselineSetup,
                        RELIEVED,
                        input,
                        "Preparing empty-tank pressure calibration",
                    ));
                }
                self.configure(
                    Phase::BaselineSetup,
                    RELIEVED,
                    input.now_ms,
                    "Preparing empty-tank pressure calibration",
                )
            }
        })
    }
    /// A failed qualification is recoverable: stop filling, verify the relief
    /// configuration, and require a new test without globally aborting the vehicle.
    pub fn cancel_failed_test(&mut self, now: u64, message: &str) -> Effects {
        self.paused_from = None;
        self.status.nitrogen_passed = false;
        self.status.nitrogen_overridden = false;
        let mut effects = self.configure(Phase::CancelSetup, RELIEVED, now, message);
        effects.notification = Some(format!(
            "GSE test cancelled: {message}. Verify pressure and correct the cause before repeating the test."
        ));
        effects
    }
    /// The nitrogen test result held at pressure, if any.
    pub fn test_hold(&self) -> Option<&TestHold> {
        self.test_hold.as_ref()
    }
    /// Side-effect-free check of the Dump choice at a nitrogen-test hold.
    pub fn dump_test_hold_check(&self, input: Inputs) -> Result<(), String> {
        if !input.prelaunch {
            return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
        }
        if self.test_hold.is_none() || self.status.phase != Phase::Paused {
            return Err("Dump is offered once the nitrogen test holds pressure".into());
        }
        Ok(())
    }
    /// The operator's Dump choice: open dump and vent (never the main valve)
    /// and keep the same test run until the tank reaches its zero band.
    pub fn dump_test_hold(&mut self, input: Inputs) -> Result<Effects, String> {
        self.dump_test_hold_check(input)?;
        self.failure = None;
        self.dump_to_zero = true;
        self.claimed = true;
        Ok(self.configure(
            Phase::Dumping,
            RELIEVED,
            input.now_ms,
            "Dumping: dump and vent open; ends when the tank reaches its zero-pressure band",
        ))
    }
    /// The operator's Dump choice is venting the held test pressure.
    pub fn dumping_to_zero(&self) -> bool {
        self.dump_to_zero && self.status.phase == Phase::Dumping
    }
    /// End the nitrogen test at pressure: close every valve and hold. A leak
    /// verdict holds for a leak search; a pass offers Cold flow or Dump.
    /// Public for station fixtures; the engine calls it from its own verdicts.
    // Safety catalog (About safety): nitrogen-hold, nitrogen-hold-choice. Keep backend/src/safety_catalog_rules.rs in step.
    pub fn hold_test_pressure(&mut self, now: u64, hold: TestHold) -> Effects {
        let message = hold.message();
        self.paused_from = None;
        self.hold_reference = None;
        self.hold_samples = 0;
        self.status.nitrogen_passed = hold == TestHold::Passed;
        self.status.nitrogen_overridden = false;
        self.failure = match &hold {
            TestHold::Failed(reason) => Some(format!("Nitrogen test failed: {reason}")),
            TestHold::Passed => None,
        };
        self.test_hold = Some(hold);
        let mut effects = self.configure(Phase::PauseSetup, CLOSED, now, &message);
        effects.notification = Some(message);
        effects
    }
    /// Reason the sequence is held in a failure pause, if any.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    /// The supply/pressure ceiling for the current session.
    pub fn session_pressure_limit(&self) -> Result<f32, String> {
        if self.nitrous_session {
            self.config.pressure_limit(self.nitrous_target_psi, 50.0)
        } else {
            self.config
                .pressure_limit(self.config.nitrogen_target_psi(), 100.0)
        }
    }
    /// A non-safety failure never opens vent or dump. Close both supplies
    /// first, then every valve, and hold Paused (fresh board confirmation is
    /// still required) until the operator resumes, cancels or takes manual
    /// control. An operator cancel or an existing fault keeps its relief.
    // Safety catalog (About safety): failure-pause. Keep backend/src/safety_catalog_rules.rs in step.
    pub fn pause_for_failure(&mut self, now: u64, message: &str) -> Effects {
        let from = self.status.phase;
        if matches!(
            from,
            Phase::Idle | Phase::Passed | Phase::Cancelled | Phase::CancelSetup | Phase::Fault
        ) {
            return Effects::default();
        }
        let repeated = from == Phase::PauseSetup && self.failure.as_deref() == Some(message);
        if test_phase(from) || from == Phase::SelfFinish {
            // Infrastructure failures resume from the interrupted test step.
            self.paused_from = Some(from);
        } else if !matches!(from, Phase::PauseSetup | Phase::Paused) {
            self.paused_from = None;
        }
        self.claimed = true;
        self.failure = Some(message.into());
        self.hold_reference = None;
        self.hold_samples = 0;
        let mut effects = self.configure(
            Phase::PauseSetup,
            CLOSED,
            now,
            &format!("{FAILURE_PAUSE_PREFIX} {message}; closing all valves"),
        );
        // Both supplies close at once; the sequenced confirmation still
        // re-commands and confirms each valve individually.
        if effects.valves == [(3, false)] {
            effects.valves.push((4, false));
        }
        if !repeated {
            effects.notification = Some(failure_pause_notice(message));
        }
        effects
    }
    /// Already-closed pause: record the reason once and command nothing.
    fn hold_paused_for_failure(&mut self, message: &str) -> Effects {
        if self.failure.as_deref() == Some(message) {
            return Effects::default();
        }
        self.failure = Some(message.into());
        self.status.message =
            format!("{FAILURE_PAUSE_PREFIX} {message}; holding all valves closed");
        Effects {
            valves: Vec::new(),
            notification: Some(failure_pause_notice(message)),
        }
    }
    fn pause_or_hold_for_failure(&mut self, input: Inputs, message: &str) -> Effects {
        if self.status.phase != Phase::Paused {
            return self.pause_for_failure(input.now_ms, message);
        }
        // Valve supervision continues while the pause holds.
        if self.valve_ack_expired(input) {
            return self.valve_ack_timeout(input);
        }
        self.hold_paused_for_failure(message)
    }
    /// Session ceiling: an automatic sequence relieves; a nitrous overfill
    /// under manual fill control only warns (once per excursion).
    // Safety catalog (About safety): nitrous-overfill, failure-dump. Keep backend/src/safety_catalog_rules.rs in step.
    fn pressure_ceiling_reached(&mut self, now: u64, pressure: f32) -> Effects {
        if !(self.nitrous_session && self.manual_fill_control) {
            return self.fault(now, "Pressure ceiling reached");
        }
        if self.overfill_warned {
            return Effects::default();
        }
        self.overfill_warned = true;
        let message = format!(
            "Nitrous overfill warning: tank pressure {pressure:.0} psi is at the fill limit under manual control; no automatic dump"
        );
        self.status.message = message.clone();
        Effects {
            valves: Vec::new(),
            notification: Some(message),
        }
    }
    pub fn fault(&mut self, now: u64, message: &str) -> Effects {
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.paused_from = None;
        self.status.nitrogen_passed = false;
        self.status.nitrogen_overridden = false;
        let mut effects = self.configure(Phase::Fault, RELIEVED, now, message);
        effects.notification = Some(format!(
            "GSE sequence failed: {message}. Supply close and dump/vent open requested; verify tank pressure."
        ));
        effects
    }
    pub fn manual_override(&mut self) {
        self.resume_existing_inventory = false;
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.claimed = false;
        self.testing_valves = false;
        self.self_pending = 0;
        self.self_waiting = None;
        self.hold_reference = None;
        self.hold_samples = 0;
        self.samples.clear();
        if self.status.phase != Phase::Fault {
            self.status.phase = Phase::Idle;
            self.status.message = "Automation cancelled; manual valve control".into();
        }
    }
    pub fn nitrous_session(&self) -> bool {
        self.nitrous_session
    }
    /// The fill trim closed every valve and verified the settled mass. Hold
    /// Paused with the closed configuration as the engine's own command, so a
    /// paused tick checks the valves against what is actually commanded
    /// instead of the fill's earlier vent/nitrous opening. Each valve's
    /// confirming closed report counts as its acknowledgement.
    pub fn hold_settled_fill(&mut self, input: Inputs, message: &str) {
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.testing_valves = false;
        self.self_pending = 0;
        self.self_waiting = None;
        self.target = CLOSED;
        self.command_since = input.now_ms;
        for (i, valve) in input.valves.iter().enumerate() {
            self.self_ack_since[i] = valve
                .filter(|v| !v.open && v.at_ms <= input.now_ms)
                .map_or(input.now_ms, |v| v.at_ms);
        }
        self.transition(Phase::Paused, input.now_ms, message);
    }
    /// The test an operator pause is closing or holding, if any.
    pub fn paused_test(&self) -> Option<PausedTest> {
        (self.paused_from.is_some()
            && matches!(self.status.phase, Phase::PauseSetup | Phase::Paused))
        .then_some(if self.testing_valves {
            PausedTest::ValveSelfTest
        } else {
            PausedTest::NitrogenTest
        })
    }
    /// Side-effect-free preview of every gate `resume_test` applies.
    pub fn resume_test_check(&self, input: Inputs) -> Result<(), String> {
        if !input.prelaunch {
            return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
        }
        if !input.interlock {
            return Err("GSE action blocked: enable the key/software interlock".into());
        }
        if self.status.phase != Phase::Paused || self.paused_from.is_none() {
            return Err("Only a paused valve self-test or nitrogen test can resume".into());
        }
        self.config.validate()?;
        let pressure = Self::fresh_pressure(input)
            .ok_or("GSE action blocked: a fresh tank PT sample is required")?;
        let limit = self
            .config
            .pressure_limit(self.config.nitrogen_target_psi(), 100.0)?;
        if pressure >= limit {
            return Err("Tank pressure is at the test pressure ceiling".into());
        }
        if !self.confirmed(input) {
            return Err(
                "All five valves must freshly report closed after the pause before resuming".into(),
            );
        }
        Ok(())
    }
    /// Resume a paused test from a safe re-entry point:
    /// - pause during the empty-tank baseline repeats the baseline;
    /// - valve self-test re-checks resting outputs, then re-tests the valve it
    ///   was on (or finishes if every valve was already tested);
    /// - nitrogen test resumes the current pressure step with fresh settle and
    ///   hold timers; if the tank is still at or above that step it goes
    ///   straight to settling, so nitrogen is not reopened. A pause while
    ///   dumping resumes dumping.
    // Safety catalog (About safety): pause-resume-cancel. Keep backend/src/safety_catalog_rules.rs in step.
    pub fn resume_test(&mut self, input: Inputs) -> Result<Effects, String> {
        self.resume_test_check(input)?;
        let from = self.paused_from.take().expect("checked paused test");
        self.failure = None;
        self.claimed = true;
        self.hold_reference = None;
        self.hold_samples = 0;
        if matches!(from, Phase::BaselineSetup | Phase::Baseline) || self.status.baseline.is_none()
        {
            self.samples.clear();
            self.status.baseline = None;
            let message = "Resuming: repeating the empty-tank pressure calibration";
            return Ok(if self.testing_valves {
                self.configure_self(Phase::BaselineSetup, RELIEVED, input, message)
            } else {
                self.configure(Phase::BaselineSetup, RELIEVED, input.now_ms, message)
            });
        }
        if self.testing_valves {
            return Ok(if self.self_index >= 5 || from == Phase::SelfFinish {
                self.configure_self(
                    Phase::SelfFinish,
                    RELIEVED,
                    input,
                    "Resuming: restoring dump and vent to open",
                )
            } else {
                self.configure_self(
                    Phase::SelfSetup,
                    RELIEVED,
                    input,
                    "Resuming: checking resting valve states, then re-testing the current valve",
                )
            });
        }
        if from == Phase::Dumping {
            return Ok(self.configure(
                Phase::Dumping,
                RELIEVED,
                input.now_ms,
                "Resuming: dumping tank before enabling fill",
            ));
        }
        let pressure = Self::fresh_pressure(input).expect("checked fresh pressure");
        let step = self
            .status
            .baseline
            .as_ref()
            .map(|b| b.average_psi + self.status.current_step_psi);
        Ok(if step.is_some_and(|step| pressure >= step) {
            self.configure(
                Phase::Settling,
                CLOSED,
                input.now_ms,
                "Resuming: tank already at the current step; settling before a fresh hold",
            )
        } else {
            self.configure(
                Phase::NitrogenSetup,
                CLOSED,
                input.now_ms,
                "Resuming the current nitrogen pressure step",
            )
        })
    }
    fn nitrogen_step(&self) -> NitrogenStep {
        self.nitrogen_plan
            .get(self.nitrogen_step_index)
            .cloned()
            .unwrap_or(NitrogenStep {
                target_psi: self.status.current_step_psi,
                settle_ms: 2000,
                hold_ms: 5000,
            })
    }
    /// Reads existing engine evidence without advancing its clocks, predicates or outputs.
    pub fn progress_observation(&self, input: Inputs) -> ProgressObservation {
        let self_confirmation = self.self_confirmation_phase();
        ProgressObservation {
            phase: self.status.phase,
            phase_since_ms: self.phase_since,
            phase_elapsed_ms: input.now_ms.checked_sub(self.phase_since),
            command_since_ms: self.command_since,
            self_index: self.self_index,
            self_pending_mask: self.self_pending,
            self_waiting: self.self_waiting,
            nitrogen_step_index: self.nitrogen_step_index,
            nitrogen_step_count: self.nitrogen_plan.len(),
            nitrogen_step: self
                .nitrogen_plan
                .get(self.nitrogen_step_index)
                .map(|step| PressureStepProgressObservation {
                    target_psi: step.target_psi,
                    settle_ms: step.settle_ms,
                    hold_ms: step.hold_ms,
                }),
            valves: std::array::from_fn(|i| {
                let readback = input.valves[i];
                let age = readback.and_then(|v| input.now_ms.checked_sub(v.at_ms));
                ValveProgressObservation {
                    target_open: self.target[i],
                    raw_readback_open: readback.map(|v| v.open),
                    fresh_readback_open: readback
                        .filter(|_| age.is_some_and(|age| age <= 2000))
                        .map(|v| v.open),
                    readback_age_ms: age,
                    causal_since_ms: if self_confirmation {
                        self.self_ack_since[i]
                    } else {
                        self.command_since
                    },
                    awaiting_dispatch: self_confirmation && self.self_pending & (1 << i) != 0,
                    awaiting_self_readback: self_confirmation && self.self_waiting == Some(i),
                }
            }),
            fresh_pressure_psi: Self::fresh_pressure(input),
            nitrogen_absolute_target_psi: if matches!(
                self.status.phase,
                Phase::Raising | Phase::Settling | Phase::Holding
            ) {
                self.status
                    .baseline
                    .as_ref()
                    .map(|b| b.average_psi + self.status.current_step_psi)
                    .filter(|v| v.is_finite())
            } else {
                None
            },
            pressure_age_ms: input
                .pressure
                .and_then(|v| input.now_ms.checked_sub(v.at_ms)),
            all_valves_confirmed_by_engine: self.confirmed(input),
            hold_samples: self.hold_samples,
            hold_reference_psi: self.hold_reference.filter(|value| value.is_finite()),
            test_hold_passed: self.test_hold == Some(TestHold::Passed),
        }
    }
    /// The actual already validated plan, bounded by MAX_NITROGEN_STEPS.
    pub fn progress_nitrogen_plan(&self) -> &[NitrogenStep] {
        &self.nitrogen_plan
    }

    fn confirmed(&self, input: Inputs) -> bool {
        input
            .valves
            .iter()
            .zip(self.target)
            .enumerate()
            .all(|(i, (v, target))| {
                v.is_some_and(|v| {
                    v.open == target
                        && v.at_ms <= input.now_ms
                        && input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                        && v.at_ms
                            >= if self.self_confirmation_phase() {
                                self.self_ack_since[i]
                            } else {
                                self.command_since
                            }
                })
            })
            && (!self.self_confirmation_phase()
                || (self.self_pending == 0 && self.self_waiting.is_none()))
    }
    fn valve_ack_expired(&self, input: Inputs) -> bool {
        input
            .valves
            .iter()
            .zip(self.target)
            .enumerate()
            .any(|(i, (v, target))| {
                // A queued self-test valve gets its own five seconds only after dispatch.
                if self.self_confirmation_phase() && self.self_pending & (1 << i) != 0 {
                    return false;
                }
                let since = if self.self_confirmation_phase() {
                    self.self_ack_since[i]
                } else {
                    self.command_since
                };
                !v.is_some_and(|v| {
                    v.open == target
                        && if self.self_waiting == Some(i) {
                            v.at_ms > since
                        } else {
                            v.at_ms >= since
                        }
                        && v.at_ms <= input.now_ms
                        && input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                }) && input.now_ms.saturating_sub(since) >= VALVE_ACK_TIMEOUT_MS
            })
    }
    // Safety catalog (About safety): stuck-supply. Keep backend/src/safety_catalog_rules.rs in step.
    fn valve_ack_timeout(&mut self, input: Inputs) -> Effects {
        let names = ["Pilot", "Vent", "Dump", "Nitrogen", "Nitrous"];
        let pending: Vec<String> = input
            .valves
            .iter()
            .zip(self.target)
            .enumerate()
            .filter_map(|(i, (observed, target))| {
                let wanted = if target { "open" } else { "closed" };
                let reason = match observed {
                    None => "no report",
                    Some(v) if v.at_ms > input.now_ms || input.now_ms - v.at_ms > 2000 => {
                        "no fresh report"
                    }
                    Some(v)
                        if self.self_waiting == Some(i) && v.at_ms == self.self_ack_since[i] =>
                    {
                        "no post-command report"
                    }
                    Some(v)
                        if v.at_ms
                            < if self.self_confirmation_phase() {
                                self.self_ack_since[i]
                            } else {
                                self.command_since
                            } =>
                    {
                        "no fresh report"
                    }
                    Some(v) if v.open != target => "opposite state reported",
                    _ => return None,
                };
                Some(format!("{} {wanted}: {reason}", names[i]))
            })
            .collect();
        let message = format!(
            "Valve acknowledgement timed out in {:?}: {}",
            self.status.phase,
            pending.join("; ")
        );
        match self.status.phase {
            // An operator cancel is already relieving; keep requesting it.
            Phase::CancelSetup => self.fault(input.now_ms, &message),
            Phase::PauseSetup => {
                let stuck_supply = [3, 4].into_iter().any(|i| {
                    !self.target[i]
                        && self.self_pending & (1 << i) == 0
                        && input.valves[i].is_some_and(|v| {
                            v.open
                                && v.at_ms >= self.self_ack_since[i]
                                && v.at_ms <= input.now_ms
                                && input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                        })
                });
                let climbing = match (Self::fresh_pressure(input), self.pause_reference_psi) {
                    (Some(pressure), Some(reference)) => {
                        pressure >= reference + STUCK_SUPPLY_PRESSURE_RISE_PSI
                    }
                    _ => true,
                };
                if stuck_supply && climbing {
                    return self.fault(
                        input.now_ms,
                        &format!(
                            "{message}; a supply valve is stuck open while tank pressure climbs"
                        ),
                    );
                }
                // Keep closing and keep waiting for fresh confirmation.
                self.pause_for_failure(input.now_ms, &message)
            }
            _ => self.pause_for_failure(input.now_ms, &message),
        }
    }
    fn sample_mean(&self, since: u64) -> Option<f32> {
        let samples: Vec<_> = self.samples.iter().filter(|s| s.at_ms >= since).collect();
        if samples.len() < 3 {
            None
        } else {
            Some(samples.iter().map(|s| s.value as f64).sum::<f64>() as f32 / samples.len() as f32)
        }
    }
    pub fn tick(&mut self, input: Inputs) -> Effects {
        let new_sample = input.pressure.filter(|p| {
            p.value.is_finite() && self.samples.last().is_none_or(|last| p.at_ms > last.at_ms)
        });
        if let Some(sample) = new_sample {
            self.samples.push(sample);
        }
        self.samples
            .retain(|s| input.now_ms.saturating_sub(s.at_ms) <= 15000);
        if self.samples.len() > 2000 {
            self.samples.drain(..self.samples.len() - 2000);
        }
        self.status.pressure_psi = Self::fresh_pressure(input);
        self.status.valves = input.valves.map(|v| v.map(|v| v.open));
        if !self.active() {
            return Effects::default();
        }
        if matches!(
            self.status.phase,
            Phase::CancelSetup | Phase::PauseSetup | Phase::SelfFinish
        ) {
            // A pause that began without fresh pressure takes its reference
            // from the first fresh sample while closing.
            if self.status.phase == Phase::PauseSetup && self.pause_reference_psi.is_none() {
                self.pause_reference_psi = Self::fresh_pressure(input);
            }
            // Closing does not suspend the pressure ceiling.
            if self.status.phase == Phase::PauseSetup
                && let Some(pressure) = Self::fresh_pressure(input)
                && self
                    .session_pressure_limit()
                    .is_ok_and(|limit| pressure >= limit)
            {
                let effects = self.pressure_ceiling_reached(input.now_ms, pressure);
                if self.status.phase == Phase::Fault || effects.notification.is_some() {
                    return effects;
                }
            }
            if self.valve_ack_expired(input) {
                return self.valve_ack_timeout(input);
            }
            if self.self_confirmation_phase()
                && let Some(i) = self.self_waiting
                && input.valves[i].is_some_and(|v| {
                    v.open == self.target[i]
                        && v.at_ms > self.self_ack_since[i]
                        && v.at_ms <= input.now_ms
                        && input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                })
            {
                self.self_waiting = None;
                if self.self_pending != 0 {
                    return self.next_self_command(input.now_ms);
                }
                self.phase_since = input.now_ms;
            }
            if self.confirmed(input) {
                let phase = match self.status.phase {
                    Phase::CancelSetup => Phase::Cancelled,
                    Phase::PauseSetup => Phase::Paused,
                    _ => Phase::Idle,
                };
                self.transition(
                    phase,
                    input.now_ms,
                    if phase == Phase::Idle {
                        "Valve self-test complete: dump and vent open"
                    } else if phase == Phase::Paused && self.paused_from.is_some() {
                        if self.testing_valves {
                            "Valve self-test paused: all valves closed"
                        } else {
                            "Nitrogen test paused: all valves closed"
                        }
                    } else if phase == Phase::Paused && self.failure.is_some() {
                        "Sequence paused after a failure: all valves closed"
                    } else if phase == Phase::Paused {
                        "Fill paused: all valves closed"
                    } else {
                        "Fill cancelled: dump and vent open"
                    },
                );
                if phase == Phase::Paused
                    && let Some(hold) = &self.test_hold
                {
                    self.status.message = hold.message();
                    return Effects {
                        notification: Some(self.status.message.clone()),
                        ..Effects::default()
                    };
                }
                let notification = match (phase, self.failure.as_deref()) {
                    (Phase::Paused, Some(reason)) => {
                        let reason = reason.to_string();
                        self.status.message =
                            format!("{FAILURE_PAUSE_PREFIX} {reason}; all valves closed");
                        failure_pause_notice(&format!("{reason}; all valves are confirmed closed"))
                    }
                    _ => self.status.message.clone(),
                };
                return Effects {
                    notification: Some(notification),
                    ..Effects::default()
                };
            }
            if self.valve_ack_expired(input) {
                return self.valve_ack_timeout(input);
            }
            return Effects::default();
        }
        if !input.prelaunch {
            let mut effects =
                self.fault(input.now_ms, "Prelaunch state lost; supply close requested");
            effects.valves.retain(|(index, _)| *index >= 3);
            effects.notification = Some(
                "GSE automation stopped: vehicle left prelaunch state. Supply close requested."
                    .into(),
            );
            return effects;
        }
        if !input.interlock {
            return self.fault(input.now_ms, "Interlock lost");
        }
        let Some(pressure) = Self::fresh_pressure(input) else {
            return self
                .pause_or_hold_for_failure(input, "Tank pressure is missing, invalid or stale");
        };
        let Ok(limit) = self.session_pressure_limit() else {
            return self.pause_or_hold_for_failure(input, "Pressure limit settings are invalid");
        };
        if pressure >= limit {
            let effects = self.pressure_ceiling_reached(input.now_ms, pressure);
            if self.status.phase == Phase::Fault || effects.notification.is_some() {
                return effects;
            }
        } else {
            self.overfill_warned = false;
        }
        let setup = matches!(
            self.status.phase,
            Phase::BaselineSetup
                | Phase::SelfSetup
                | Phase::SelfOpen
                | Phase::SelfClose
                | Phase::NitrogenSetup
                | Phase::FillSetup
        );
        let awaiting_valves = setup
            || matches!(
                self.status.phase,
                Phase::Raising
                    | Phase::Settling
                    | Phase::Holding
                    | Phase::Dumping
                    | Phase::Filling
                    | Phase::Paused
            );
        if awaiting_valves && self.valve_ack_expired(input) {
            return self.valve_ack_timeout(input);
        }
        if self.self_confirmation_phase()
            && let Some(i) = self.self_waiting
            && input.valves[i].is_some_and(|v| {
                v.open == self.target[i]
                    && v.at_ms > self.self_ack_since[i]
                    && v.at_ms <= input.now_ms
            })
        {
            self.self_waiting = None;
            if self.self_pending != 0 {
                return self.next_self_command(input.now_ms);
            }
            self.phase_since = input.now_ms;
        }
        let elapsed = input.now_ms.saturating_sub(self.phase_since);
        match self.status.phase {
            Phase::BaselineSetup if self.confirmed(input) => {
                self.samples.clear();
                self.transition(
                    Phase::Baseline,
                    input.now_ms,
                    "Sampling empty-tank PT noise for 5 seconds",
                );
            }
            Phase::Baseline if elapsed >= 5000 => {
                if self.samples.len() < 10 {
                    return self.cancel_failed_test(
                        input.now_ms,
                        "Too few pressure samples for noise calibration",
                    );
                }
                let min = self
                    .samples
                    .iter()
                    .map(|s| s.value)
                    .fold(f32::INFINITY, f32::min);
                let max = self
                    .samples
                    .iter()
                    .map(|s| s.value)
                    .fold(f32::NEG_INFINITY, f32::max);
                let average = self.samples.iter().map(|s| s.value as f64).sum::<f64>() as f32
                    / self.samples.len() as f32;
                if self
                    .config
                    .maximum_zero_offset_psi
                    .is_none_or(|bound| min.abs().max(max.abs()) > bound)
                {
                    return self.fault(
                        input.now_ms,
                        "Empty-tank pressure exceeds the allowed zero offset",
                    );
                }
                self.status.baseline = Some(Baseline {
                    average_psi: average,
                    min_psi: min,
                    max_psi: max,
                    noise_psi: (average - min).max(max - average),
                    samples: self.samples.len(),
                });
                self.self_index = 0;
                self.status.current_step_psi = self.nitrogen_plan[0].target_psi;
                if self.testing_valves {
                    return self.configure_self(
                        Phase::SelfSetup,
                        RELIEVED,
                        input,
                        "Checking resting valve states before self-test",
                    );
                }
                return self.configure(
                    Phase::NitrogenSetup,
                    CLOSED,
                    input.now_ms,
                    "Closing all valves before testing",
                );
            }
            Phase::SelfSetup if self.confirmed(input) => {
                let mut target = RELIEVED;
                target[self.self_index] = !RELIEVED[self.self_index];
                return self.configure_self(
                    Phase::SelfOpen,
                    target,
                    input,
                    "Moving one valve for self-test",
                );
            }
            Phase::SelfOpen if self.confirmed(input) => self.transition(
                Phase::SelfHold,
                input.now_ms,
                "Valve self-test: two-second dwell",
            ),
            Phase::SelfHold if elapsed >= 2000 => {
                return self.configure_self(
                    Phase::SelfClose,
                    RELIEVED,
                    input,
                    "Restoring tested valve to its resting state",
                );
            }
            Phase::SelfClose if self.confirmed(input) => {
                self.self_index += 1;
                if self.self_index == 5 {
                    return self.configure_self(
                        Phase::SelfFinish,
                        RELIEVED,
                        input,
                        "Restoring dump and vent to open",
                    );
                }
                let mut target = RELIEVED;
                target[self.self_index] = !RELIEVED[self.self_index];
                return self.configure_self(
                    Phase::SelfOpen,
                    target,
                    input,
                    "Moving next valve for self-test",
                );
            }
            Phase::NitrogenSetup if self.confirmed(input) => {
                let mut target = CLOSED;
                target[3] = true;
                return self.configure(
                    Phase::Raising,
                    target,
                    input.now_ms,
                    "Raising nitrogen pressure to the next configured step",
                );
            }
            Phase::Raising => {
                if pressure
                    >= self.status.baseline.as_ref().unwrap().average_psi
                        + self.status.current_step_psi
                {
                    return self.configure(
                        Phase::Settling,
                        CLOSED,
                        input.now_ms,
                        "Nitrogen closed; waiting for pressure to settle",
                    );
                }
                if elapsed > 60000 {
                    return self
                        .pause_for_failure(input.now_ms, "Nitrogen pressure step timed out");
                }
            }
            Phase::Settling => {
                if elapsed >= self.nitrogen_step().settle_ms
                    && self.confirmed(input)
                    && let Some(mean) = self.sample_mean(input.now_ms.saturating_sub(1000))
                {
                    let baseline = self.status.baseline.as_ref().unwrap();
                    if mean
                        < baseline.average_psi + self.status.current_step_psi
                            - 3.0
                            - baseline.noise_psi
                    {
                        return self.hold_test_pressure(
                            input.now_ms,
                            TestHold::Failed(
                                "Pressure fell below the test step while settling".into(),
                            ),
                        );
                    }
                    self.hold_reference = Some(mean);
                    self.hold_samples = 0;
                    self.transition(Phase::Holding, input.now_ms, "Checking pressure hold");
                }
            }
            Phase::Holding => {
                if new_sample.is_some() {
                    self.hold_samples += 1;
                }
                if let Some(mean) = self.sample_mean(input.now_ms.saturating_sub(1000)) {
                    let noise = self.status.baseline.as_ref().unwrap();
                    if self.hold_reference.unwrap() - mean > 3.0 + 2.0 * noise.noise_psi {
                        return self.hold_test_pressure(
                            input.now_ms,
                            TestHold::Failed(
                                "Pressure drop exceeds 3 psi beyond the measured noise envelope"
                                    .into(),
                            ),
                        );
                    }
                }
                if elapsed >= self.nitrogen_step().hold_ms {
                    if self.hold_samples < 10 {
                        return self.pause_for_failure(
                            input.now_ms,
                            "Too few samples to verify pressure hold",
                        );
                    }
                    let hold_mean = self.sample_mean(self.phase_since).unwrap();
                    if self.hold_reference.unwrap() - hold_mean > 3.0 {
                        return self.hold_test_pressure(
                            input.now_ms,
                            TestHold::Failed(
                                "Sustained mean pressure loss exceeds 3 psi; leak or inconclusive noisy hold".into(),
                            ),
                        );
                    }
                    if self.nitrogen_step_index + 1 >= self.nitrogen_plan.len() {
                        return self.hold_test_pressure(input.now_ms, TestHold::Passed);
                    }
                    self.nitrogen_step_index += 1;
                    self.status.current_step_psi = self.nitrogen_step().target_psi;
                    return self.configure(
                        Phase::NitrogenSetup,
                        CLOSED,
                        input.now_ms,
                        "Preparing next pressure step",
                    );
                }
            }
            Phase::Dumping => {
                // The operator's Dump choice waits indefinitely for ~0 psi.
                if elapsed > 60000 && !self.dump_to_zero {
                    return self.fault(
                        input.now_ms,
                        "Tank did not return to its zero-pressure band",
                    );
                }
                let zero = self.status.baseline.as_ref().unwrap();
                // The tank has stayed in its zero band for the last second:
                // from the newest sample at least a second old, every sample
                // is in the band and no gap exceeds DUMP_ZERO_MAX_GAP_MS.
                let since = input.now_ms.saturating_sub(1000);
                let window = self
                    .samples
                    .iter()
                    .rposition(|s| s.at_ms <= since)
                    .map_or(&[][..], |anchor| &self.samples[anchor..]);
                let empty = elapsed >= 1000
                    && window.len() >= DUMP_ZERO_MIN_SAMPLES
                    && window
                        .first()
                        .is_some_and(|s| since - s.at_ms <= DUMP_ZERO_MAX_GAP_MS)
                    && window
                        .windows(2)
                        .all(|pair| pair[1].at_ms - pair[0].at_ms <= DUMP_ZERO_MAX_GAP_MS)
                    && window.last().is_some_and(|s| {
                        input.now_ms.saturating_sub(s.at_ms) <= DUMP_ZERO_MAX_GAP_MS
                    })
                    && window.iter().all(|s| zero.is_zero(s.value));
                if self.confirmed(input) && empty && zero.is_zero(pressure) {
                    let failed = matches!(self.test_hold, Some(TestHold::Failed(_)));
                    self.test_hold = None;
                    self.dump_to_zero = false;
                    if failed {
                        self.failure = None;
                        self.status.nitrogen_passed = false;
                        self.transition(
                            Phase::Cancelled,
                            input.now_ms,
                            "Nitrogen test failed; tank vented to its zero-pressure band",
                        );
                        return Effects {
                            notification: Some(self.status.message.clone()),
                            ..Effects::default()
                        };
                    }
                    self.status.nitrogen_passed = true;
                    self.transition(
                        Phase::Passed,
                        input.now_ms,
                        "Nitrogen test passed; tank empty; fill unlocked",
                    );
                    return Effects {
                        notification: Some(self.status.message.clone()),
                        ..Effects::default()
                    };
                }
            }
            Phase::FillSetup if self.confirmed(input) => {
                if !self.fill_entry_pressure_ready(pressure, self.resume_existing_inventory) {
                    return self.pause_for_failure(
                        input.now_ms,
                        "Tank is not within the calibrated zero-pressure band",
                    );
                }
                let mut target = FILL_READY;
                target[4] = true;
                return self.configure(
                    Phase::Filling,
                    target,
                    input.now_ms,
                    "Nitrous fill in progress",
                );
            }
            _ => {}
        }
        Effects::default()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod operator_coherence_tests;

#[cfg(test)]
mod pause_resume_tests;

#[cfg(test)]
mod failure_pause_tests;
