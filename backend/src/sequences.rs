use crate::rocket_commands::{ActuatorBoardCommands, ValveBoardCommands};
use crate::state::{AppState, UMBILICAL_PENDING_VALVE_TIMEOUT};
use crate::types::{FlightState, TelemetryCommand};
use crate::web::emit_warning;
use crate::{fill_targets, loadcell};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

mod commands;
mod control_flags;
mod control_helpers;
mod policy_build;
mod runtime_update;
pub use commands::*;
pub use control_flags::*;
pub(crate) use control_helpers::*;
pub use policy_build::*;
use runtime_update::*;

pub const KEY_ENABLE_PIN: u8 = 25;
pub const SOFTWARE_DISABLE_PIN: u8 = 8;
const DEFAULT_NITROGEN_PRESSURE_TARGET_PSI: f32 = 120.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NitrogenAutocloseMode {
    Pressure,
    Weight,
    Both,
    Either,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlinkMode {
    None,
    Slow,
    Fast,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionControl {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Set when the only reason this control is disabled is one the
    /// clients show when someone tries it, not beforehand (the proximity
    /// lock): a short message for that attempt; `disabled_reason` holds the
    /// detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_message: Option<String>,
    pub cmd: String,
    pub enabled: bool,
    pub blink: BlinkMode,
    pub actuated: Option<bool>,
    /// Stored request for network-variable outputs (underglow, buzzer);
    /// `actuated` stays None until the network carries this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<bool>,
    /// Network-variable outputs only: "Waiting for network confirmation"
    /// while the GS has seen no network value for the variable at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_note: Option<String>,
    /// A timed physical operation behind this control (the QD retraction),
    /// as the owning board reports it. Presentation only: it never enables,
    /// confirms or admits anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<ControlProgress>,
    /// This press needs the operator's confirmation now: show the dialog,
    /// then send `{"command": cmd, "confirm": id}` to `POST /api/command`.
    /// The station refuses the plain press while it is set (a supply open
    /// during a seeded FC hold, `gse::overpressure::supply_open_refusal`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<CommandConfirm>,
}

/// A press's confirmation dialog, served with the control while it applies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandConfirm {
    /// Sent back with the confirmed press.
    pub id: String,
    pub title: String,
    pub message: String,
    pub button: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ControlProgressState {
    /// The station sent the request; the board has not yet reported it running.
    Starting,
    /// The board reports the operation running.
    Running,
    /// The board reports the operation completed.
    Completed,
    /// The operation was stopped, faulted or never started.
    Failed,
    /// The operation should be over but the board never confirmed it.
    Unconfirmed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlProgress {
    pub state: ControlProgressState,
    /// The owning board reported this state. False for the station's own
    /// estimate from what it sent.
    #[serde(default)]
    pub confirmed: bool,
    /// Time the board reported left in the move, aged by the time since that
    /// report. Absent when the board reports no timed move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Recover station in the action policy: present only while the station's own
/// Abort latch is set. `disabled_reason` is None when it may run now.
/// Presentation only; the request checks everything again.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StationRecoveryView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// Where an Aborted station goes: Startup, or Idle in HITL.
    pub target_state_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionPolicyMsg {
    #[serde(default)]
    pub local_phase_controls: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_phase_controls_reason: Option<String>,
    /// A Launch press held behind the opt-in loadcell zero. Presentation only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_zero: Option<crate::auto_zero::before_launch::Status>,
    /// Recover station (the "RecoverStation" Actions entry); see StationRecoveryView.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_recovery: Option<StationRecoveryView>,
    /// HITL: a Launch was sent and Reset all boards has not completed since;
    /// the app shows the message at a press of one of `commands`.
    /// Presentation only: it never enables, refuses or changes a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hitl_launch_reset: Option<crate::hitl_launch_watch::Warning>,
    pub key_enabled: bool,
    pub software_buttons_enabled: bool,
    pub controls: Vec<ActionControl>,
    /// The station's per-command flags (control_flags.rs), written with
    /// every serialized policy.
    #[serde(default)]
    pub command_flags: DeclaredCommandFlags,
}

fn backend_blink_for(enabled: bool, recommended: Option<&BlinkMode>) -> BlinkMode {
    if !enabled {
        return BlinkMode::None;
    }
    if let Some(blink) = recommended {
        return blink.clone();
    }
    BlinkMode::None
}

/// Publish explanations from the same server policy that denied the command.
/// Presentation metadata never changes admission or enables a control.
pub(crate) fn explain_disabled_policy(policy: &mut ActionPolicyMsg) {
    for control in &mut policy.controls {
        if control.enabled {
            control.disabled_reason = None;
            continue;
        }
        if control.disabled_reason.is_some() {
            continue;
        }
        control.disabled_reason = Some(
            if matches!(
                control.cmd.as_str(),
                "AdvanceFlightState" | "RewindFlightState"
            ) && policy.local_phase_controls_reason.is_some()
            {
                policy.local_phase_controls_reason.clone().unwrap()
            } else if !policy.key_enabled {
                "GroundStation key control is disabled.".into()
            } else if !policy.software_buttons_enabled {
                "Software controls are disabled by GroundStation.".into()
            } else {
                "This command is unavailable under the current GroundStation policy.".into()
            },
        );
    }
}
/// ABORT is always offered (Rylan, 2026-12-29): never greyed, never given a
/// reason, an attempt message or a confirmation, for any account allowed to
/// send it, whatever the phase, locks, interlocks, boards or link. The
/// station admits a manual Abort under every policy (`web::commands`,
/// `command_proxy::submit`), so the policy must not say otherwise. Applied
/// last to every served policy, the primary's own, an RRLS takeover and an
/// RRLS mirror of the primary (stale or absent included). Clients hide it
/// only for accounts that may never send it (`allowed_commands`).
pub(crate) fn offer_abort(policy: &mut ActionPolicyMsg) {
    if !policy.controls.iter().any(|c| c.cmd == "Abort") {
        policy.controls.push(ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: None,
            requested: None,
            network_note: None,
            progress: None,
            cmd: "Abort".into(),
            enabled: true,
            blink: BlinkMode::None,
            actuated: None,
        });
    }
    for control in policy.controls.iter_mut().filter(|c| c.cmd == "Abort") {
        control.enabled = true;
        control.disabled_reason = None;
        control.attempt_message = None;
        control.confirm = None;
    }
}
pub(crate) fn is_station_utility_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "ToggleAvBayUnderglow" | "ToggleFlightBuzzer" | "ResetTClock"
    )
}

fn default_command_actuated(cmd: &str) -> Option<bool> {
    match cmd {
        "ResetSim" => Some(true),
        "ToggleAvBayUnderglow" | "ToggleFlightBuzzer" => None,
        _ => None,
    }
}

/// Underglow and buzzer are SEDSnet network variables with no owner board:
/// the view compares the GS request with the value seen on the network.
pub(crate) fn network_output_view(
    cmd: &str,
) -> Option<crate::network_variables::NetworkOutputView> {
    use crate::network_variables::NetworkOutput;
    let output = match cmd {
        "ToggleAvBayUnderglow" => NetworkOutput::Underglow,
        "ToggleFlightBuzzer" => NetworkOutput::FlightBuzzer,
        _ => return None,
    };
    Some(crate::network_variables::network_output_view(output))
}

pub(crate) const WAITING_FOR_NETWORK: &str = "Waiting for network confirmation";

/// Note for an unconfirmed network-variable output: only when the GS has no
/// network value for the variable at all. Otherwise the plain "Unconfirmed"
/// state applies and no note is sent.
pub(crate) fn network_output_note(
    view: crate::network_variables::NetworkOutputView,
) -> Option<String> {
    (view.confirmed.is_none() && !view.readback_seen).then(|| WAITING_FOR_NETWORK.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistentNotification {
    pub id: u64,
    pub timestamp_ms: i64,
    pub message: String,
    pub persistent: bool,
    #[serde(default)]
    pub action_label: Option<String>,
    #[serde(default)]
    pub action_cmd: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SequenceStep {
    SetupValves,
    NitrogenFill,
    CloseNitrogen,
    NitrogenLeakCheck,
    DumpNitrogen,
    CloseDump,
    AwaitFillTestDecision,
    RecoverNitrogenClose,
    RecoverNitrogenVent,
    RecoverNitrogenCloseDump,
    OpenNitrous,
    NitrousSoak,
    CloseNitrous,
    RecoverNitrousClose,
    RecoverNitrousVent,
    RecoverNitrousCloseDump,
    CloseNormallyOpen,
    RetractFillLines,
    ArmedReady,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SequencePolicyState {
    pub generation: u64,
    pub step: SequenceStep,
    pub calibration_ready: bool,
}

impl Default for SequencePolicyState {
    fn default() -> Self {
        Self {
            generation: 0,
            step: SequenceStep::SetupValves,
            calibration_ready: false,
        }
    }
}

#[derive(Clone, Debug)]
struct SequenceConfig {
    leak_check_duration: Duration,
    nitrous_soak_duration: Duration,
    nitrous_level_duration: Duration,
    manual_close_target_tolerance_kg: f32,
    nitrogen_pressure_target_psi: f32,
    nitrogen_target_mass_kg: Option<f32>,
    nitrogen_autoclose_mode: NitrogenAutocloseMode,
    nitrous_pressure_min_psi: f32,
    nitrous_rise_epsilon_psi: f32,
    dump_pressure_max_psi: f32,
    max_leak_drop_psi: f32,
    max_leak_mass_delta_kg: f32,
    allowed_hold_drop_psi_per_min: f32,
    allowed_hold_mass_drop_kg_per_min: f32,
    nitrous_weight_rise_epsilon_kg: f32,
    empty_mass_noise_allowance_kg: f32,
    calibration_pressure_min_psi: f32,
    calibration_pressure_max_psi: f32,
    calibration_mass_min_kg: f32,
    calibration_mass_max_kg: f32,
    key_required: bool,
    key_enable_pin: u8,
    software_disable_pin: u8,
}

impl SequenceConfig {
    fn from_env() -> Self {
        let fill_cfg = fill_targets::load_or_default();
        let leak_check_duration = std::env::var("GS_SEQUENCE_LEAK_CHECK_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(30));

        let pressure_min_psi = std::env::var("GS_SEQUENCE_PRESSURE_MIN_PSI")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(10.0);

        let manual_close_target_tolerance_kg =
            std::env::var("GS_SEQUENCE_MANUAL_CLOSE_TARGET_TOLERANCE_KG")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(5.0)
                .max(0.0);

        let nitrogen_pressure_target_psi =
            std::env::var("GS_SEQUENCE_NITROGEN_PRESSURE_TARGET_PSI")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(fill_cfg.nitrogen.target_pressure_psi)
                .max(
                    DEFAULT_NITROGEN_PRESSURE_TARGET_PSI.min(fill_cfg.nitrogen.target_pressure_psi),
                );

        let nitrous_pressure_min_psi = std::env::var("GS_SEQUENCE_NITROUS_PRESSURE_MIN_PSI")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(fill_cfg.nitrous.target_pressure_psi.max(pressure_min_psi));

        let nitrogen_target_mass_kg = std::env::var("GS_SEQUENCE_NITROGEN_TARGET_MASS_KG")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|v| v.abs() >= 0.01)
            .or(Some(fill_cfg.nitrogen.target_mass_kg));

        let nitrogen_autoclose_mode = std::env::var("GS_SEQUENCE_NITROGEN_AUTOCLOSE_MODE")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .and_then(|value| match value.as_str() {
                "pressure" => Some(NitrogenAutocloseMode::Pressure),
                "weight" => Some(NitrogenAutocloseMode::Weight),
                "both" => Some(NitrogenAutocloseMode::Both),
                "either" | "any" => Some(NitrogenAutocloseMode::Either),
                _ => None,
            })
            .unwrap_or_else(|| {
                if nitrogen_target_mass_kg.is_some() {
                    NitrogenAutocloseMode::Either
                } else {
                    NitrogenAutocloseMode::Pressure
                }
            });

        let dump_pressure_max_psi = std::env::var("GS_SEQUENCE_DUMP_PRESSURE_MAX_PSI")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(5.0);

        let nitrous_soak_duration = std::env::var("GS_SEQUENCE_NITROUS_SOAK_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(30));

        let nitrous_level_duration = std::env::var("GS_SEQUENCE_NITROUS_LEVEL_SEC")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(3));

        let nitrous_rise_epsilon_psi = std::env::var("GS_SEQUENCE_NITROUS_RISE_EPSILON_PSI")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(0.15);

        let max_leak_drop_psi = std::env::var("GS_SEQUENCE_MAX_LEAK_DROP_PSI")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(1.0);

        let max_leak_mass_delta_kg = std::env::var("GS_SEQUENCE_MAX_LEAK_MASS_DELTA_KG")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(0.15);

        let allowed_hold_drop_psi_per_min =
            std::env::var("GS_SEQUENCE_ALLOWED_HOLD_DROP_PSI_PER_MIN")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(0.2);

        let allowed_hold_mass_drop_kg_per_min =
            std::env::var("GS_SEQUENCE_ALLOWED_HOLD_MASS_DROP_KG_PER_MIN")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(0.03);

        let nitrous_weight_rise_epsilon_kg =
            std::env::var("GS_SEQUENCE_NITROUS_WEIGHT_RISE_EPSILON_KG")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(0.03);

        let empty_mass_noise_allowance_kg = std::env::var("GS_SEQUENCE_EMPTY_MASS_NOISE_KG")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(3.0)
            .max(0.0);

        let calibration_pressure_min_psi =
            std::env::var("GS_SEQUENCE_CALIBRATION_PRESSURE_MIN_PSI")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(0.0);

        let calibration_pressure_max_psi =
            std::env::var("GS_SEQUENCE_CALIBRATION_PRESSURE_MAX_PSI")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(3000.0)
                .max(calibration_pressure_min_psi);

        let calibration_mass_min_kg = std::env::var("GS_SEQUENCE_CALIBRATION_MASS_MIN_KG")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(-empty_mass_noise_allowance_kg);

        let calibration_mass_max_kg = std::env::var("GS_SEQUENCE_CALIBRATION_MASS_MAX_KG")
            .ok()
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or_else(|| {
                fill_cfg
                    .nitrous
                    .target_mass_kg
                    .max(fill_cfg.nitrogen.target_mass_kg)
                    .max(loadcell::DEFAULT_FULL_MASS_KG)
                    + empty_mass_noise_allowance_kg
            })
            .max(calibration_mass_min_kg);

        let key_required = if cfg!(feature = "raspberry_pi") {
            std::env::var("GS_KEY_REQUIRED")
                .ok()
                .as_deref()
                .unwrap_or("1")
                != "0"
        } else {
            std::env::var("GS_KEY_REQUIRED")
                .ok()
                .as_deref()
                .unwrap_or("0")
                != "0"
        };

        let key_enable_pin = std::env::var("GS_KEY_ENABLE_PIN")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(KEY_ENABLE_PIN);

        let software_disable_pin = std::env::var("GS_SOFTWARE_DISABLE_PIN")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(SOFTWARE_DISABLE_PIN);

        Self {
            leak_check_duration,
            nitrous_soak_duration,
            nitrous_level_duration,
            manual_close_target_tolerance_kg,
            nitrogen_pressure_target_psi,
            nitrogen_target_mass_kg,
            nitrogen_autoclose_mode,
            nitrous_pressure_min_psi,
            nitrous_rise_epsilon_psi,
            dump_pressure_max_psi,
            max_leak_drop_psi,
            max_leak_mass_delta_kg,
            allowed_hold_drop_psi_per_min,
            allowed_hold_mass_drop_kg_per_min,
            nitrous_weight_rise_epsilon_kg,
            empty_mass_noise_allowance_kg,
            calibration_pressure_min_psi,
            calibration_pressure_max_psi,
            calibration_mass_min_kg,
            calibration_mass_max_kg,
            key_required,
            key_enable_pin,
            software_disable_pin,
        }
    }
}

#[derive(Clone, Debug)]
struct SequenceRuntime {
    generation: u64,
    step: SequenceStep,
    next_step_after_dump: Option<SequenceStep>,
    step_started_at: Option<Instant>,
    pressure_at_close_psi: Option<f32>,
    mass_at_close_kg: Option<f32>,
    notified_leak_pass: bool,
    notified_armed: bool,
    warned_rapid_drop: bool,
    warned_mass_shift: bool,
    rapid_drop_notification_id: Option<u64>,
    mass_shift_notification_id: Option<u64>,
    leak_fail_notification_id: Option<u64>,
    notified_close_nitrous: bool,
    notified_close_normally_open: bool,
    nitrous_level_since: Option<Instant>,
    last_nitrous_pressure_psi: Option<f32>,
    last_nitrous_mass_kg: Option<f32>,
    notified_retract_fill_lines: bool,
    auto_close_nitrogen_sent: bool,
    auto_close_nitrous_sent: bool,
    notified_reopen_normally_open: bool,
    notified_nitrogen_dump_recovery: bool,
    notified_nitrogen_recovery_vent: bool,
    notified_nitrogen_recovery_close_dump: bool,
    notified_nitrous_dump_recovery: bool,
    notified_nitrous_recovery_vent: bool,
    notified_nitrous_recovery_close_dump: bool,
    calibration_ready: bool,
    calibration_block_notification_id: Option<u64>,
    calibration_block_message: Option<String>,
}

impl Default for SequenceRuntime {
    fn default() -> Self {
        Self {
            generation: 0,
            step: SequenceStep::SetupValves,
            next_step_after_dump: None,
            step_started_at: None,
            pressure_at_close_psi: None,
            mass_at_close_kg: None,
            notified_leak_pass: false,
            notified_armed: false,
            warned_rapid_drop: false,
            warned_mass_shift: false,
            rapid_drop_notification_id: None,
            mass_shift_notification_id: None,
            leak_fail_notification_id: None,
            notified_close_nitrous: false,
            notified_close_normally_open: false,
            nitrous_level_since: None,
            last_nitrous_pressure_psi: None,
            last_nitrous_mass_kg: None,
            notified_retract_fill_lines: false,
            auto_close_nitrogen_sent: false,
            auto_close_nitrous_sent: false,
            notified_reopen_normally_open: false,
            notified_nitrogen_dump_recovery: false,
            notified_nitrogen_recovery_vent: false,
            notified_nitrogen_recovery_close_dump: false,
            notified_nitrous_dump_recovery: false,
            notified_nitrous_recovery_vent: false,
            notified_nitrous_recovery_close_dump: false,
            calibration_ready: false,
            calibration_block_notification_id: None,
            calibration_block_message: None,
        }
    }
}

impl SequenceRuntime {
    fn for_generation(generation: u64) -> Self {
        Self {
            generation,
            ..Self::default()
        }
    }

    fn bind_generation(&mut self, generation: u64) -> bool {
        if self.generation == generation {
            return false;
        }
        *self = Self::for_generation(generation);
        true
    }

    fn policy_state(&self) -> SequencePolicyState {
        SequencePolicyState {
            generation: self.generation,
            step: self.step,
            calibration_ready: self.calibration_ready,
        }
    }

    fn from_policy_state(policy: SequencePolicyState) -> Self {
        Self {
            generation: policy.generation,
            step: policy.step,
            calibration_ready: policy.calibration_ready,
            ..Self::default()
        }
    }
}

/// Own all state publication from a legacy tick, not only its queued closes.
/// Recovery quiesces this existing owner count before changing the epoch.
fn begin_sequence_tick(
    state: &AppState,
    runtime: &mut SequenceRuntime,
    last_flight_state: &mut Option<FlightState>,
) -> Option<crate::automatic_flight_state::Observation> {
    let claim = crate::automatic_flight_state::Observation::begin(state)?;
    let generation = claim.generation();
    if runtime.bind_generation(generation) {
        *last_flight_state = None;
    }
    Some(claim)
}

#[cfg(test)]
mod network_note_tests {
    use super::*;
    use crate::network_variables::NetworkOutputView;

    #[test]
    fn network_outputs_have_no_owner_board_text() {
        assert!(network_output_view("ToggleAvBayUnderglow").is_some());
        assert!(network_output_view("ToggleFlightBuzzer").is_some());
        assert!(network_output_view("Launch").is_none());
        let none = NetworkOutputView {
            requested: true,
            confirmed: None,
            readback_seen: false,
        };
        assert_eq!(
            network_output_note(none).as_deref(),
            Some(WAITING_FOR_NETWORK)
        );
        let stale = NetworkOutputView {
            readback_seen: true,
            ..none
        };
        assert_eq!(
            network_output_note(stale),
            None,
            "plain Unconfirmed carries no note"
        );
        let ok = NetworkOutputView {
            requested: true,
            confirmed: Some(true),
            readback_seen: true,
        };
        assert_eq!(network_output_note(ok), None);
        for view in [none, stale, ok] {
            let note = network_output_note(view).unwrap_or_default();
            assert!(
                !note.contains("Board") && !note.contains("reconnect") && !note.contains("Owner")
            );
        }
    }

    #[test]
    fn network_note_round_trips_and_is_omitted_when_absent() {
        let mut control = ActionControl {
            attempt_message: None,
            confirm: None,
            disabled_reason: None,
            requested: None,
            network_note: None,
            progress: None,
            cmd: "ToggleAvBayUnderglow".into(),
            enabled: true,
            blink: BlinkMode::None,
            actuated: None,
        };
        let json = serde_json::to_string(&control).unwrap();
        assert!(!json.contains("network_note") && !json.contains("owner_note"));
        control.network_note = Some(WAITING_FOR_NETWORK.into());
        let json = serde_json::to_string(&control).unwrap();
        assert_eq!(
            serde_json::from_str::<ActionControl>(&json).unwrap(),
            control
        );
    }
}

#[cfg(test)]
mod generation_lifecycle_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod abort_offered_tests;

#[cfg(test)]
mod automatic_phase_tests;

#[cfg(test)]
mod disabled_reason_tests {
    use super::*;
    #[test]
    fn disabled_reasons_are_presentation_only_and_preserve_precise_server_causes() {
        let mut policy: ActionPolicyMsg = serde_json::from_value(serde_json::json!({
            "key_enabled":true,"software_buttons_enabled":true,
            "controls":[{"cmd":"Launch","enabled":false,"blink":"none","actuated":null,
                "disabled_reason":"VB reports Abort; review recovery."},
                {"cmd":"Nitrogen","enabled":true,"blink":"none","actuated":null,
                "disabled_reason":"old blocker"},
                {"cmd":"StartFill","enabled":false,"blink":"none","actuated":null}]
        }))
        .unwrap();
        explain_disabled_policy(&mut policy);
        assert_eq!(
            policy.controls[0].disabled_reason.as_deref(),
            Some("VB reports Abort; review recovery.")
        );
        assert!(policy.controls[1].enabled);
        assert_eq!(policy.controls[1].disabled_reason, None);
        assert!(!policy.controls[2].enabled);
        assert!(
            policy.controls[2]
                .disabled_reason
                .as_deref()
                .unwrap()
                .contains("GroundStation policy")
        );
    }
}
