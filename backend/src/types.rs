use serde::{Deserialize, Serialize};

mod board_status;
mod network;
pub use board_status::*;
pub use network::*;

/// Every variant exists in every station mode. Client commands that only
/// exist in HITL (or HITL and test fire) are refused when deserialized in
/// another mode, with the same "unknown variant" error the per-mode builds
/// gave, so the wire contract per mode is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(remote = "Self")]
#[repr(u8)]
pub enum TelemetryCommand {
    #[serde(skip)]
    OperatorPhase {
        intent: crate::operator_phase::Intent,
    },
    Postinit,
    Launch,
    Dump,
    Abort,
    NormallyOpen,
    Pilot,
    Igniter,
    IgniterSequence,
    RetractPlumbing,
    Nitrogen,
    NitrogenClose,
    Nitrous,
    NitrousClose,
    ResetSim,
    ContinueFillSequence,
    GroundStationLaunch,
    ToggleButtonInterlock,
    ToggleGroundStationControl,
    ToggleLaunchInterlock,
    TogglePlumbingDelayInterlock,
    ToggleChecklistInterlock,
    ToggleSupplyInterlock,
    ToggleBoardStateProofInterlock,
    TogglePhysicalLaunchMode,
    ToggleAvBayUnderglow,
    ToggleFlightBuzzer,
    ResetLaunchLatch,
    ResetFlightState,
    ResetTClock,
    DeployParachute,
    ExpandParachute,
    ReinitSensors,
    ReinitBarometer,
    ReinitIMU,
    DisableIMU,
    /// Kalman: stop / reset (FC bytes 34/35), every mode with an FC; refused
    /// once the station's Launch was sent (`fc_kalman`).
    KalmanStop,
    KalmanReset,
    /// Kalman: start (FC byte 36), HITL only.
    KalmanStart,
    AdvanceFlightState,
    RewindFlightState,
    StartFill,
    /// Retained pre-auth Fill admission; never accepted from a client.
    #[serde(skip)]
    FillWithRecording {
        origin: std::sync::Arc<crate::fill_recording::Origin>,
    },
    PauseFill,
    CancelFill,
    ValveSelfTest,
    NitrogenTest,
    Turbocharge,
    /// Full fill and dump test (docs/backend/fill-dump-test.md): test fire,
    /// testing and HITL only. The confirmed Start closes Dump and Vent, then
    /// begins the existing fill; Open Dump and Vent runs Cancel fill; End
    /// sends nothing.
    StartFillDumpTest,
    OpenDumpForTest,
    EndFillDumpTest,
    /// An admitted Start or Open Dump and Vent bound to its own request's
    /// operator; never accepted from a client.
    #[serde(skip)]
    FillDumpRequest {
        request: std::sync::Arc<crate::gse::fill_dump::Request>,
    },
    /// Integrated ground test only (docs/integrated-ground-test.md). Enter
    /// is deserializable so the refusal names it, but only the ticketed
    /// `/api/igt/confirm` flow sends it. (IgtLivePyro and IgtDryRun are
    /// retired: a ground test always fires its pyros.)
    IgtEnter,
    IgtExit,
    /// Integrated ground test with the stand's thrust streamed to the FC
    /// (section 13); integrated ground test mode only, ticketed like Enter.
    IgtThrust,
    /// Re-attempt the FC's SD mount and log file (FC byte 33, both images).
    FcSdRetry,
    /// Original physical EDGE identity only; never deserialized from a client.
    #[serde(skip)]
    ColdFlowPanelRelease {
        key: crate::sequence_progress::RunKey,
        generation: u64,
        awaiting_at_edge: bool,
    },
    /// Internal producer intent; never accepted as a client command.
    #[serde(skip)]
    // Production SafetyTask uses direct claimed TX; retain this queued-intent
    // boundary for its real-worker regression without adding production delay.
    #[cfg_attr(not(test), allow(dead_code))]
    AutomaticAbort {
        generation: u64,
    },
    /// Authenticated server admission envelope; never accepted from a client.
    #[serde(skip)]
    QueuedOperator {
        recovery_origin: Option<crate::operator_queue::manual_origin::Origin>,
        generation: u64,
        launch_revision: Option<u64>,
        command: Box<TelemetryCommand>,
        plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
        /// An admitted Launch press: holds station mode changes until the
        /// worker is done with it or the queued command is discarded.
        launch_hold: Option<crate::launch_mode_gate::LaunchHold>,
    },
    #[serde(skip)]
    AutomaticNitrogenClose {
        generation: u64,
    },
    #[serde(skip)]
    AutomaticNitrousClose {
        generation: u64,
    },
}

impl Serialize for TelemetryCommand {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        TelemetryCommand::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for TelemetryCommand {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let command = TelemetryCommand::deserialize(deserializer)?;
        let mode = crate::runtime_mode::current();
        if command.available_in(mode) {
            Ok(command)
        } else {
            Err(serde::de::Error::unknown_variant(
                crate::sequences::command_name(&command),
                client_command_names(mode),
            ))
        }
    }
}

/// Client-deserializable variants in declaration order, as serde lists them
/// in an "unknown variant" error for the given mode.
const NORMAL_CLIENT_COMMANDS: &[&str] = &[
    "Postinit",
    "Launch",
    "Dump",
    "Abort",
    "NormallyOpen",
    "Pilot",
    "Igniter",
    "RetractPlumbing",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
    "ResetSim",
    "ContinueFillSequence",
    "ToggleAvBayUnderglow",
    "ToggleFlightBuzzer",
    "ResetTClock",
    "ReinitSensors",
    "ReinitBarometer",
    "ReinitIMU",
    "DisableIMU",
    "KalmanStop",
    "KalmanReset",
    "StartFill",
    "PauseFill",
    "CancelFill",
    "ValveSelfTest",
    "NitrogenTest",
    "Turbocharge",
    "FcSdRetry",
];
/// The fill and dump test's controls (test fire, testing and HITL only).
const FILL_DUMP_CLIENT_COMMANDS: &[&str] = &crate::gse::fill_dump::COMMANDS;
/// Joins two command lists at compile time.
const fn joined<const N: usize>(a: &[&'static str], b: &[&'static str]) -> [&'static str; N] {
    assert!(a.len() + b.len() == N);
    let mut out = [""; N];
    let mut i = 0;
    while i < a.len() {
        out[i] = a[i];
        i += 1;
    }
    let mut j = 0;
    while j < b.len() {
        out[i + j] = b[j];
        j += 1;
    }
    out
}
const TESTING_CLIENT_COMMAND_ARRAY: [&str;
    NORMAL_CLIENT_COMMANDS.len() + FILL_DUMP_CLIENT_COMMANDS.len()] =
    joined(NORMAL_CLIENT_COMMANDS, FILL_DUMP_CLIENT_COMMANDS);
/// The normal list plus the fill and dump test (derived, so it cannot drift).
const TESTING_CLIENT_COMMANDS: &[&str] = &TESTING_CLIENT_COMMAND_ARRAY;
const IGT_CLIENT_COMMANDS: &[&str] = &[
    "Postinit",
    "Launch",
    "Dump",
    "Abort",
    "NormallyOpen",
    "Pilot",
    "Igniter",
    "RetractPlumbing",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
    "ResetSim",
    "ContinueFillSequence",
    "ToggleAvBayUnderglow",
    "ToggleFlightBuzzer",
    "ResetTClock",
    "ReinitSensors",
    "ReinitBarometer",
    "ReinitIMU",
    "DisableIMU",
    "KalmanStop",
    "KalmanReset",
    "StartFill",
    "PauseFill",
    "CancelFill",
    "ValveSelfTest",
    "NitrogenTest",
    "Turbocharge",
    "IgtEnter",
    "IgtExit",
    "IgtThrust",
    "FcSdRetry",
];
const TEST_FIRE_CLIENT_COMMANDS: &[&str] = &[
    "Postinit",
    "Launch",
    "Dump",
    "Abort",
    "NormallyOpen",
    "Pilot",
    "Igniter",
    "RetractPlumbing",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
    "ResetSim",
    "ContinueFillSequence",
    "GroundStationLaunch",
    "ToggleAvBayUnderglow",
    "ToggleFlightBuzzer",
    "ResetTClock",
    "AdvanceFlightState",
    "RewindFlightState",
    "StartFill",
    "PauseFill",
    "CancelFill",
    "ValveSelfTest",
    "NitrogenTest",
    "Turbocharge",
    "StartFillDumpTest",
    "OpenDumpForTest",
    "EndFillDumpTest",
];
const HITL_CLIENT_COMMANDS: &[&str] = &[
    "Postinit",
    "Launch",
    "Dump",
    "Abort",
    "NormallyOpen",
    "Pilot",
    "Igniter",
    "IgniterSequence",
    "RetractPlumbing",
    "Nitrogen",
    "NitrogenClose",
    "Nitrous",
    "NitrousClose",
    "ResetSim",
    "ContinueFillSequence",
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
    "StartFill",
    "PauseFill",
    "CancelFill",
    "ValveSelfTest",
    "NitrogenTest",
    "Turbocharge",
    "StartFillDumpTest",
    "OpenDumpForTest",
    "EndFillDumpTest",
    "IgtEnter",
    "IgtExit",
    "FcSdRetry",
];
pub(crate) fn client_command_names(mode: crate::station_mode::Mode) -> &'static [&'static str] {
    use crate::station_mode::Mode;
    match mode {
        Mode::Hitl => HITL_CLIENT_COMMANDS,
        Mode::TestFire => TEST_FIRE_CLIENT_COMMANDS,
        Mode::Normal => NORMAL_CLIENT_COMMANDS,
        Mode::Testing => TESTING_CLIENT_COMMANDS,
        Mode::IntegratedGroundTest => IGT_CLIENT_COMMANDS,
    }
}

impl TelemetryCommand {
    /// Whether the build for `mode` had this variant.
    pub(crate) fn available_in(&self, mode: crate::station_mode::Mode) -> bool {
        use crate::station_mode::Mode;
        match self {
            TelemetryCommand::GroundStationLaunch
            | TelemetryCommand::AdvanceFlightState
            | TelemetryCommand::RewindFlightState => matches!(mode, Mode::Hitl | Mode::TestFire),
            TelemetryCommand::IgtEnter | TelemetryCommand::IgtExit => {
                matches!(mode, Mode::IntegratedGroundTest | Mode::Hitl)
            }
            TelemetryCommand::IgtThrust => matches!(mode, Mode::IntegratedGroundTest),
            TelemetryCommand::StartFillDumpTest
            | TelemetryCommand::OpenDumpForTest
            | TelemetryCommand::EndFillDumpTest => crate::gse::fill_dump::mode_allows(mode),
            // The FC is present in every mode but test fire.
            TelemetryCommand::FcSdRetry
            | TelemetryCommand::ReinitSensors
            | TelemetryCommand::ReinitBarometer
            | TelemetryCommand::ReinitIMU
            | TelemetryCommand::DisableIMU
            | TelemetryCommand::KalmanStop
            | TelemetryCommand::KalmanReset => mode != Mode::TestFire,
            TelemetryCommand::OperatorPhase { .. }
            | TelemetryCommand::IgniterSequence
            | TelemetryCommand::ToggleButtonInterlock
            | TelemetryCommand::ToggleGroundStationControl
            | TelemetryCommand::ToggleLaunchInterlock
            | TelemetryCommand::TogglePlumbingDelayInterlock
            | TelemetryCommand::ToggleChecklistInterlock
            | TelemetryCommand::ToggleSupplyInterlock
            | TelemetryCommand::ToggleBoardStateProofInterlock
            | TelemetryCommand::TogglePhysicalLaunchMode
            | TelemetryCommand::ResetLaunchLatch
            | TelemetryCommand::ResetFlightState
            | TelemetryCommand::DeployParachute
            | TelemetryCommand::ExpandParachute
            | TelemetryCommand::KalmanStart => mode == Mode::Hitl,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[repr(u8)]
pub enum FlightState {
    Startup = 0,
    Idle = 1,
    PreFill = 2,
    FillTest = 3,
    NitrogenFill = 4,
    NitrousFill = 5,
    Armed = 6,
    Launch = 7,
    Ascent = 8,
    Coast = 9,
    Apogee = 10,
    #[serde(alias = "ParachuteDeploy")]
    Descent = 11,
    Reefing = 12,
    Landed = 13,
    Recovery = 14,
    Aborted = 15,
    /// The FC is flying (its Ascent..Reefing). Network value 16; the FC's
    /// detailed phase reaches the GS only through its own state report.
    InFlight = 16,
}

/// The only FLIGHT_STATE values that may ever be on the network (the
/// state-split contract, set (a)). Every GS FLIGHT_STATE write is built from
/// one of these; fill sub-phases and turbocharge stay GS-internal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum NetworkFlightState {
    Startup = 0,
    Idle = 1,
    Fill = 2,
    Armed = 6,
    Launch = 7,
    Landed = 13,
    Aborted = 15,
    InFlight = 16,
}

impl NetworkFlightState {
    pub const ALL: [NetworkFlightState; 8] = [
        Self::Startup,
        Self::Idle,
        Self::Fill,
        Self::Armed,
        Self::Launch,
        Self::Landed,
        Self::Aborted,
        Self::InFlight,
    ];
    /// A set-(a) wire byte; retired and unknown values are None.
    pub fn from_u8(value: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|state| *state as u8 == value)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Startup => "Startup",
            Self::Idle => "Idle",
            Self::Fill => "Fill",
            Self::Armed => "Armed",
            Self::Launch => "Launch",
            Self::Landed => "Landed",
            Self::Aborted => "Aborted",
            Self::InFlight => "In flight",
        }
    }
    /// The GS-internal state a received network value means when the GS has
    /// no finer detail of its own: Fill starts at PreFill.
    pub fn local(self) -> FlightState {
        match self {
            Self::Startup => FlightState::Startup,
            Self::Idle => FlightState::Idle,
            Self::Fill => FlightState::PreFill,
            Self::Armed => FlightState::Armed,
            Self::Launch => FlightState::Launch,
            Self::Landed => FlightState::Landed,
            Self::Aborted => FlightState::Aborted,
            Self::InFlight => FlightState::InFlight,
        }
    }
}

impl FlightState {
    /// What this GS-internal (or FC-detailed) state is on the network.
    pub fn network(self) -> NetworkFlightState {
        use FlightState as F;
        match self {
            F::Startup => NetworkFlightState::Startup,
            F::Idle => NetworkFlightState::Idle,
            F::PreFill | F::FillTest | F::NitrogenFill | F::NitrousFill => NetworkFlightState::Fill,
            F::Armed => NetworkFlightState::Armed,
            F::Launch => NetworkFlightState::Launch,
            F::Ascent | F::Coast | F::Apogee | F::Descent | F::Reefing | F::InFlight => {
                NetworkFlightState::InFlight
            }
            F::Landed | F::Recovery => NetworkFlightState::Landed,
            F::Aborted => NetworkFlightState::Aborted,
        }
    }
    /// The GS-only fill sub-phase, None outside Fill.
    pub fn fill_phase(self) -> Option<FlightState> {
        matches!(
            self,
            FlightState::PreFill
                | FlightState::FillTest
                | FlightState::NitrogenFill
                | FlightState::NitrousFill
        )
        .then_some(self)
    }
    /// Ascent..Reefing, or InFlight when the FC's detailed phase is unknown.
    pub fn is_in_flight(self) -> bool {
        self.network() == NetworkFlightState::InFlight
    }
}

#[cfg(test)]
mod flight_state_wire_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn every_wire_state_matches_the_captured_fc_producer_contract() {
        let contract: serde_json::Value =
            serde_json::from_str(include_str!("test-fixtures/fc-global-state-contract.json"))
                .unwrap();
        for (wire, expected) in contract["global_states"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let state = u8_to_flight_state(wire as u8).unwrap();
            assert_eq!(state as usize, wire);
            assert_eq!(serde_json::to_value(state).unwrap(), *expected);
        }
        assert_eq!(u8_to_flight_state(16), Some(FlightState::InFlight));
        assert_eq!(u8_to_flight_state(17), None);
        assert_eq!(u8_to_flight_state(255), None);
        let legacy: FlightState = serde_json::from_str("\"ParachuteDeploy\"").unwrap();
        assert_eq!(legacy, FlightState::Descent);
        assert_eq!(legacy as u8, 11);
    }

    /// The state-split contract: only set (a) is ever built for the wire.
    #[test]
    fn every_local_state_maps_to_a_set_a_network_value() {
        let set_a = [0u8, 1, 2, 6, 7, 13, 15, 16];
        let network: Vec<u8> = NetworkFlightState::ALL.iter().map(|s| *s as u8).collect();
        assert_eq!(network, set_a);
        for code in 0..=16u8 {
            let local = u8_to_flight_state(code).unwrap();
            assert!(set_a.contains(&(local.network() as u8)), "{local:?}");
        }
        use FlightState as F;
        for fill in [F::PreFill, F::FillTest, F::NitrogenFill, F::NitrousFill] {
            assert_eq!(fill.network(), NetworkFlightState::Fill);
            assert_eq!(fill.fill_phase(), Some(fill));
        }
        for flying in [
            F::Ascent,
            F::Coast,
            F::Apogee,
            F::Descent,
            F::Reefing,
            F::InFlight,
        ] {
            assert_eq!(flying.network(), NetworkFlightState::InFlight);
            assert!(flying.is_in_flight());
        }
        assert_eq!(F::Recovery.network(), NetworkFlightState::Landed);
        assert_eq!(F::Idle.fill_phase(), None);
        for state in NetworkFlightState::ALL {
            assert_eq!(state.local().network(), state);
        }
    }

    #[test]
    fn retired_wire_values_map_to_the_nearest_network_value_and_log_once() {
        let sender = "FC";
        assert_eq!(
            network_flight_state_from_wire(16, sender),
            Some(NetworkFlightState::InFlight)
        );
        assert_eq!(
            network_flight_state_from_wire(2, sender),
            Some(NetworkFlightState::Fill)
        );
        for (value, expected) in [
            (3, NetworkFlightState::Fill),
            (4, NetworkFlightState::Fill),
            (5, NetworkFlightState::Fill),
            (8, NetworkFlightState::InFlight),
            (9, NetworkFlightState::InFlight),
            (10, NetworkFlightState::InFlight),
            (11, NetworkFlightState::InFlight),
            (12, NetworkFlightState::InFlight),
            (14, NetworkFlightState::Landed),
        ] {
            assert_eq!(
                network_flight_state_from_wire(value, sender),
                Some(expected),
                "{value}"
            );
            assert_ne!(
                retired_flight_states_seen_for_test() & (1 << value),
                0,
                "{value} logged"
            );
            assert!(
                !note_retired_flight_state(value, sender, expected),
                "{value} is logged only once"
            );
        }
        assert_eq!(network_flight_state_from_wire(17, sender), None);
        assert_eq!(network_flight_state_from_wire(255, sender), None);
    }

    #[test]
    fn legacy_phase_settings_preserve_numeric_meaning_without_repeated_migration() {
        let mut phases = BTreeMap::from([("ParachuteDeploy".into(), 11), ("Descent".into(), 12)]);
        normalize_phase_map(&mut phases, 0).unwrap();
        assert_eq!(
            phases,
            BTreeMap::from([("Descent".into(), 11), ("Reefing".into(), 12)])
        );
        let migrated = phases.clone();
        normalize_phase_map(&mut phases, FLIGHT_PHASE_VERSION).unwrap();
        assert_eq!(phases, migrated);
        let mut conflict = BTreeMap::from([("Descent".into(), 1), ("Reefing".into(), 2)]);
        let original = conflict.clone();
        assert!(normalize_phase_map(&mut conflict, 0).is_err());
        assert_eq!(conflict, original);
        assert!(normalize_phase_map(&mut conflict, 2).is_err());
        assert_eq!(conflict, original);
    }
}
