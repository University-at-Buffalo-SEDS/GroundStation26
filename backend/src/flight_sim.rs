use crate::fill_targets;
use crate::loadcell;
use crate::rocket_commands::{ActuatorBoardCommands, ValveBoardCommands};
use crate::telemetry_task::get_current_timestamp_ms;
use crate::types::TelemetryCommand;
use crate::types::{Board, FlightState};
use rand::RngExt;
use sedsnet::TelemetryResult;
use sedsnet::config::{DataEndpoint, DataType};
use sedsnet::packet::Packet;
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

#[path = "flight_sim/effect_timer.rs"]
mod effect_timer;
#[path = "flight_sim/ground_plant.rs"]
mod ground_plant;

mod attitude;
mod commands;
mod origin;
mod physics;
mod position;
mod runtime;
mod sensors;
pub(crate) use origin::{SimOrigin, current_origin, refresh_origin};
pub(crate) use runtime::*;
pub use sensors::*;

const AV_BAY_SENSOR_PERIOD_MS: u64 = 140;
const FILL_SYSTEM_SENSOR_PERIOD_MS: u64 = 40;
const DAQ_FAST_SENSOR_PERIOD_MS: u64 = 20;
const FLIGHT_STATE_PERIOD_MS: u64 = 1_000;
const LAUNCH_COUNTDOWN_DURATION_MS: u64 = 10_000;
const LAUNCH_IGNITER_START_DELAY_MS: u64 = 5_000;
const LAUNCH_IGNITER_ON_DURATION_MS: u64 = 10_000;
const LAUNCH_PILOT_OPEN_DURATION_MS: u64 = 1_500;
const HOUSEKEEPING_PERIOD_MS: u64 = 900;
const AV_BAY_BATTERY_CUTOFF_V: f32 = 7.3;
const AV_BAY_BATTERY_MAX_V: f32 = 8.4;
const VALVE_BOARD_BATTERY_CUTOFF_V: f32 = 13.6;
const VALVE_BOARD_BATTERY_MAX_V: f32 = 16.8; // 4S at full charge (layout max 16.85)
const FILL_BOX_POWER_CUTOFF_V: f32 = 13.6;
const FILL_BOX_POWER_MAX_V: f32 = 16.8; // 4S at full charge (layout max 16.85)
const LOADCELL_NOISE_KG: f32 = 0.01;
const NITROGEN_PRESSURE_MAX_PSI: f32 = 125.0;
const NITROUS_ROOM_TEMP_SATURATION_PSI: f32 = 745.0;
const NITROUS_NEAR_EMPTY_PSI: f32 = 20.0;
const NITROUS_LIQUID_HOLDUP_FRACTION: f32 = 0.12;
const NITROUS_PRESSURE_RESPONSE_PER_S: f32 = 1.3;
const NITROGEN_PRESSURE_RESPONSE_PER_S: f32 = 1.0;
const NITROGEN_MASS_GAIN_KG_PER_S: f32 = 0.08;
const DUMP_MASS_VENT_KG_PER_S: f32 = 0.55;
const NORMALLY_OPEN_MASS_LEAK_KG_PER_S: f32 = 0.0002;
const DUMP_PRESSURE_BLEED_PSI_PER_S: f32 = 80.0;
const NORMALLY_OPEN_PRESSURE_BLEED_PSI_PER_S: f32 = 0.25;
const GRAVITY_FPS2: f32 = 32.174;
#[derive(Clone, Copy)]
struct SimSensorSpec {
    dtype: DataType,
    sender: Board,
}

#[derive(Clone, Copy)]
enum SimLink {
    AvBay,
    FillSystem,
}

const AV_BAY_GROUND_SENSOR_SEQUENCE: &[SimSensorSpec] = &[
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::IMU_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BAROMETER_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_VOLTAGE,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_CURRENT,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_NAV,
        sender: Board::RFBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_SATELLITE_NUMBER,
        sender: Board::RFBoard,
    },
];
const AV_BAY_ASCENT_SENSOR_SEQUENCE: &[SimSensorSpec] = &[
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::IMU_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::ASCENT_STATE,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BAROMETER_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_VOLTAGE,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_CURRENT,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_NAV,
        sender: Board::RFBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_SATELLITE_NUMBER,
        sender: Board::RFBoard,
    },
];
const AV_BAY_DESCENT_SENSOR_SEQUENCE: &[SimSensorSpec] = &[
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::IMU_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::DESCENT_STATE,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BAROMETER_DATA,
        sender: Board::FlightComputer,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_VOLTAGE,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_CURRENT,
        sender: Board::PowerBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_NAV,
        sender: Board::RFBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::GPS_SATELLITE_NUMBER,
        sender: Board::RFBoard,
    },
];
const FILL_SYSTEM_SENSOR_SEQUENCE: &[SimSensorSpec] = &[
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::FUEL_FLOW,
        sender: Board::DaqBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::OX_TANK_PRESSURE,
        sender: Board::ValveBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_VOLTAGE,
        sender: Board::GatewayBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_CURRENT,
        sender: Board::GatewayBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_VOLTAGE,
        sender: Board::ValveBoard,
    },
    SimSensorSpec {
        dtype: crate::telemetry_schema::types::BATTERY_CURRENT,
        sender: Board::ValveBoard,
    },
];

fn sim_full_mass_kg() -> f32 {
    sim_full_mass_kg_from(
        &fill_targets::load_or_default(),
        &loadcell::load_or_default(),
    )
}

fn sim_full_mass_kg_from(
    fill_cfg: &fill_targets::FillTargetsConfig,
    loadcell_cfg: &loadcell::LoadcellCalibrationFile,
) -> f32 {
    loadcell_cfg
        .full_mass_kg
        .unwrap_or(fill_cfg.nitrous.target_mass_kg)
        .max(0.1)
}

fn sim_nitrogen_target_mass_kg() -> f32 {
    sim_nitrogen_target_mass_kg_from(&fill_targets::load_or_default())
}

fn sim_nitrogen_target_mass_kg_from(fill_cfg: &fill_targets::FillTargetsConfig) -> f32 {
    std::env::var("GS_SEQUENCE_NITROGEN_TARGET_MASS_KG")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or_else(|| fill_cfg.nitrogen.target_mass_kg.max(0.1))
}

fn sim_nitrogen_pressure_ceiling_psi() -> f32 {
    sim_nitrogen_pressure_ceiling_psi_from(&fill_targets::load_or_default())
}

fn sim_nitrogen_pressure_ceiling_psi_from(fill_cfg: &fill_targets::FillTargetsConfig) -> f32 {
    std::env::var("GS_SEQUENCE_NITROGEN_PRESSURE_TARGET_PSI")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| *v > 0.0)
        .map(|target| target + 5.0)
        .unwrap_or(fill_cfg.nitrogen.target_pressure_psi + 5.0)
        .max(NITROGEN_PRESSURE_MAX_PSI)
}

fn sim_nitrogen_pressure_setpoint_psi_from(fill_cfg: &fill_targets::FillTargetsConfig) -> f32 {
    std::env::var("GS_SEQUENCE_NITROGEN_PRESSURE_TARGET_PSI")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(fill_cfg.nitrogen.target_pressure_psi)
        .max(0.0)
}

pub fn effective_fill_targets(
    mut cfg: fill_targets::FillTargetsConfig,
    flight_state: FlightState,
) -> fill_targets::FillTargetsConfig {
    if !crate::runtime_mode::is_testing() || !sim_mode_enabled() {
        return cfg;
    }

    cfg.nitrogen.target_mass_kg = sim_nitrogen_target_mass_kg_from(&cfg);
    cfg.nitrogen.target_pressure_psi = sim_nitrogen_pressure_setpoint_psi_from(&cfg);
    // The calibration's full mass bounds the modeled tank; it is not the fill
    // target (its default, 10 kg, is outside the Launch mass window).
    cfg.nitrous.target_mass_kg = cfg.nitrous.target_mass_kg.max(0.1);
    cfg.nitrous.target_pressure_psi = cfg
        .nitrous
        .target_pressure_psi
        .max(NITROUS_ROOM_TEMP_SATURATION_PSI);

    if matches!(
        flight_state,
        FlightState::PreFill | FlightState::FillTest | FlightState::NitrogenFill
    ) {
        cfg.nitrous = cfg.nitrogen.clone();
    }

    cfg
}

fn nitrogen_pressure_target_psi(loadcell_mass_kg: f32) -> f32 {
    let mass_target = sim_nitrogen_target_mass_kg().max(0.1);
    let fill_frac = (loadcell_mass_kg / mass_target).clamp(0.0, 1.0);
    5.0 + fill_frac * (sim_nitrogen_pressure_ceiling_psi() - 5.0)
}

fn nitrous_equilibrium_pressure_psi(loadcell_mass_kg: f32) -> f32 {
    let fill_target = sim_full_mass_kg();
    let fill_frac = (loadcell_mass_kg / fill_target).clamp(0.0, 1.0);
    if fill_frac >= NITROUS_LIQUID_HOLDUP_FRACTION {
        NITROUS_ROOM_TEMP_SATURATION_PSI
    } else {
        let liquid_frac = (fill_frac / NITROUS_LIQUID_HOLDUP_FRACTION).clamp(0.0, 1.0);
        NITROUS_NEAR_EMPTY_PSI
            + liquid_frac * (NITROUS_ROOM_TEMP_SATURATION_PSI - NITROUS_NEAR_EMPTY_PSI)
    }
}

fn vented_pressure_target_psi(_loadcell_mass_kg: f32, _nitrous_loaded: bool) -> f32 {
    0.0
}

#[derive(Debug)]
struct QueuedPacket {
    packet: Packet,
    origin: Option<crate::testing_board_lifecycle::ReportOrigin>,
}
impl std::ops::Deref for QueuedPacket {
    type Target = Packet;
    fn deref(&self) -> &Packet {
        &self.packet
    }
}
impl QueuedPacket {
    fn into_packet(self) -> Packet {
        if crate::runtime_mode::is_testing()
            && let Some(origin) = self.origin
        {
            crate::testing_board_lifecycle::register_model_report(&self.packet, origin);
        }
        self.packet
    }
}
#[derive(Debug)]
struct FlightSimState {
    recovery: crate::testing_board_lifecycle::Owner,
    expanded_plant: Option<ground_plant::Plant>,
    plant_observation_valid: bool,
    accepted_igniter_source: Option<effect_timer::Owner>,
    flight_state: FlightState,
    // Source provenance only: implicit GS readiness is not a new FC report.
    automatic_idle_volatile: bool,
    launch_sequence_started_ms: Option<u64>,
    actuator_igniter_sequence_started_ms: Option<u64>,
    launch_time_ms: Option<u64>,
    last_state_emit_ms: u64,
    last_av_bay_sensor_emit_ms: u64,
    last_fill_system_sensor_emit_ms: u64,
    last_pressure_transducer_emit_ms: u64,
    last_loadcell_emit_ms: u64,
    last_housekeeping_emit_ms: u64,
    next_av_bay_sensor_idx: usize,
    next_fill_system_sensor_idx: usize,
    ox_tank_pressure_psi: f32,
    fuel_flow_lpm: f32,
    battery_v: f32,
    battery_a: f32,
    altitude_ft: f32,
    velocity_fps: f32,
    accel_g: f32,
    roll_dps: f32,
    pitch_dps: f32,
    yaw_dps: f32,
    /// Metres drifted downwind since Launch (`position.rs`).
    drift_m: f32,
    last_physics_ms: u64,
    av_bay_battery_v: f32,
    valve_board_battery_v: f32,
    valve_board_battery_a: f32,
    fill_box_power_v: f32,
    fill_box_power_a: f32,
    loadcell_mass_kg: f32,
    valves: HashMap<u8, bool>,
    saw_dump_open_after_n2: bool,
    saw_dump_closed_after_n2: bool,
    nitrous_fill_started_ms: Option<u64>,
    /// When the modeled FC Kalman filter started (Launch), for its
    /// BOARD_HEALTH estimator words (crate::fc_estimator).
    estimator_started_ms: Option<u64>,
    /// The pad position the simulated GPS reports from (`origin.rs`).
    origin: SimOrigin,
    queued: VecDeque<QueuedPacket>,
}

fn valve_board_disconnected_for_state(state: FlightState) -> bool {
    matches!(
        state,
        FlightState::Launch
            | FlightState::Ascent
            | FlightState::Coast
            | FlightState::Apogee
            | FlightState::Descent
            | FlightState::Reefing
            | FlightState::InFlight
            | FlightState::Landed
            | FlightState::Recovery
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    //! A test models a testing station with or without the internal flight
    //! model on its own thread, as `runtime_mode::test_support` does for modes.
    use std::cell::Cell;
    thread_local! {
        static SIM: Cell<Option<bool>> = const { Cell::new(None) };
    }
    pub(super) fn sim_override() -> Option<bool> {
        SIM.with(Cell::get)
    }
    /// Restores the previous setting when dropped.
    pub(crate) struct ThreadSim(Option<bool>);
    impl Drop for ThreadSim {
        fn drop(&mut self) {
            SIM.with(|cell| cell.set(self.0));
        }
    }
    /// Run this thread with the simulation flag fixed until the guard drops.
    pub(crate) fn thread_sim(enabled: bool) -> ThreadSim {
        ThreadSim(SIM.with(|cell| cell.replace(Some(enabled))))
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "flight_sim/attitude_tests.rs"]
mod attitude_tests;

#[cfg(test)]
mod automatic_phase_tests;

#[cfg(test)]
#[path = "flight_sim/origin_tests.rs"]
mod origin_tests;

#[cfg(test)]
#[path = "flight_sim/position_tests.rs"]
mod position_tests;

#[cfg(test)]
#[path = "flight_sim/expanded_plant_tests.rs"]
mod expanded_plant_tests;

#[cfg(test)]
#[path = "flight_sim/sdk_model_tests.rs"]
mod sdk_model_tests;
