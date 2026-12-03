//! Control enablement, sequence expectations, vent/mass checks and fill cutoffs.

use super::*;

pub(super) fn command_prompt_blink(
    _state: &AppState,
    _cfg: &SequenceConfig,
    valves: ValveSnapshot,
    cmd: &'static str,
    desired: bool,
    _now_ms: u64,
) -> Option<BlinkMode> {
    if valves.actuated_for_cmd(cmd) == Some(desired) {
        return None;
    }
    Some(BlinkMode::Slow)
}
pub(super) fn vent_closed_for_launch(valves: ValveSnapshot) -> bool {
    valves.actuated_for_cmd("NormallyOpen") == Some(false)
}
pub(super) fn set_control_enabled(policy: &mut ActionPolicyMsg, cmd: &str, enabled: bool) {
    if let Some(control) = policy
        .controls
        .iter_mut()
        .find(|control| control.cmd == cmd)
    {
        control.enabled = enabled;
        if !enabled {
            control.blink = BlinkMode::None;
        }
    }
}
pub(super) fn enable_launch_when_key_pressed(policy: &mut ActionPolicyMsg, inputs: PolicyInputs) {
    if inputs.key_enabled {
        set_control_enabled(policy, "Launch", true);
        set_control_enabled(policy, "GroundStationLaunch", true);
    }
}
pub(super) fn sequence_expects_normally_open(step: SequenceStep) -> bool {
    matches!(
        step,
        SequenceStep::DumpNitrogen
            | SequenceStep::CloseDump
            | SequenceStep::AwaitFillTestDecision
            | SequenceStep::RecoverNitrogenClose
            | SequenceStep::RecoverNitrogenVent
            | SequenceStep::RecoverNitrogenCloseDump
            | SequenceStep::OpenNitrous
            | SequenceStep::CloseNitrous
            | SequenceStep::RecoverNitrousClose
            | SequenceStep::RecoverNitrousVent
            | SequenceStep::RecoverNitrousCloseDump
    )
}
pub(super) fn sequence_expects_normally_closed(step: SequenceStep, test_fire_fill: bool) -> bool {
    if test_fire_fill {
        return false;
    }
    matches!(
        step,
        SequenceStep::SetupValves
            | SequenceStep::NitrogenFill
            | SequenceStep::CloseNitrogen
            | SequenceStep::NitrogenLeakCheck
            | SequenceStep::NitrousSoak
            | SequenceStep::CloseNormallyOpen
    )
}
pub(super) fn sequence_blocks_until_normally_open(step: SequenceStep) -> bool {
    matches!(
        step,
        SequenceStep::DumpNitrogen
            | SequenceStep::CloseDump
            | SequenceStep::AwaitFillTestDecision
            | SequenceStep::OpenNitrous
            | SequenceStep::CloseNitrous
    )
}
pub(super) fn sequence_blocks_until_normally_closed(
    step: SequenceStep,
    test_fire_fill: bool,
) -> bool {
    if test_fire_fill {
        return false;
    }
    matches!(
        step,
        SequenceStep::SetupValves
            | SequenceStep::NitrogenFill
            | SequenceStep::CloseNitrogen
            | SequenceStep::NitrogenLeakCheck
            | SequenceStep::NitrousSoak
    )
}
pub(super) fn dump_open_fails_nitrogen_step(step: SequenceStep) -> bool {
    matches!(
        step,
        SequenceStep::NitrogenFill | SequenceStep::CloseNitrogen | SequenceStep::NitrogenLeakCheck
    )
}
pub(super) fn dump_open_fails_nitrous_step(step: SequenceStep) -> bool {
    matches!(
        step,
        SequenceStep::OpenNitrous | SequenceStep::CloseNitrous | SequenceStep::NitrousSoak
    )
}
pub(super) fn first_fill_step_after_setup(test_fire_fill: bool) -> SequenceStep {
    if test_fire_fill {
        SequenceStep::OpenNitrous
    } else {
        SequenceStep::NitrogenFill
    }
}
pub(super) fn step_after_nitrous_valve_closed() -> SequenceStep {
    SequenceStep::CloseNormallyOpen
}
pub(super) fn nitrous_close_accepted_for_vent_prompt(valves: ValveSnapshot) -> bool {
    valves.actuated_for_cmd("Nitrous") == Some(false)
}
pub(super) fn setup_valves_ready(valves: ValveSnapshot, test_fire_fill: bool) -> bool {
    valves.dump_open == Some(false) && (test_fire_fill || valves.normally_open == Some(false))
}
pub(super) fn mass_is_vented(
    current_mass_kg: Option<f32>,
    cfg: &SequenceConfig,
    test_fire_fill: bool,
) -> bool {
    if test_fire_fill {
        return true;
    }
    current_mass_kg
        .map(|m| m <= cfg.empty_mass_noise_allowance_kg)
        .unwrap_or(true)
}
pub(super) fn tank_is_vented(
    pressure_psi: Option<f32>,
    current_mass_kg: Option<f32>,
    cfg: &SequenceConfig,
    test_fire_fill: bool,
) -> bool {
    pressure_psi.is_some_and(|p| p <= cfg.dump_pressure_max_psi)
        && mass_is_vented(current_mass_kg, cfg, test_fire_fill)
}
pub(super) fn fill_sequence_calibration_issue(
    _state: &AppState,
    cfg: &SequenceConfig,
    pressure_psi: Option<f32>,
    current_mass_kg: Option<f32>,
) -> Option<String> {
    if crate::flight_sim::sim_mode_enabled() {
        return None;
    }

    let mut issues = Vec::new();

    match current_mass_kg {
        None => issues.push("fill mass has no calibrated telemetry yet"),
        Some(value) if !value.is_finite() => issues.push("fill mass calibrated value is invalid"),
        Some(value)
            if value < cfg.calibration_mass_min_kg || value > cfg.calibration_mass_max_kg =>
        {
            issues.push("fill mass is outside the configured calibration range")
        }
        Some(_) => {}
    }
    match pressure_psi {
        None => issues.push("tank pressure has no calibrated telemetry yet"),
        Some(value) if !value.is_finite() => {
            issues.push("tank pressure calibrated value is invalid")
        }
        Some(value)
            if value < cfg.calibration_pressure_min_psi
                || value > cfg.calibration_pressure_max_psi =>
        {
            issues.push("tank pressure is outside the configured calibration range")
        }
        Some(_) => {}
    }

    if issues.is_empty() {
        None
    } else {
        Some(format!(
            "Check sequence sensor calibration before starting fill sequence: {}.",
            issues.join("; ")
        ))
    }
}
pub(super) fn nitrous_fill_status(_state: &AppState, current_mass_kg: f32) -> (f32, f32) {
    let fill_target_mass_kg = fill_targets::load_or_default().nitrous.target_mass_kg;
    let target_mass_kg = normalized_mass_target(fill_target_mass_kg, 0.0001);
    let percent = loadcell::fill_percent(target_mass_kg, current_mass_kg);
    (target_mass_kg, percent)
}
pub(super) fn normalized_mass_target(target_mass_kg: f32, epsilon_kg: f32) -> f32 {
    if target_mass_kg.abs() < epsilon_kg {
        if target_mass_kg.is_sign_negative() {
            -epsilon_kg
        } else {
            epsilon_kg
        }
    } else {
        target_mass_kg
    }
}
pub(super) fn mass_target_reached(
    current_mass_kg: f32,
    target_mass_kg: f32,
    epsilon_kg: f32,
) -> bool {
    if target_mass_kg >= 0.0 {
        current_mass_kg + epsilon_kg >= target_mass_kg
    } else {
        current_mass_kg - epsilon_kg <= target_mass_kg
    }
}
/// The one-button GSE fill uses the same thresholds and signed mass target as
/// the main fill: immediate target cutoff, or a pressure/weight plateau.
#[cfg_attr(not(test), derive(Default))]
pub(crate) struct FillCutoff {
    #[cfg(test)]
    pub(super) cfg: SequenceConfig,
    pub(super) previous: Option<(f32, f32)>,
    pub(super) level_since: Option<Instant>,
}
#[cfg(test)]
impl Default for FillCutoff {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            cfg: SequenceConfig::from_env(),
            previous: None,
            level_since: None,
        }
    }
}
impl FillCutoff {
    #[cfg(test)]
    pub fn target_met(&self, mass: f32, target: f32) -> bool {
        mass.is_finite()
            && target.is_finite()
            && target != 0.0
            && (mass_target_reached(mass, target, self.cfg.nitrous_weight_rise_epsilon_kg)
                || loadcell::fill_percent(target, mass) >= 99.5)
    }
    pub fn reset(&mut self) {
        self.previous = None;
        self.level_since = None;
    }
    #[cfg(test)]
    pub fn reached(&mut self, now: Instant, mass: f32, pressure: f32, target: f32) -> bool {
        if !mass.is_finite() || !pressure.is_finite() || !target.is_finite() || target == 0.0 {
            self.reset();
            return false;
        }
        if self.target_met(mass, target) {
            return true;
        }
        let mut previous_mass = self.previous.map(|(m, _)| m);
        let mut previous_pressure = self.previous.map(|(_, p)| p);
        let reached = nitrous_plateau(
            &self.cfg,
            now,
            pressure,
            Some(mass),
            &mut previous_pressure,
            &mut previous_mass,
            &mut self.level_since,
        );
        self.previous = Some((mass, pressure));
        reached
    }
}
pub(super) fn nitrous_plateau(
    cfg: &SequenceConfig,
    now: Instant,
    pressure: f32,
    mass: Option<f32>,
    previous_pressure: &mut Option<f32>,
    previous_mass: &mut Option<f32>,
    level_since: &mut Option<Instant>,
) -> bool {
    let rising = previous_pressure.is_some_and(|p| pressure > p + cfg.nitrous_rise_epsilon_psi);
    let weight_rising = match (*previous_mass, mass) {
        (Some(prev), Some(cur)) => cur > prev + cfg.nitrous_weight_rise_epsilon_kg,
        _ => false,
    };
    *previous_pressure = Some(pressure);
    *previous_mass = mass;
    if pressure < cfg.nitrous_pressure_min_psi || rising || weight_rising {
        *level_since = None;
        return false;
    }
    now.saturating_duration_since(*level_since.get_or_insert(now)) >= cfg.nitrous_level_duration
}
pub(super) fn mass_target_within_tolerance(
    current_mass_kg: f32,
    target_mass_kg: f32,
    tolerance_kg: f32,
) -> bool {
    (current_mass_kg - target_mass_kg).abs() <= tolerance_kg.max(0.0)
}
