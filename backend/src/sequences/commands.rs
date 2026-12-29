//! Valve snapshots, command names, control sections and the default action policy.

use super::*;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ValveSnapshot {
    pub(super) normally_open: Option<bool>,
    pub(super) pending_normally_open: Option<bool>,
    pub(super) dump_open: Option<bool>,
    pub(super) pending_dump_open: Option<bool>,
    pub(super) nitrogen_open: Option<bool>,
    pub(super) pending_nitrogen_open: Option<bool>,
    pub(super) nitrous_open: Option<bool>,
    pub(super) pending_nitrous_open: Option<bool>,
    pub(super) pilot_open: Option<bool>,
    pub(super) pending_pilot_open: Option<bool>,
    pub(super) igniter_on: Option<bool>,
    pub(super) pending_igniter_on: Option<bool>,
    pub(super) retract: Option<bool>,
    pub(super) pending_retract: Option<bool>,
}
impl ValveSnapshot {
    pub(super) fn read(state: &AppState) -> Self {
        let valve = |cmd| state.get_umbilical_valve_state(cmd);
        let pending = |cmd| state.get_pending_umbilical_valve_state(cmd);
        Self {
            pilot_open: valve(ValveBoardCommands::PilotOpen as u8),
            pending_pilot_open: pending(ValveBoardCommands::PilotOpen as u8),
            normally_open: valve(ValveBoardCommands::NormallyOpenOpen as u8),
            pending_normally_open: pending(ValveBoardCommands::NormallyOpenOpen as u8),
            dump_open: valve(ValveBoardCommands::DumpOpen as u8),
            pending_dump_open: pending(ValveBoardCommands::DumpOpen as u8),
            igniter_on: valve(ActuatorBoardCommands::IgniterOn as u8),
            pending_igniter_on: pending(ActuatorBoardCommands::IgniterOn as u8),
            nitrogen_open: valve(ActuatorBoardCommands::NitrogenOpen as u8),
            pending_nitrogen_open: pending(ActuatorBoardCommands::NitrogenOpen as u8),
            nitrous_open: valve(ActuatorBoardCommands::NitrousOpen as u8),
            pending_nitrous_open: pending(ActuatorBoardCommands::NitrousOpen as u8),
            retract: valve(ActuatorBoardCommands::RetractPlumbing as u8),
            pending_retract: pending(ActuatorBoardCommands::RetractPlumbing as u8),
        }
        .with_retract_running(
            crate::actuator_plumbing::retract_motion_active(state)
                || crate::actuator_plumbing::retract_motion_completed(state),
        )
    }

    /// An accepted retraction the actuator reports running shows as active
    /// (the auxiliary drive output is on) instead of unconfirmed.
    pub(super) fn with_retract_running(mut self, running: bool) -> Self {
        if running {
            self.retract = Some(true);
            self.pending_retract = None;
        }
        self
    }

    #[cfg(test)]
    pub(super) fn read_for_test(state: &AppState) -> Self {
        Self::read(state)
    }

    pub(super) fn actuated_for_cmd(&self, cmd: &str) -> Option<bool> {
        let (confirmed, pending) = match cmd {
            "Dump" => (self.dump_open, self.pending_dump_open),
            "NormallyOpen" => (self.normally_open, self.pending_normally_open),
            "Nitrogen" => (self.nitrogen_open, self.pending_nitrogen_open),
            "Nitrous" => (self.nitrous_open, self.pending_nitrous_open),
            "Pilot" => (self.pilot_open, self.pending_pilot_open),
            "Igniter" => (self.igniter_on, self.pending_igniter_on),
            "RetractPlumbing" => (self.retract, self.pending_retract),
            _ => return None,
        };
        if pending.is_some() { None } else { confirmed }
    }
}
#[cfg(test)]
pub(crate) fn retract_actuated_for_test(state: &AppState) -> Option<bool> {
    ValveSnapshot::read_for_test(state).actuated_for_cmd("RetractPlumbing")
}
pub(super) fn is_fill_state(state: FlightState) -> bool {
    matches!(
        state,
        FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
    )
}
pub fn command_name(cmd: &TelemetryCommand) -> &'static str {
    match cmd {
        TelemetryCommand::OperatorPhase { intent } => intent.name(),
        TelemetryCommand::ColdFlowPanelRelease { .. } => "ColdFlowPanelRelease",
        TelemetryCommand::QueuedOperator { command, .. } => command_name(command),
        TelemetryCommand::Postinit => "Postinit",
        TelemetryCommand::Launch => "Launch",
        TelemetryCommand::Dump => "Dump",
        TelemetryCommand::Abort => "Abort",
        TelemetryCommand::AutomaticAbort { .. } => "AutomaticAbort",
        TelemetryCommand::AutomaticNitrogenClose { .. } => "AutomaticNitrogenClose",
        TelemetryCommand::AutomaticNitrousClose { .. } => "AutomaticNitrousClose",
        TelemetryCommand::NormallyOpen => "NormallyOpen",
        TelemetryCommand::Pilot => "Pilot",
        TelemetryCommand::Igniter => "Igniter",
        TelemetryCommand::IgniterSequence => "IgniterSequence",
        TelemetryCommand::RetractPlumbing => "RetractPlumbing",
        TelemetryCommand::Nitrogen | TelemetryCommand::NitrogenClose => "Nitrogen",
        TelemetryCommand::Nitrous | TelemetryCommand::NitrousClose => "Nitrous",
        TelemetryCommand::ResetSim => "ResetSim",
        TelemetryCommand::ContinueFillSequence => "ContinueFillSequence",
        TelemetryCommand::StartFill | TelemetryCommand::FillWithRecording { .. } => "StartFill",
        TelemetryCommand::PauseFill => "PauseFill",
        TelemetryCommand::CancelFill => "CancelFill",
        TelemetryCommand::ValveSelfTest => "ValveSelfTest",
        TelemetryCommand::NitrogenTest => "NitrogenTest",
        TelemetryCommand::Turbocharge => "Turbocharge",
        TelemetryCommand::StartFillDumpTest => "StartFillDumpTest",
        TelemetryCommand::OpenDumpForTest => "OpenDumpForTest",
        TelemetryCommand::FillDumpRequest { request } => request.command_name(),
        TelemetryCommand::EndFillDumpTest => "EndFillDumpTest",
        TelemetryCommand::GroundStationLaunch => "GroundStationLaunch",
        TelemetryCommand::ToggleButtonInterlock => "ToggleButtonInterlock",
        TelemetryCommand::ToggleGroundStationControl => "ToggleGroundStationControl",
        TelemetryCommand::ToggleLaunchInterlock => "ToggleLaunchInterlock",
        TelemetryCommand::TogglePlumbingDelayInterlock => "TogglePlumbingDelayInterlock",
        TelemetryCommand::ToggleChecklistInterlock => "ToggleChecklistInterlock",
        TelemetryCommand::ToggleSupplyInterlock => "ToggleSupplyInterlock",
        TelemetryCommand::ToggleBoardStateProofInterlock => "ToggleBoardStateProofInterlock",
        TelemetryCommand::TogglePhysicalLaunchMode => "TogglePhysicalLaunchMode",
        TelemetryCommand::ToggleAvBayUnderglow => "ToggleAvBayUnderglow",
        TelemetryCommand::ToggleFlightBuzzer => "ToggleFlightBuzzer",
        TelemetryCommand::ResetLaunchLatch => "ResetLaunchLatch",
        TelemetryCommand::ResetFlightState => "ResetFlightState",
        TelemetryCommand::ResetTClock => "ResetTClock",
        TelemetryCommand::DeployParachute => "DeployParachute",
        TelemetryCommand::ExpandParachute => "ExpandParachute",
        TelemetryCommand::ReinitSensors => "ReinitSensors",
        TelemetryCommand::ReinitBarometer => "ReinitBarometer",
        TelemetryCommand::ReinitIMU => "ReinitIMU",
        TelemetryCommand::KalmanStop => "KalmanStop",
        TelemetryCommand::KalmanReset => "KalmanReset",
        TelemetryCommand::KalmanStart => "KalmanStart",
        TelemetryCommand::DisableIMU => "DisableIMU",
        TelemetryCommand::AdvanceFlightState => "AdvanceFlightState",
        TelemetryCommand::RewindFlightState => "RewindFlightState",
        TelemetryCommand::IgtEnter => "IgtEnter",
        TelemetryCommand::IgtExit => "IgtExit",
        TelemetryCommand::IgtThrust => "IgtThrust",
        TelemetryCommand::FcSdRetry => "FcSdRetry",
    }
}
/// Commands the current station mode offers (each mode keeps the list its old
/// build had).
pub fn all_command_names() -> Vec<&'static str> {
    if crate::runtime_mode::is_hitl() {
        all_command_names_hitl()
    } else if crate::runtime_mode::is_test_fire() {
        all_command_names_test_fire()
    } else if crate::runtime_mode::is_igt() {
        all_command_names_igt()
    } else {
        all_command_names_default()
    }
}
/// The integrated ground test: the flight catalog (FC Launch, FC setup,
/// FcSdRetry) plus the Ground test controls. GroundStationLaunch and the
/// phase steps stay HITL/test-fire only.
pub(super) fn all_command_names_igt() -> Vec<&'static str> {
    let mut names = IGT_COMMANDS.to_vec();
    // The thrust source: integrated ground test only (section 13).
    names.push("IgtThrust");
    names.extend(all_command_names_default());
    names
}
/// The Ground test section: integrated ground test, and HITL (where the
/// controls are refused unless the HITL replay is on).
pub(crate) const IGT_COMMANDS: [&str; 2] = ["IgtEnter", "IgtExit"];
pub(super) fn all_command_names_default() -> Vec<&'static str> {
    let mut names = vec![
        "ToggleAvBayUnderglow",
        "ToggleFlightBuzzer",
        "ResetTClock",
        "Dump",
        "Abort",
        "NormallyOpen",
        "Pilot",
        "Igniter",
        "RetractPlumbing",
        "Nitrogen",
        "Nitrous",
        "ContinueFillSequence",
        "Postinit",
        "Launch",
        "ReinitSensors",
        "ReinitBarometer",
        "ReinitIMU",
        "DisableIMU",
        "KalmanStop",
        "KalmanReset",
        "FcSdRetry",
    ];
    if crate::flight_sim::sim_mode_enabled() {
        names.push("ResetSim");
    }
    names
}
pub(super) fn all_command_names_hitl() -> Vec<&'static str> {
    vec![
        "Dump",
        "Abort",
        "NormallyOpen",
        "Pilot",
        "Igniter",
        "IgniterSequence",
        "RetractPlumbing",
        "Nitrogen",
        "Nitrous",
        "ContinueFillSequence",
        "Postinit",
        "Launch",
        "GroundStationLaunch",
        "ToggleButtonInterlock",
        "ToggleGroundStationControl",
        "ToggleLaunchInterlock",
        "TogglePlumbingDelayInterlock",
        "ToggleChecklistInterlock",
        "ToggleSupplyInterlock",
        "ToggleBoardStateProofInterlock",
        "TogglePhysicalLaunchMode",
        "ToggleAvBayUnderglow",
        "ToggleFlightBuzzer",
        "ResetLaunchLatch",
        "ResetFlightState",
        "ResetTClock",
        "DeployParachute",
        "ExpandParachute",
        "ReinitSensors",
        "ReinitBarometer",
        "ReinitIMU",
        "DisableIMU",
        "KalmanStop",
        "KalmanReset",
        "KalmanStart",
        "AdvanceFlightState",
        "RewindFlightState",
        "FcSdRetry",
        // The Ground test controls, refused unless the HITL replay is on.
        "IgtEnter",
        "IgtExit",
    ]
}
pub(super) fn all_command_names_test_fire() -> Vec<&'static str> {
    vec![
        "ToggleAvBayUnderglow",
        "ToggleFlightBuzzer",
        "ResetTClock",
        "Dump",
        "Abort",
        "NormallyOpen",
        "Pilot",
        "Igniter",
        "RetractPlumbing",
        "Nitrogen",
        "Nitrous",
        "ContinueFillSequence",
        "Postinit",
        "Launch",
        "GroundStationLaunch",
        "AdvanceFlightState",
        "RewindFlightState",
    ]
}
/// Controls owned by the Valve master while its actual launch scheduler runs.
/// A retained flight phase/recovery record is not evidence of that ownership.
pub(crate) fn is_fill_system_control(name: &str) -> bool {
    matches!(
        name,
        "Dump"
            | "NormallyOpen"
            | "Pilot"
            | "Igniter"
            | "IgniterSequence"
            | "RetractPlumbing"
            | "Nitrogen"
            | "NitrogenClose"
            | "Nitrous"
            | "NitrousClose"
            | "StartFill"
            | "ContinueFillSequence"
            | "NitrogenTest"
            | "ValveSelfTest"
            | "Turbocharge"
            | "StartFillDumpTest"
            | "OpenDumpForTest"
    )
}
/// The Actions-tab section an operator control is listed under. Presentation
/// only: it never enables, gates or admits a command. Defined here, beside
/// the per-mode catalogs above, so a new control gets its section where its
/// mode availability is decided.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ControlSection {
    /// Abort. Always first and never collapsed.
    Safety,
    /// Integrated ground test controls (enter, LIVE PYRO, dry-run, exit).
    /// Listed first after Safety, and only in that mode.
    GroundTest,
    /// Manual GSE valves and the QD / fill-line retraction.
    FillSystem,
    /// Fill, test and cold-flow sequences, ignition, Launch and the T-clock.
    Sequences,
    /// FC setup, sensors, flight-state stepping, recovery pyro and SD retry.
    FlightComputer,
    /// AV-bay network outputs (underglow, buzzer).
    AvBay,
    /// Returning the station to a known state.
    Recovery,
    /// HITL bench interlocks, simulator controls and the radio test mode.
    Testing,
}
/// The section id a client uses for an action the station gives no section
/// (a custom layout's unknown command); served with [`OTHER_SECTION_LABEL`].
pub const OTHER_SECTION_ID: &str = "other";
/// The operator label of the client-side Other section.
pub const OTHER_SECTION_LABEL: &str = "Other";
impl ControlSection {
    pub const ALL: [Self; 8] = [
        Self::Safety,
        Self::GroundTest,
        Self::FillSystem,
        Self::Sequences,
        Self::FlightComputer,
        Self::AvBay,
        Self::Recovery,
        Self::Testing,
    ];
    /// The stable id (the serialized name): clients key stored open/closed
    /// choices by it, so it never changes when a label does.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Safety => "safety",
            Self::GroundTest => "ground_test",
            Self::FillSystem => "fill_system",
            Self::Sequences => "sequences",
            Self::FlightComputer => "flight_computer",
            Self::AvBay => "av_bay",
            Self::Recovery => "recovery",
            Self::Testing => "testing",
        }
    }
    /// The operator label every client shows for the section (Actions tab,
    /// watch header, Live Activity). Short enough to sit whole beside the
    /// clock on the smallest supported watches with an "n/m" page suffix
    /// (UI `watch/apple` and `watch/wear` label-fit tests).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Safety => "Safety / Abort",
            Self::GroundTest => "Ground test",
            Self::FillSystem => "Fill system",
            Self::Sequences => "Launch",
            Self::FlightComputer => "FC",
            Self::AvBay => "AV bay",
            Self::Recovery => "Recovery",
            Self::Testing => "Testing",
        }
    }
}
pub(crate) fn control_section(cmd: &str) -> Option<ControlSection> {
    use ControlSection::*;
    Some(match cmd {
        "Abort" => Safety,
        "Dump" | "NormallyOpen" | "Pilot" | "Nitrogen" | "NitrogenClose" | "Nitrous"
        | "NitrousClose" | "RetractPlumbing" => FillSystem,
        "StartFill"
        | "PauseFill"
        | "CancelFill"
        | "ValveSelfTest"
        | "NitrogenTest"
        | "Turbocharge"
        | "AutoColdFlow"
        | "StartFillDumpTest"
        | "OpenDumpForTest"
        | "EndFillDumpTest"
        | "ContinueFillSequence"
        | "ColdFlowPanelRelease"
        | "Igniter"
        | "IgniterSequence"
        | "Launch"
        | "GroundStationLaunch"
        | "ResetTClock" => Sequences,
        "Postinit" | "AdvanceFlightState" | "RewindFlightState" | "DeployParachute"
        | "ExpandParachute" | "ReinitSensors" | "ReinitBarometer" | "ReinitIMU" | "DisableIMU"
        | "KalmanStop" | "KalmanReset" | "KalmanStart" | "FcSdRetry" => FlightComputer,
        "ToggleAvBayUnderglow" | "ToggleFlightBuzzer" => AvBay,
        "IgtEnter" | "IgtExit" | "IgtThrust" => GroundTest,
        // RecoverStation is an HTTP action (board_recovery::coordinator::station_recover),
        // listed in the Actions tab beside the other recovery controls.
        "ResetFlightState" | "RecoverStation" => Recovery,
        "ToggleButtonInterlock"
        | "ToggleGroundStationControl"
        | "ToggleLaunchInterlock"
        | "TogglePlumbingDelayInterlock"
        | "ToggleChecklistInterlock"
        | "ToggleSupplyInterlock"
        | "ToggleBoardStateProofInterlock"
        | "TogglePhysicalLaunchMode"
        | "ResetLaunchLatch"
        | "ResetSim" => Testing,
        // An HTTP action (radio_reject_test), listed beside the bench controls.
        "RadioRejectTest" => Testing,
        _ => return None,
    })
}
/// The colour role of a command's button (served as `role` on every layout
/// action and watch catalog entry). Presentation only, like
/// [`control_section`]: clients look the role up in their one shared colour
/// table (UI `watch/action-roles.json`), so the phone, web app and both
/// watches tint a button the same way; an unknown or absent role falls back
/// to the section's role in that table. Valves are told apart by function.
pub(crate) fn control_role(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "Abort" => "danger",
        "Dump" => "valve_dump",
        "NormallyOpen" => "valve_vent",
        "Pilot" => "valve_pilot",
        "Nitrogen" | "NitrogenClose" => "valve_nitrogen",
        "Nitrous" | "NitrousClose" => "valve_nitrous",
        "RetractPlumbing" => "fill_lines",
        "StartFill" | "PauseFill" | "CancelFill" | "ContinueFillSequence" | "Turbocharge" => {
            "fill_sequence"
        }
        "Igniter" | "IgniterSequence" | "Launch" | "GroundStationLaunch" => "ignition",
        "ValveSelfTest" | "NitrogenTest" | "AutoColdFlow" | "ColdFlowPanelRelease" => "testing",
        "StartFillDumpTest" | "EndFillDumpTest" => "testing",
        "OpenDumpForTest" => "valve_dump",
        "DeployParachute" | "ExpandParachute" => "recovery",
        "ResetTClock" => "neutral",
        _ => match control_section(cmd)? {
            ControlSection::Safety => "danger",
            ControlSection::FillSystem | ControlSection::Sequences => "neutral",
            ControlSection::FlightComputer => "fc",
            ControlSection::AvBay => "av_bay",
            ControlSection::Recovery => "recovery",
            ControlSection::Testing | ControlSection::GroundTest => "testing",
        },
    })
}
#[cfg(test)]
pub(crate) fn every_mode_catalog() -> [Vec<&'static str>; 4] {
    [
        all_command_names_default(),
        all_command_names_hitl(),
        all_command_names_test_fire(),
        all_command_names_igt(),
    ]
}
pub fn default_action_policy() -> ActionPolicyMsg {
    if crate::runtime_mode::is_hitl() {
        hitl_action_policy(ValveSnapshot {
            normally_open: None,
            dump_open: None,
            nitrogen_open: None,
            nitrous_open: None,
            pilot_open: None,
            igniter_on: None,
            retract: None,
            ..ValveSnapshot::default()
        })
    } else {
        let controls = all_command_names()
            .into_iter()
            .map(|cmd| {
                let enabled = is_station_utility_command(cmd)
                    || matches!(cmd, "Abort" | "Postinit" | "ResetSim");
                ActionControl {
                    attempt_message: None,
                    confirm: None,
                    disabled_reason: None,
                    requested: None,
                    network_note: None,
                    progress: None,
                    cmd: cmd.to_string(),
                    enabled,
                    blink: backend_blink_for(enabled, None),
                    actuated: default_command_actuated(cmd),
                }
            })
            .collect();
        ActionPolicyMsg {
            command_flags: Default::default(),
            local_phase_controls: false,
            local_phase_controls_reason: None,
            launch_zero: None,
            station_recovery: None,
            hitl_launch_reset: None,
            key_enabled: true,
            software_buttons_enabled: true,
            controls,
        }
    }
}
pub(super) fn policy_with_overrides(
    key_enabled: bool,
    software_buttons_enabled: bool,
    valves: ValveSnapshot,
    recommended: HashMap<&'static str, BlinkMode>,
) -> ActionPolicyMsg {
    let controls = all_command_names()
        .into_iter()
        .map(|cmd| {
            // Keep controls pressable while key is enabled; blink indicates recommendation.
            let enabled = if matches!(cmd, "Abort" | "Postinit") {
                true
            } else if cmd == "ContinueFillSequence" {
                false
            } else if cmd == "RetractPlumbing" && valves.retract == Some(true) {
                // Fill lines are one-way: once retracted, do not re-enable.
                false
            } else {
                key_enabled
            };
            ActionControl {
                attempt_message: None,
                confirm: None,
                disabled_reason: None,
                requested: None,
                network_note: None,
                progress: None,
                cmd: cmd.to_string(),
                enabled,
                blink: backend_blink_for(enabled, recommended.get(cmd)),
                actuated: default_command_actuated(cmd).or_else(|| valves.actuated_for_cmd(cmd)),
            }
        })
        .collect();

    ActionPolicyMsg {
        command_flags: Default::default(),
        local_phase_controls: false,
        local_phase_controls_reason: None,
        launch_zero: None,
        station_recovery: None,
        hitl_launch_reset: None,
        key_enabled,
        software_buttons_enabled,
        controls,
    }
}
