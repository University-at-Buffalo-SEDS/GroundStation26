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

const BASE_LAT: f32 = 31.7619;
const BASE_LON: f32 = -106.485;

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
        dtype: crate::telemetry_schema::types::GPS_DATA,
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
        dtype: crate::telemetry_schema::types::GPS_DATA,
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
        dtype: crate::telemetry_schema::types::GPS_DATA,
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

impl FlightSimState {
    fn new() -> Self {
        let mut valves = HashMap::new();
        // Start in idle with fill lines installed and both NO + dump open.
        // Dump closes for fill; NO stays open until just before fill-line retract.
        valves.insert(ValveBoardCommands::NormallyOpenOpen as u8, true);
        valves.insert(ValveBoardCommands::DumpOpen as u8, true);
        valves.insert(ActuatorBoardCommands::RetractPlumbing as u8, false);

        Self {
            recovery: crate::testing_board_lifecycle::Owner::new(),
            expanded_plant: None,
            plant_observation_valid: true,
            accepted_igniter_source: None,
            flight_state: FlightState::Idle,
            automatic_idle_volatile: crate::runtime_mode::is_test_fire(),
            launch_sequence_started_ms: None,
            actuator_igniter_sequence_started_ms: None,
            launch_time_ms: None,
            last_state_emit_ms: 0,
            last_av_bay_sensor_emit_ms: 0,
            last_fill_system_sensor_emit_ms: 0,
            last_pressure_transducer_emit_ms: 0,
            last_loadcell_emit_ms: 0,
            last_housekeeping_emit_ms: 0,
            next_av_bay_sensor_idx: 0,
            next_fill_system_sensor_idx: 0,
            ox_tank_pressure_psi: 5.0,
            fuel_flow_lpm: 0.0,
            battery_v: AV_BAY_BATTERY_MAX_V,
            battery_a: 1.2,
            altitude_ft: 0.0,
            velocity_fps: 0.0,
            accel_g: 1.0,
            roll_dps: 0.0,
            pitch_dps: 0.0,
            yaw_dps: 0.0,
            last_physics_ms: 0,
            av_bay_battery_v: AV_BAY_BATTERY_MAX_V,
            valve_board_battery_v: VALVE_BOARD_BATTERY_MAX_V,
            valve_board_battery_a: 0.55,
            fill_box_power_v: FILL_BOX_POWER_MAX_V,
            fill_box_power_a: 0.7,
            loadcell_mass_kg: 0.0,
            valves,
            saw_dump_open_after_n2: false,
            saw_dump_closed_after_n2: false,
            nitrous_fill_started_ms: None,
            estimator_started_ms: None,
            queued: VecDeque::new(),
        }
    }

    fn reset(&mut self, now_ms: u64) {
        let retained = crate::runtime_mode::is_testing().then(|| {
            let mut owner = std::mem::replace(
                &mut self.recovery,
                crate::testing_board_lifecycle::Owner::new(),
            );
            owner.reboot();
            owner
        });
        *self = Self::new();
        // reset() is reached only from the explicit owned ResetSim command;
        // unlike constructor/readiness it intentionally restores model authority.
        self.automatic_idle_volatile = false;
        if let Some(retained) = retained {
            self.recovery = retained;
        }
        self.queue_flight_state(now_ms);
        self.queue_housekeeping(now_ms);
    }

    fn valve_on(&self, cmd_id: u8) -> bool {
        self.valves.get(&cmd_id).copied().unwrap_or(false)
    }

    fn set_flight_state(&mut self, fs: FlightState, now_ms: u64) {
        // All callers are explicit modeled commands/owned local transitions or
        // the actual flight algorithm. Passive readiness never calls this.
        self.automatic_idle_volatile = false;
        if self.flight_state == fs {
            return;
        }
        self.flight_state = fs;
        if crate::runtime_mode::is_testing() {
            // The FC reports its detailed phase in its own readback; every
            // other board only ever holds the network value.
            for board in crate::testing_board_lifecycle::BOARDS {
                self.recovery.note_state(
                    board,
                    if board == Board::FlightComputer {
                        fs as u8
                    } else {
                        fs.network() as u8
                    },
                );
            }
        }
        if !matches!(fs, FlightState::FillTest) {
            self.saw_dump_open_after_n2 = false;
            self.saw_dump_closed_after_n2 = false;
        }
        if !matches!(fs, FlightState::NitrousFill | FlightState::Armed) {
            self.nitrous_fill_started_ms = None;
        }
        self.queue_flight_state(now_ms);
        // The FC starts its Kalman filter on Launch and reports it at once.
        let launched = (FlightState::Launch as u8..=FlightState::Recovery as u8)
            .contains(&(fs as u8))
            || fs == FlightState::InFlight;
        if !launched {
            self.estimator_started_ms = None;
        } else if self.estimator_started_ms.is_none() {
            self.estimator_started_ms = Some(now_ms);
            self.queue_fc_estimator_health(now_ms);
        }
    }

    /// FC BOARD_HEALTH with the estimator words (FlightComputer26
    /// fc_estimator_status.h): running at 50 Hz from Launch, converged after
    /// 64 cycles. Only once the filter has started.
    fn queue_fc_estimator_health(&mut self, now_ms: u64) {
        let Some(start) = self.estimator_started_ms else {
            return;
        };
        let cycles = (now_ms.saturating_sub(start) / 20) as u32 + 1;
        let phase: u32 = if cycles >= 64 { 3 } else { 2 };
        let mut words = [0u32; 24];
        words[0] = 1;
        words[2] = now_ms as u32;
        words[3] = (now_ms >> 32) as u32;
        words[4] = 1000;
        words[13] = (crate::fc_estimator::TAG << 24) | (phase << 20) | (cycles & 0xF_FFFF);
        words[15] = crate::fc_estimator::word15(start as u32 | 1, 0);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        if let Ok(pkt) = Packet::new(
            crate::telemetry_schema::data_type("BOARD_HEALTH"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            Board::FlightComputer.sender_id(),
            now_ms,
            Arc::from(bytes),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: None,
            });
        }
    }

    fn queue_flight_state(&mut self, now_ms: u64) {
        if self.automatic_idle_volatile && (1..=6).contains(&(self.flight_state as u8)) {
            // Includes deferred periodic reports: do not mint a fresh FC
            // origin from a GS-only readiness observation.
            return;
        }
        let (published, source) = if crate::runtime_mode::is_testing() {
            let Some(published) = self.recovery.publication_state() else {
                return;
            };
            (published, self.recovery.publication_source(now_ms))
        } else {
            (self.flight_state as u8, now_ms)
        };
        // The FC's FLIGHT_STATE carries only set (a): its detailed phase goes
        // out as InFlight or Landed (state-split contract).
        let published = crate::types::u8_to_flight_state(published)
            .map_or(published, |state| state.network() as u8);
        if let Ok(pkt) = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            ],
            Board::FlightComputer.sender_id(),
            source,
            Arc::from([published]),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: if crate::runtime_mode::is_testing() && published == 15 {
                    self.recovery.report_origin(Board::FlightComputer)
                } else {
                    None
                },
            });
        }
    }

    fn pop_next_queued(&mut self) -> Option<QueuedPacket> {
        let flight_state_idx = self
            .queued
            .iter()
            .position(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"));
        flight_state_idx
            .and_then(|idx| self.queued.remove(idx))
            .or_else(|| self.queued.pop_front())
    }

    fn queue_abort(&mut self, board: Board, reason: &str, now_ms: u64) {
        if let Ok(pkt) = Packet::new(
            crate::telemetry_schema::data_type("ABORT"),
            &[crate::telemetry_schema::endpoint("ABORT")],
            board.sender_id(),
            now_ms,
            Arc::<[u8]>::from(format!("SEDS_AUTO_ABORT_V1:{reason}").into_bytes()),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: None,
            });
        }
    }

    fn queue_umbilical_status(&mut self, cmd_id: u8, on: bool, now_ms: u64) {
        let sender = if is_valve_board_command(cmd_id) {
            Board::ValveBoard.sender_id()
        } else {
            Board::ActuatorBoard.sender_id()
        };
        if let Ok(pkt) = Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            now_ms,
            Arc::from([cmd_id, if on { 1 } else { 0 }]),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: None,
            });
        }
    }

    fn queue_board_heartbeat(&mut self, board: Board, now_ms: u64) {
        if let Ok(pkt) = Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            board.sender_id(),
            now_ms,
            Arc::from(Vec::<u8>::new()),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: None,
            });
        }
    }

    fn queue_scalar_f32(&mut self, dtype: DataType, sender: Board, value: f32, now_ms: u64) {
        let bytes = value.to_le_bytes();
        if let Ok(pkt) = Packet::new(
            dtype,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender.sender_id(),
            now_ms,
            Arc::from(bytes.as_slice()),
        ) {
            self.queued.push_back(QueuedPacket {
                packet: pkt,
                origin: None,
            });
        }
    }

    fn queue_housekeeping(&mut self, now_ms: u64) {
        self.queue_fc_estimator_health(now_ms);
        let valve_board_online = !valve_board_disconnected_for_state(self.flight_state);
        for board in Board::ALL {
            if *board == Board::ValveBoard && !valve_board_online {
                continue;
            }
            self.queue_board_heartbeat(*board, now_ms);
        }

        let keys: &[u8] = if valve_board_online {
            &[
                ValveBoardCommands::PilotOpen as u8,
                ValveBoardCommands::NormallyOpenOpen as u8,
                ValveBoardCommands::DumpOpen as u8,
                ActuatorBoardCommands::IgniterOn as u8,
                ActuatorBoardCommands::NitrogenOpen as u8,
                ActuatorBoardCommands::NitrousOpen as u8,
                ActuatorBoardCommands::RetractPlumbing as u8,
            ]
        } else {
            &[
                ActuatorBoardCommands::IgniterOn as u8,
                ActuatorBoardCommands::NitrogenOpen as u8,
                ActuatorBoardCommands::NitrousOpen as u8,
                ActuatorBoardCommands::RetractPlumbing as u8,
            ]
        };
        for key in keys {
            let on = self.valve_on(*key);
            self.queue_umbilical_status(*key, on, now_ms);
        }

        // Keep battery telemetry present even when other sensor traffic is sparse.
        self.queue_scalar_f32(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
            Board::PowerBoard,
            self.av_bay_battery_v,
            now_ms,
        );
        self.queue_scalar_f32(
            crate::telemetry_schema::data_type("BATTERY_CURRENT"),
            Board::PowerBoard,
            self.battery_a,
            now_ms,
        );
        if valve_board_online {
            self.queue_scalar_f32(
                crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
                Board::ValveBoard,
                self.valve_board_battery_v,
                now_ms,
            );
            self.queue_scalar_f32(
                crate::telemetry_schema::data_type("BATTERY_CURRENT"),
                Board::ValveBoard,
                self.valve_board_battery_a,
                now_ms,
            );
        }
        self.queue_scalar_f32(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
            Board::GatewayBoard,
            self.fill_box_power_v,
            now_ms,
        );
        self.queue_scalar_f32(
            crate::telemetry_schema::data_type("BATTERY_CURRENT"),
            Board::GatewayBoard,
            self.fill_box_power_a,
            now_ms,
        );
    }

    fn apply_command(&mut self, cmd: &TelemetryCommand, now_ms: u64) -> bool {
        match cmd {
            // Only telemetry_task may authorize and normalize this internal
            // intent; direct model calls must not bypass the dispatch check.
            TelemetryCommand::QueuedOperator { .. }
            | TelemetryCommand::OperatorPhase { .. }
            | TelemetryCommand::FillWithRecording { .. }
            | TelemetryCommand::ColdFlowPanelRelease { .. }
            | TelemetryCommand::AutomaticAbort { .. }
            | TelemetryCommand::AutomaticNitrogenClose { .. }
            | TelemetryCommand::AutomaticNitrousClose { .. } => return false,
            TelemetryCommand::Abort => {
                let report_utc = if crate::runtime_mode::is_testing() {
                    self.recovery.original_event_stamp()
                } else {
                    0
                };
                if crate::runtime_mode::is_testing() {
                    for board in crate::testing_board_lifecycle::BOARDS {
                        self.recovery.manual_stop(board);
                    }
                }
                self.launch_sequence_started_ms = None;
                self.actuator_igniter_sequence_started_ms = None;
                if crate::runtime_mode::is_testing() {
                    self.accepted_igniter_source = None;
                }
                self.launch_time_ms = None;
                self.valves
                    .insert(ActuatorBoardCommands::IgniterOn as u8, false);
                self.queue_umbilical_status(ActuatorBoardCommands::IgniterOn as u8, false, now_ms);
                self.valves
                    .insert(ValveBoardCommands::PilotOpen as u8, false);
                self.queue_umbilical_status(ValveBoardCommands::PilotOpen as u8, false, now_ms);
                self.queue_abort(Board::ValveBoard, "simulated valve board abort", report_utc);
                self.queue_abort(
                    Board::ActuatorBoard,
                    "simulated actuator board abort",
                    report_utc,
                );
                self.set_flight_state(FlightState::Aborted, now_ms);
            }
            TelemetryCommand::Launch => {
                if self.flight_state == FlightState::Armed
                    && self.launch_sequence_started_ms.is_none()
                {
                    self.launch_sequence_started_ms = Some(now_ms);
                    self.set_flight_state(FlightState::Launch, now_ms);
                }
            }
            TelemetryCommand::Dump => {
                let key = ValveBoardCommands::DumpOpen as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
                if next && self.flight_state == FlightState::NitrogenFill {
                    self.saw_dump_open_after_n2 = false;
                    self.saw_dump_closed_after_n2 = false;
                }
                if next && self.flight_state == FlightState::NitrousFill {
                    self.nitrous_fill_started_ms = None;
                }
                if self.flight_state == FlightState::FillTest && next {
                    self.saw_dump_open_after_n2 = true;
                }
                if self.flight_state == FlightState::FillTest
                    && !next
                    && self.saw_dump_open_after_n2
                {
                    self.saw_dump_closed_after_n2 = true;
                }
            }
            TelemetryCommand::NormallyOpen => {
                let key = ValveBoardCommands::NormallyOpenOpen as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
            }
            TelemetryCommand::Pilot => {
                let key = ValveBoardCommands::PilotOpen as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
            }
            TelemetryCommand::Igniter => {
                let key = ActuatorBoardCommands::IgniterOn as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
            }
            TelemetryCommand::IgniterSequence if crate::runtime_mode::is_hitl() => {
                let key = ActuatorBoardCommands::IgniterOn as u8;
                self.valves.insert(key, true);
                self.queue_umbilical_status(key, true, now_ms);
                self.actuator_igniter_sequence_started_ms = Some(now_ms);
            }
            TelemetryCommand::RetractPlumbing => {
                let key = ActuatorBoardCommands::RetractPlumbing as u8;
                self.valves.insert(key, true);
                self.queue_umbilical_status(key, true, now_ms);
            }
            TelemetryCommand::Nitrogen => {
                let key = ActuatorBoardCommands::NitrogenOpen as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
            }
            TelemetryCommand::NitrogenClose => {
                let key = ActuatorBoardCommands::NitrogenOpen as u8;
                self.valves.insert(key, false);
                self.queue_umbilical_status(key, false, now_ms);
            }
            TelemetryCommand::Nitrous => {
                let key = ActuatorBoardCommands::NitrousOpen as u8;
                let next = !self.valve_on(key);
                self.valves.insert(key, next);
                self.queue_umbilical_status(key, next, now_ms);
                if next
                    && matches!(
                        self.flight_state,
                        FlightState::FillTest | FlightState::NitrousFill
                    )
                {
                    self.nitrous_fill_started_ms.get_or_insert(now_ms);
                    self.set_flight_state(FlightState::NitrousFill, now_ms);
                }
            }
            TelemetryCommand::NitrousClose => {
                let key = ActuatorBoardCommands::NitrousOpen as u8;
                self.valves.insert(key, false);
                self.queue_umbilical_status(key, false, now_ms);
            }
            TelemetryCommand::ContinueFillSequence => {
                if self.flight_state == FlightState::FillTest {
                    self.nitrous_fill_started_ms.get_or_insert(now_ms);
                    self.set_flight_state(FlightState::NitrousFill, now_ms);
                }
            }
            TelemetryCommand::StartFill
            | TelemetryCommand::PauseFill
            | TelemetryCommand::CancelFill
            | TelemetryCommand::ValveSelfTest
            | TelemetryCommand::NitrogenTest
            | TelemetryCommand::Turbocharge
            | TelemetryCommand::ResetSim => {
                // Backend-local controls are handled outside the simulator command stream.
            }
            TelemetryCommand::Postinit => {
                // A combined testing+HITL build must forward FC controls too.
                // Pure software simulation retains its existing no-op behavior.
                if crate::runtime_mode::is_hitl() {
                    return false;
                }
            }
            TelemetryCommand::GroundStationLaunch
                if crate::runtime_mode::is_hitl_or_test_fire() =>
            {
                // Valve-board-owned launch commands are forwarded by telemetry_task.
            }
            TelemetryCommand::ToggleAvBayUnderglow
            | TelemetryCommand::ToggleFlightBuzzer
            | TelemetryCommand::ResetTClock => return false,
            TelemetryCommand::ToggleButtonInterlock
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
            | TelemetryCommand::ReinitSensors
            | TelemetryCommand::ReinitBarometer
            | TelemetryCommand::ReinitIMU
            | TelemetryCommand::DisableIMU
                if crate::runtime_mode::is_hitl() =>
            {
                // Let telemetry_task forward HITL controls. Consuming a no-op
                // here silently swallowed them when testing was also enabled.
                return false;
            }
            TelemetryCommand::AdvanceFlightState | TelemetryCommand::RewindFlightState
                if crate::runtime_mode::is_hitl_or_test_fire() =>
            {
                // The existing operator-mode dispatcher owns these transitions.
                return false;
            }
            // Mode-only commands outside their mode (also refused at
            // deserialization there).
            _ => return false,
        }

        self.update_launch_sequence(now_ms);
        self.update_actuator_igniter_sequence(now_ms);
        self.update_ground_sequence(now_ms);
        true
    }

    fn update_actuator_igniter_sequence(&mut self, now_ms: u64) {
        if crate::runtime_mode::is_testing() && self.accepted_igniter_source.is_some() {
            // One immutable networkUTC→local-model mapping made at admission.
            // PacketUTC is never subtracted from host-wall/model time directly.
            let on = {
                let owner = self.accepted_igniter_source.as_mut().unwrap();
                let _original_source_utc = owner.source_utc;
                owner.on_at(now_ms)
            };
            let key = ActuatorBoardCommands::IgniterOn as u8;
            if self.valve_on(key) != on {
                self.valves.insert(key, on);
                self.queue_umbilical_status(key, on, self.recovery.original_event_stamp());
            }
            return;
        }
        let Some(sequence_start_ms) = self.actuator_igniter_sequence_started_ms else {
            return;
        };

        if now_ms.saturating_sub(sequence_start_ms) < LAUNCH_IGNITER_ON_DURATION_MS {
            return;
        }

        let igniter_key = ActuatorBoardCommands::IgniterOn as u8;
        if self.valve_on(igniter_key) {
            self.valves.insert(igniter_key, false);
            self.queue_umbilical_status(igniter_key, false, now_ms);
        }
        self.actuator_igniter_sequence_started_ms = None;
    }

    fn update_launch_sequence(&mut self, now_ms: u64) {
        let Some(sequence_start_ms) = self.launch_sequence_started_ms else {
            return;
        };

        if self.flight_state == FlightState::Aborted {
            self.launch_sequence_started_ms = None;
            self.launch_time_ms = None;
            return;
        }

        if self.launch_time_ms.is_none()
            && now_ms.saturating_sub(sequence_start_ms) >= LAUNCH_IGNITER_START_DELAY_MS
        {
            let igniter_key = ActuatorBoardCommands::IgniterOn as u8;
            if !self.valve_on(igniter_key) {
                self.valves.insert(igniter_key, true);
                self.queue_umbilical_status(igniter_key, true, now_ms);
            }
        }

        if self.launch_time_ms.is_none()
            && now_ms.saturating_sub(sequence_start_ms) >= LAUNCH_COUNTDOWN_DURATION_MS
        {
            let pilot_key = ValveBoardCommands::PilotOpen as u8;
            if !self.valve_on(pilot_key) {
                self.valves.insert(pilot_key, true);
                self.queue_umbilical_status(pilot_key, true, now_ms);
            }
            self.launch_time_ms = Some(now_ms);
            self.set_flight_state(FlightState::Ascent, now_ms);
        }

        if now_ms.saturating_sub(sequence_start_ms)
            >= LAUNCH_IGNITER_START_DELAY_MS + LAUNCH_IGNITER_ON_DURATION_MS
        {
            let igniter_key = ActuatorBoardCommands::IgniterOn as u8;
            if self.valve_on(igniter_key) {
                self.valves.insert(igniter_key, false);
                self.queue_umbilical_status(igniter_key, false, now_ms);
            }
        }

        if now_ms.saturating_sub(sequence_start_ms)
            >= LAUNCH_COUNTDOWN_DURATION_MS + LAUNCH_PILOT_OPEN_DURATION_MS
        {
            let pilot_key = ValveBoardCommands::PilotOpen as u8;
            if self.valve_on(pilot_key) {
                self.valves.insert(pilot_key, false);
                self.queue_umbilical_status(pilot_key, false, now_ms);
            }
            self.launch_sequence_started_ms = None;
        }
    }

    fn update_ground_sequence(&mut self, now_ms: u64) {
        if self.launch_sequence_started_ms.is_some() || self.launch_time_ms.is_some() {
            return;
        }

        let no_open = self.valve_on(ValveBoardCommands::NormallyOpenOpen as u8);
        let dump_closed = !self.valve_on(ValveBoardCommands::DumpOpen as u8);
        let n2_open = self.valve_on(ActuatorBoardCommands::NitrogenOpen as u8);
        let n2o_open = self.valve_on(ActuatorBoardCommands::NitrousOpen as u8);
        let fill_lines_removed = self.valve_on(ActuatorBoardCommands::RetractPlumbing as u8);

        match self.flight_state {
            FlightState::Idle => {
                if no_open && dump_closed {
                    self.set_flight_state(FlightState::PreFill, now_ms);
                }
            }
            FlightState::PreFill => {
                if n2_open {
                    self.set_flight_state(FlightState::NitrogenFill, now_ms);
                }
            }
            FlightState::NitrogenFill => {
                if !n2_open {
                    self.set_flight_state(FlightState::FillTest, now_ms);
                }
            }
            FlightState::FillTest => {
                if n2_open {
                    self.saw_dump_open_after_n2 = false;
                    self.saw_dump_closed_after_n2 = false;
                    self.set_flight_state(FlightState::NitrogenFill, now_ms);
                } else if self.saw_dump_open_after_n2 && self.saw_dump_closed_after_n2 && n2o_open {
                    self.set_flight_state(FlightState::NitrousFill, now_ms);
                    self.nitrous_fill_started_ms.get_or_insert(now_ms);
                }
            }
            FlightState::NitrousFill => {
                if n2o_open {
                    self.nitrous_fill_started_ms.get_or_insert(now_ms);
                }
                if !n2o_open
                    && !no_open
                    && fill_lines_removed
                    && self
                        .nitrous_fill_started_ms
                        .is_some_and(|t0| now_ms.saturating_sub(t0) >= 30_000)
                {
                    self.set_flight_state(FlightState::Armed, now_ms);
                }
            }
            _ => {}
        }
    }

    fn update_physics(&mut self, now_ms: u64) {
        self.update_launch_sequence(now_ms);
        self.update_actuator_igniter_sequence(now_ms);

        let dt_s = if self.last_physics_ms == 0 {
            FILL_SYSTEM_SENSOR_PERIOD_MS as f32 / 1000.0
        } else {
            (now_ms.saturating_sub(self.last_physics_ms) as f32 / 1000.0).clamp(0.0, 1.0)
        };
        self.last_physics_ms = now_ms;

        let n2_open = self.valve_on(ActuatorBoardCommands::NitrogenOpen as u8);
        let n2o_open = self.valve_on(ActuatorBoardCommands::NitrousOpen as u8);
        if crate::runtime_mode::is_testing() {
            self.update_ground_plant(now_ms);
        }
        if crate::runtime_mode::is_hitl_or_test_fire() {
            let n2_open = self.valve_on(ActuatorBoardCommands::NitrogenOpen as u8);
            let n2o_open = self.valve_on(ActuatorBoardCommands::NitrousOpen as u8);
            let no_open = self.valve_on(ValveBoardCommands::NormallyOpenOpen as u8);
            let dump_open = self.valve_on(ValveBoardCommands::DumpOpen as u8);
            let nitrous_loaded = self.nitrous_fill_started_ms.is_some();
            let fill_target = sim_full_mass_kg();
            let nitrogen_target = sim_nitrogen_target_mass_kg();

            if n2_open && !dump_open {
                self.loadcell_mass_kg = (self.loadcell_mass_kg
                    + dt_s * NITROGEN_MASS_GAIN_KG_PER_S)
                    .min(nitrogen_target);
            } else if n2o_open && !dump_open {
                self.loadcell_mass_kg =
                    (self.loadcell_mass_kg + dt_s * (fill_target / 18.0)).min(fill_target);
            }

            if dump_open {
                self.loadcell_mass_kg =
                    (self.loadcell_mass_kg - dt_s * DUMP_MASS_VENT_KG_PER_S).max(0.0);
            } else if no_open {
                self.loadcell_mass_kg =
                    (self.loadcell_mass_kg - dt_s * NORMALLY_OPEN_MASS_LEAK_KG_PER_S).max(0.0);
            }

            if n2_open && !dump_open {
                let target_psi = nitrogen_pressure_target_psi(self.loadcell_mass_kg);
                let delta = target_psi - self.ox_tank_pressure_psi;
                let max_step = NITROGEN_PRESSURE_RESPONSE_PER_S * dt_s.max(0.02) * 20.0;
                self.ox_tank_pressure_psi += delta.clamp(-max_step, max_step);
            } else if n2o_open && !dump_open {
                // Nitrous is self-pressurizing: pressure trends toward equilibrium
                // while the actual quantity is determined by the loadcell mass.
                let target_psi = nitrous_equilibrium_pressure_psi(self.loadcell_mass_kg);
                let delta = target_psi - self.ox_tank_pressure_psi;
                let max_step = NITROUS_PRESSURE_RESPONSE_PER_S * dt_s.max(0.02) * 20.0;
                self.ox_tank_pressure_psi += delta.clamp(-max_step, max_step);
            } else {
                // Once nitrous is loaded, tank pressure should remain near vapor equilibrium
                // even after the valve closes; otherwise hold the existing pressure.
                if nitrous_loaded && self.loadcell_mass_kg > 0.05 {
                    let target_psi = nitrous_equilibrium_pressure_psi(self.loadcell_mass_kg);
                    let delta = target_psi - self.ox_tank_pressure_psi;
                    let max_step = (NITROUS_PRESSURE_RESPONSE_PER_S * 0.35) * dt_s.max(0.02) * 20.0;
                    self.ox_tank_pressure_psi += delta.clamp(-max_step, max_step);
                }
                self.ox_tank_pressure_psi = self.ox_tank_pressure_psi.max(0.0);
            }

            if dump_open {
                let target_psi = vented_pressure_target_psi(self.loadcell_mass_kg, nitrous_loaded);
                let delta = target_psi - self.ox_tank_pressure_psi;
                self.ox_tank_pressure_psi += delta.clamp(
                    -DUMP_PRESSURE_BLEED_PSI_PER_S * dt_s,
                    DUMP_PRESSURE_BLEED_PSI_PER_S * dt_s,
                );
            } else if no_open {
                let delta = -self.ox_tank_pressure_psi;
                self.ox_tank_pressure_psi += delta.clamp(
                    -NORMALLY_OPEN_PRESSURE_BLEED_PSI_PER_S * dt_s,
                    NORMALLY_OPEN_PRESSURE_BLEED_PSI_PER_S * dt_s,
                );
            }
            self.ox_tank_pressure_psi = self.ox_tank_pressure_psi.max(0.0);
        }

        if let Some(t0_ms) = self.launch_time_ms {
            let t = (now_ms.saturating_sub(t0_ms) as f32) / 1000.0;
            self.apply_flight_profile(t, dt_s, now_ms);
        } else {
            self.altitude_ft = (self.altitude_ft - 0.5).max(0.0);
            self.velocity_fps = 0.0;
            self.accel_g = 1.0;
            self.roll_dps = 0.2;
            self.pitch_dps = 0.2;
            self.yaw_dps = 0.3;
            self.fuel_flow_lpm = if n2_open {
                6.0
            } else if n2o_open {
                3.2
            } else {
                0.0
            };
        }

        self.battery_a = (1.0 + self.fuel_flow_lpm * 0.12).min(35.0);
        let valve_board_online = !valve_board_disconnected_for_state(self.flight_state);
        self.valve_board_battery_a = if valve_board_online {
            if self.launch_time_ms.is_some() {
                0.85
            } else {
                0.55
            }
        } else {
            0.0
        };
        self.fill_box_power_a = if self.launch_time_ms.is_some() {
            0.95
        } else {
            0.7
        };

        // Make simulated pack drain visible over test sessions instead of effectively flat.
        let av_bay_drop_v_per_s = 0.00035 + self.battery_a * 0.00012;
        let valve_board_drop_v_per_s = 0.00024 + self.valve_board_battery_a * 0.00010;
        let fill_box_drop_v_per_s = 0.00020 + self.fill_box_power_a * 0.00008;

        self.av_bay_battery_v =
            (self.av_bay_battery_v - av_bay_drop_v_per_s * dt_s).max(AV_BAY_BATTERY_CUTOFF_V);
        self.valve_board_battery_v = (self.valve_board_battery_v - valve_board_drop_v_per_s * dt_s)
            .max(VALVE_BOARD_BATTERY_CUTOFF_V);
        self.fill_box_power_v =
            (self.fill_box_power_v - fill_box_drop_v_per_s * dt_s).max(FILL_BOX_POWER_CUTOFF_V);
        self.battery_v = self.av_bay_battery_v;
    }

    fn apply_flight_profile(&mut self, t: f32, dt_s: f32, now_ms: u64) {
        let dt_s = dt_s.clamp(0.0, 0.2);
        let current_net_accel_fps2 = (self.accel_g - 1.0) * GRAVITY_FPS2;
        let (state, target_accel_fps2, flow_lpm) = if t < 2.0 {
            (FlightState::Launch, 52.0, 45.0)
        } else if t < 10.0 {
            let p = (t - 2.0) / 8.0;
            (FlightState::Ascent, 32.0 - 10.0 * p, 58.0)
        } else if t < 18.0 {
            let p = (t - 10.0) / 8.0;
            (FlightState::Ascent, 22.0 - 20.0 * p, 34.0 * (1.0 - p))
        } else if t < 43.0 {
            (
                FlightState::Coast,
                -24.0 - self.velocity_fps.max(0.0) * 0.035,
                0.0,
            )
        } else if t < 46.0 {
            (
                FlightState::Apogee,
                -16.0 - self.velocity_fps.abs() * 0.02,
                0.0,
            )
        } else if t < 54.0 {
            let chute_terminal_fps = -55.0;
            (
                FlightState::Descent,
                (chute_terminal_fps - self.velocity_fps) * 1.4,
                0.0,
            )
        } else if self.altitude_ft > 4.0 {
            let terminal_fps = -52.0;
            (
                FlightState::Reefing,
                (terminal_fps - self.velocity_fps) * 0.65,
                0.0,
            )
        } else if t < 182.0 {
            (FlightState::Landed, 0.0, 0.0)
        } else {
            (FlightState::Recovery, 0.0, 0.0)
        };

        let accel_alpha = if dt_s <= 0.0 {
            1.0
        } else {
            (1.0 - f32::exp(-dt_s * 3.5)).clamp(0.0, 1.0)
        };
        let net_accel_fps2 =
            current_net_accel_fps2 + (target_accel_fps2 - current_net_accel_fps2) * accel_alpha;

        self.velocity_fps += net_accel_fps2 * dt_s;
        self.altitude_ft = (self.altitude_ft + self.velocity_fps * dt_s).max(0.0);

        if matches!(state, FlightState::Landed | FlightState::Recovery) {
            self.altitude_ft = 0.0;
            self.velocity_fps = 0.0;
        }

        self.set_flight_state(state, now_ms);
        self.accel_g = 1.0 + net_accel_fps2 / GRAVITY_FPS2;
        self.fuel_flow_lpm = flow_lpm;

        let mut rng = rand::rng();
        self.roll_dps = rng.random_range(-2.0..2.0);
        self.pitch_dps = rng.random_range(-2.0..2.0);
        self.yaw_dps = rng.random_range(-6.0..6.0);
    }

    fn next_sensor_packet(
        &mut self,
        spec: SimSensorSpec,
        now_ms: u64,
    ) -> TelemetryResult<Option<Packet>> {
        self.update_physics(now_ms);
        if crate::runtime_mode::is_testing()
            && !self.plant_observation_valid
            && matches!(spec.dtype,ty if ty==crate::telemetry_schema::data_type("OX_TANK_PRESSURE")||ty==crate::telemetry_schema::data_type("KG1000"))
        {
            return Ok(None);
        }
        let mut rng = rand::rng();
        if spec.sender == Board::ValveBoard && valve_board_disconnected_for_state(self.flight_state)
        {
            return Ok(None);
        }
        let bytes: Vec<u8> = match spec.dtype {
            ty if ty == crate::telemetry_schema::data_type("IMU_DATA") => {
                let az = self.accel_g * 9.80665 + rng.random_range(-0.25..0.25);
                vec![
                    rng.random_range(-0.35..0.35),
                    rng.random_range(-0.35..0.35),
                    az,
                    self.roll_dps + rng.random_range(-0.15..0.15),
                    self.pitch_dps + rng.random_range(-0.15..0.15),
                    self.yaw_dps + rng.random_range(-0.45..0.45),
                ]
                .into_iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("ASCENT_STATE") => {
                let roll_rad = self.roll_dps.to_radians() * 0.02;
                let pitch_rad = self.pitch_dps.to_radians() * 0.02;
                let yaw_rad = self.yaw_dps.to_radians() * 0.02;
                vec![
                    1.0_f32,
                    roll_rad,
                    pitch_rad,
                    yaw_rad,
                    self.altitude_ft * 0.3048,
                    self.velocity_fps * 0.3048,
                ]
                .into_iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("DESCENT_STATE") => {
                let dlat_deg = (self.altitude_ft / 5_280.0) * 0.00001;
                let dlon_deg = dlat_deg * 0.8;
                vec![
                    BASE_LAT + dlat_deg,
                    BASE_LON + dlon_deg,
                    self.altitude_ft * 0.3048,
                    self.velocity_fps * 0.3048,
                ]
                .into_iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("BAROMETER_DATA") => {
                let altitude_m = self.altitude_ft * 0.3048;
                let pressure_pa = 101_325.0_f32 * f32::powf(1.0 - altitude_m / 44_330.0, 5.255);
                let temp_c = (24.0 - altitude_m * 0.0065).clamp(-20.0, 35.0);
                // FC wire order: alt, prs, tmp.
                vec![altitude_m, pressure_pa, temp_c]
                    .into_iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("OX_TANK_PRESSURE") => {
                vec![self.ox_tank_pressure_psi]
                    .into_iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("FUEL_FLOW") => vec![self.fuel_flow_lpm]
                .into_iter()
                .flat_map(|v| v.to_le_bytes())
                .collect(),
            ty if ty == crate::telemetry_schema::data_type("BATTERY_VOLTAGE") => {
                let voltage = match spec.sender {
                    Board::PowerBoard => self.av_bay_battery_v,
                    Board::ValveBoard => self.valve_board_battery_v,
                    Board::GatewayBoard => self.fill_box_power_v,
                    _ => return Ok(None),
                };
                vec![voltage]
            }
            .into_iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
            ty if ty == crate::telemetry_schema::data_type("BATTERY_CURRENT") => {
                let current = match spec.sender {
                    Board::PowerBoard => self.battery_a,
                    Board::ValveBoard => self.valve_board_battery_a,
                    Board::GatewayBoard => self.fill_box_power_a,
                    _ => return Ok(None),
                };
                vec![current]
            }
            .into_iter()
            .flat_map(|v| v.to_le_bytes())
            .collect(),
            ty if ty == crate::telemetry_schema::data_type("GPS_DATA") => {
                let dlat_deg = (self.altitude_ft / 5_280.0) * 0.00001;
                let dlon_deg = dlat_deg * 0.8;
                vec![
                    BASE_LAT + dlat_deg + rng.random_range(-0.00002..0.00002),
                    BASE_LON + dlon_deg + rng.random_range(-0.00002..0.00002),
                    self.altitude_ft * 0.3048,
                ]
                .into_iter()
                .flat_map(|v| v.to_le_bytes())
                .collect()
            }
            ty if ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER") => {
                let satellites = 10 + ((now_ms / 5_000) % 6) as u8;
                vec![satellites]
            }
            ty if ty == crate::telemetry_schema::data_type("KG1000") => {
                let raw_kg = (self.loadcell_mass_kg
                    + rng.random_range(-LOADCELL_NOISE_KG..LOADCELL_NOISE_KG))
                .max(0.0)
                .min(sim_full_mass_kg());
                vec![raw_kg]
                    .into_iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect()
            }
            _ => return Ok(None),
        };

        Packet::new(
            spec.dtype,
            &sim_endpoints_for_datatype(spec.dtype),
            spec.sender.sender_id(),
            now_ms,
            Arc::from(bytes.as_slice()),
        )
        .map(Some)
    }
}

fn sensor_sequence_for_state(state: FlightState, link: SimLink) -> &'static [SimSensorSpec] {
    match link {
        SimLink::FillSystem => FILL_SYSTEM_SENSOR_SEQUENCE,
        SimLink::AvBay => match state {
            FlightState::Launch
            | FlightState::Ascent
            | FlightState::Coast
            | FlightState::Apogee => AV_BAY_ASCENT_SENSOR_SEQUENCE,
            FlightState::Descent
            | FlightState::Reefing
            | FlightState::Landed
            | FlightState::Recovery => AV_BAY_DESCENT_SENSOR_SEQUENCE,
            _ => AV_BAY_GROUND_SENSOR_SEQUENCE,
        },
    }
}

fn next_sensor_index(state: &mut FlightSimState, link: SimLink, len: usize) -> usize {
    match link {
        SimLink::AvBay => {
            let idx = state.next_av_bay_sensor_idx % len;
            state.next_av_bay_sensor_idx = (state.next_av_bay_sensor_idx + 1) % len;
            idx
        }
        SimLink::FillSystem => {
            let idx = state.next_fill_system_sensor_idx % len;
            state.next_fill_system_sensor_idx = (state.next_fill_system_sensor_idx + 1) % len;
            idx
        }
    }
}

fn next_scheduled_sensor_packet(
    state: &mut FlightSimState,
    link: SimLink,
    now_ms: u64,
) -> TelemetryResult<Option<Packet>> {
    let seq = sensor_sequence_for_state(state.flight_state, link);
    for _ in 0..seq.len() {
        let idx = next_sensor_index(state, link, seq.len());
        if let Some(pkt) = state.next_sensor_packet(seq[idx], now_ms)? {
            return Ok(Some(pkt));
        }
    }
    Ok(None)
}

fn next_scheduled_loadcell_packet(
    state: &mut FlightSimState,
    now_ms: u64,
) -> TelemetryResult<Option<Packet>> {
    state.next_sensor_packet(
        SimSensorSpec {
            dtype: crate::telemetry_schema::data_type("KG1000"),
            sender: Board::DaqBoard,
        },
        now_ms,
    )
}

fn next_scheduled_pressure_transducer_packet(
    state: &mut FlightSimState,
    now_ms: u64,
) -> TelemetryResult<Option<Packet>> {
    state.next_sensor_packet(
        SimSensorSpec {
            dtype: crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
            sender: Board::ValveBoard,
        },
        now_ms,
    )
}

fn sim_endpoints_for_datatype(dtype: DataType) -> Vec<DataEndpoint> {
    match dtype {
        ty if ty == crate::telemetry_schema::data_type("GPS_DATA") => vec![
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
        ],
        ty if ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER") => {
            vec![crate::telemetry_schema::endpoint("GROUND_STATION")]
        }
        _ => vec![crate::telemetry_schema::endpoint("GROUND_STATION")],
    }
}

fn next_due_link(state: &FlightSimState, now_ms: u64) -> Option<SimLink> {
    let fill_due = now_ms.saturating_sub(state.last_fill_system_sensor_emit_ms)
        >= FILL_SYSTEM_SENSOR_PERIOD_MS;
    let av_due = now_ms.saturating_sub(state.last_av_bay_sensor_emit_ms) >= AV_BAY_SENSOR_PERIOD_MS;

    match (fill_due, av_due) {
        (true, true) | (true, false) => Some(SimLink::FillSystem),
        (false, true) => Some(SimLink::AvBay),
        (false, false) => None,
    }
}

fn mark_sensor_link_emitted(state: &mut FlightSimState, link: SimLink, now_ms: u64) {
    match link {
        SimLink::AvBay => state.last_av_bay_sensor_emit_ms = now_ms,
        SimLink::FillSystem => state.last_fill_system_sensor_emit_ms = now_ms,
    }
}

fn is_valve_board_command(cmd_id: u8) -> bool {
    matches!(
        cmd_id,
        x if x == ValveBoardCommands::PilotOpen as u8
            || x == ValveBoardCommands::NormallyOpenOpen as u8
            || x == ValveBoardCommands::DumpOpen as u8
            || x == ValveBoardCommands::PilotClose as u8
            || x == ValveBoardCommands::NormallyOpenClose as u8
            || x == ValveBoardCommands::DumpClose as u8
    )
}

fn sim() -> &'static Mutex<FlightSimState> {
    static SIM: OnceLock<Mutex<FlightSimState>> = OnceLock::new();
    SIM.get_or_init(|| Mutex::new(FlightSimState::new()))
}

/// Simulation is a boot-time flag: it is computed once, at the first call
/// (at boot, after `runtime_mode::init_boot`), from the boot mode and
/// `GS_SIM_MODE`. In-process mode switches never change it; a change of the
/// simulation flag restarts the process. `GS_SIM_MODE` defaults to on, so the
/// mode must be inside the cached value: a Normal -> Testing switch in process
/// keeps the hardware links instead of starting the simulator.
pub fn sim_mode_enabled() -> bool {
    // Under test the flag is computed per call from the test thread's modeled
    // boot mode: a process-wide cache would keep whichever test thread called
    // first, making every later test depend on test order.
    #[cfg(test)]
    {
        if let Some(enabled) = test_support::sim_override() {
            return enabled;
        }
        crate::runtime_mode::boot_flag_mode() == crate::station_mode::Mode::Testing
            && sim_requested()
    }
    #[cfg(not(test))]
    {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(|| {
            crate::runtime_mode::current() == crate::station_mode::Mode::Testing && sim_requested()
        })
    }
}

/// `GS_SIM_MODE`, on unless explicitly off.
fn sim_requested() -> bool {
    std::env::var("GS_SIM_MODE")
        .ok()
        .as_deref()
        .map(|v| !matches!(v, "0" | "false" | "FALSE" | "off" | "OFF"))
        .unwrap_or(true)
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

pub fn handle_command(cmd: &TelemetryCommand) -> bool {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return false;
    }
    if !sim_mode_enabled() {
        return false;
    }
    if matches!(
        cmd,
        TelemetryCommand::ResetSim
            | TelemetryCommand::StartFill
            | TelemetryCommand::PauseFill
            | TelemetryCommand::CancelFill
            | TelemetryCommand::ValveSelfTest
            | TelemetryCommand::NitrogenTest
            | TelemetryCommand::Turbocharge
    ) {
        // Shared backend sequence/recording owners handle these controls. Never consume
        // one here or manufacture completion independently of its interlocks.
        return false;
    }
    if matches!(
        cmd,
        TelemetryCommand::Dump
            | TelemetryCommand::NormallyOpen
            | TelemetryCommand::Pilot
            | TelemetryCommand::Igniter
            | TelemetryCommand::Nitrogen
            | TelemetryCommand::NitrogenClose
            | TelemetryCommand::Nitrous
            | TelemetryCommand::NitrousClose
    ) {
        return false;
    }
    let now_ms = get_current_timestamp_ms();
    let mut s = sim().lock().expect("flight sim mutex poisoned");
    s.apply_command(cmd, now_ms)
}

pub fn reset_simulation() {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return;
    }
    if !sim_mode_enabled() {
        return;
    }
    let now_ms = get_current_timestamp_ms();
    let mut s = sim().lock().expect("flight sim mutex poisoned");
    s.reset(now_ms);
}

pub fn sync_local_flight_state(next_state: FlightState) {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return;
    }
    if !sim_mode_enabled() {
        return;
    }
    let now_ms = get_current_timestamp_ms();
    let mut s = sim().lock().expect("flight sim mutex poisoned");
    s.set_flight_state(next_state, now_ms);
}

pub fn _next_state_aware_packet() -> TelemetryResult<Option<Packet>> {
    let now_ms = get_current_timestamp_ms();
    let mut s = sim().lock().expect("flight sim mutex poisoned");

    if let Some(pkt) = s.pop_next_queued() {
        drop(s);
        return Ok(Some(pkt.into_packet()));
    }

    if now_ms.saturating_sub(s.last_housekeeping_emit_ms) >= HOUSEKEEPING_PERIOD_MS {
        s.last_housekeeping_emit_ms = now_ms;
        s.queue_housekeeping(now_ms);
        if let Some(pkt) = s.pop_next_queued() {
            drop(s);
            return Ok(Some(pkt.into_packet()));
        }
    }

    if now_ms.saturating_sub(s.last_state_emit_ms) >= FLIGHT_STATE_PERIOD_MS {
        s.last_state_emit_ms = now_ms;
        s.queue_flight_state(now_ms);
        if let Some(pkt) = s.pop_next_queued() {
            drop(s);
            return Ok(Some(pkt.into_packet()));
        }
    }

    if now_ms.saturating_sub(s.last_pressure_transducer_emit_ms) >= DAQ_FAST_SENSOR_PERIOD_MS {
        s.last_pressure_transducer_emit_ms = now_ms;
        if let Some(pkt) = next_scheduled_pressure_transducer_packet(&mut s, now_ms)? {
            return Ok(Some(pkt));
        }
    }

    if now_ms.saturating_sub(s.last_loadcell_emit_ms) >= DAQ_FAST_SENSOR_PERIOD_MS {
        s.last_loadcell_emit_ms = now_ms;
        if let Some(pkt) = next_scheduled_loadcell_packet(&mut s, now_ms)? {
            return Ok(Some(pkt));
        }
    }

    let Some(link) = next_due_link(&s, now_ms) else {
        return Ok(None);
    };
    mark_sensor_link_emitted(&mut s, link, now_ms);
    next_scheduled_sensor_packet(&mut s, link, now_ms)
}

impl FlightSimState {
    fn update_ground_plant(&mut self, now: u64) {
        let parameters = ground_plant::Parameters::default();
        let mut plant = self.expanded_plant.take().unwrap_or_else(|| {
            let mut plant = ground_plant::Plant::empty();
            plant.liquid_kg = f64::from(self.loadcell_mass_kg.max(0.0));
            plant.vapor_partial_psi = f64::from(self.ox_tank_pressure_psi.max(0.0));
            plant
        });
        let valves = ground_plant::Valves {
            nitrogen: self.valve_on(9),
            nitrous: self.valve_on(10),
            vent: self.valve_on(1),
            dump: self.valve_on(2),
            pilot: self.valve_on(0),
        };
        let result = plant.step(now, valves, parameters);
        self.plant_observation_valid = result.is_ok();
        if matches!(result, Err(ground_plant::StepError::ClockGap)) {
            log::warn!(
                "SIMULATED plant clock discontinuity: missing interval not integrated; current sensor observation suppressed"
            );
        }
        if self.plant_observation_valid {
            self.loadcell_mass_kg = plant.mass_kg(parameters) as f32;
            self.ox_tank_pressure_psi = plant.pressure_psi() as f32;
        }
        self.expanded_plant = Some(plant);
    }
    fn modeled_outputs(&self, board: Board) -> u32 {
        match board {
            Board::ActuatorBoard => {
                u32::from(self.valve_on(ActuatorBoardCommands::IgniterOn as u8))
                    | (u32::from(self.valve_on(ActuatorBoardCommands::NitrogenOpen as u8)) << 1)
                    | (u32::from(self.valve_on(ActuatorBoardCommands::NitrousOpen as u8)) << 2)
            }
            Board::ValveBoard => {
                u32::from(self.valve_on(ValveBoardCommands::PilotOpen as u8))
                    | (u32::from(self.valve_on(ValveBoardCommands::NormallyOpenOpen as u8)) << 1)
                    | (u32::from(self.valve_on(ValveBoardCommands::DumpOpen as u8)) << 2)
            }
            _ => 0,
        }
    }
    fn stop_modeled_outputs(&mut self, board: Board, now: u64) {
        self.stop_modeled_outputs_at(board, now, now);
    }
    fn stop_modeled_outputs_at(&mut self, board: Board, now: u64, receipt_model_ms: u64) {
        self.update_ground_plant(receipt_model_ms);
        if board == Board::ActuatorBoard {
            self.accepted_igniter_source = None;
        }
        let values: &[(u8, bool)] = match board {
            Board::ActuatorBoard => &[(7, false), (9, false), (10, false), (8, false)],
            Board::ValveBoard => &[(0, false), (1, true), (2, true)],
            _ => &[],
        };
        for &(key, value) in values {
            self.valves.insert(key, value);
            self.queue_umbilical_status(key, value, now);
        }
        if matches!(
            board,
            Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
        ) {
            self.launch_sequence_started_ms = None;
            self.actuator_igniter_sequence_started_ms = None;
        }
    }
    #[cfg(test)]
    fn apply_modeled_packet(
        &mut self,
        board: Board,
        ty: crate::testing_board_lifecycle::Kind,
        value: u8,
        now: u64,
    ) {
        self.apply_modeled_packet_at(board, ty, value, now, now, now);
    }
    fn apply_modeled_packet_at(
        &mut self,
        board: Board,
        ty: crate::testing_board_lifecycle::Kind,
        value: u8,
        now: u64,
        observed_utc: u64,
        receipt_model_ms: u64,
    ) {
        // Integrate the PREVIOUS actual valves to receipt, never use a delayed
        // packet's sourceUTC to rewind physics or backfill flow before arrival.
        self.update_ground_plant(receipt_model_ms);
        if ty == crate::testing_board_lifecycle::Kind::State {
            if let Some(state) = crate::types::u8_to_flight_state(value) {
                self.recovery.note_state(board, value);
                if value == FlightState::Launch as u8 {
                    self.recovery.note_launch(board);
                }
                if board == Board::FlightComputer {
                    self.set_flight_state(state, now);
                }
            }
            return;
        }
        if board == Board::ActuatorBoard
            && ty == crate::testing_board_lifecycle::Kind::Actuator
            && value == 14
        {
            if self.accepted_igniter_source.is_none()
                && let Some(owner) =
                    effect_timer::Owner::admitted(now, observed_utc, receipt_model_ms)
            {
                self.accepted_igniter_source = Some(owner);
                self.recovery.note_launch(board);
            }
            self.update_actuator_igniter_sequence(receipt_model_ms);
            return;
        }
        let output = if board == Board::ValveBoard
            && matches!(
                ty,
                crate::testing_board_lifecycle::Kind::Valve
                    | crate::testing_board_lifecycle::Kind::AutomaticValve
            ) {
            match value {
                0..=2 => Some((value, true)),
                3..=5 => Some((value - 3, false)),
                _ => None,
            }
        } else if board == Board::ActuatorBoard
            && matches!(
                ty,
                crate::testing_board_lifecycle::Kind::Actuator
                    | crate::testing_board_lifecycle::Kind::AutomaticActuator
            )
        {
            match value {
                7 | 9 | 10 => Some((value, true)),
                11 => Some((7, false)),
                12 | 13 => Some((value - 3, false)),
                _ => None,
            }
        } else {
            None
        };
        if let Some((key, on)) = output {
            self.valves.insert(key, on);
            self.queue_umbilical_status(key, on, observed_utc);
        }
        if board == Board::FlightComputer
            && ty == crate::testing_board_lifecycle::Kind::Flight
            && value == 1
            && self.apply_command(&TelemetryCommand::Launch, now)
        {
            self.recovery.note_launch(board);
        }
    }
    fn retire_completed_reports(&mut self, board: Board, boundary: u64) {
        if boundary == 0 || boundary == u64::MAX {
            return;
        }
        self.queued.retain(|p| {
            let own = p.sender() == board.sender_id();
            let diagnostic = p.data_type() == crate::telemetry_schema::data_type("ABORT")
                && p.payload().starts_with(b"SEDS_AUTO_ABORT_V1:");
            let abort_state = p.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE")
                && p.payload() == [15];
            !(own
                && (diagnostic || abort_state)
                && p.timestamp() != 0
                && p.timestamp() != u64::MAX
                && p.timestamp() < boundary)
        });
    }
}

pub(crate) fn model_report_is_old(
    origin: crate::testing_board_lifecycle::ReportOrigin,
    source: crate::network_stamp::Stamp,
) -> bool {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return false;
    }
    sim()
        .try_lock()
        .is_ok_and(|model| model.recovery.report_is_old_at(origin, source))
}

pub(crate) fn observe_model_clock(utc: Option<u64>) {
    if crate::runtime_mode::is_testing() && crate::testing_board_lifecycle::eligible() {
        sim().lock().unwrap().recovery.observe_clock(utc);
    }
}
pub(crate) fn initialize_model_owners(
    state: &crate::state::AppState,
    actual_abort: u8,
    unknown: u8,
) {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::eligible() {
        return;
    }
    let (closed, boundary) = {
        let store = state.launch_history.lock().unwrap();
        (
            store.automatic_actions_inhibited()
                || store.recovery_pending().is_some_and(|p| !p.published),
            store.completed_abort_boundary().unwrap_or_default(),
        )
    };
    let (live_aborted, _) = state.board_abort.masks();
    let aborted = actual_abort | live_aborted;
    let manual = state.manual_abort_intent.pending_epoch().is_some();
    let mut model = sim().lock().unwrap();
    model.recovery.initialize_boot(
        if closed || manual { 0x7f } else { aborted },
        aborted,
        unknown,
        boundary,
    );
    for board in crate::testing_board_lifecycle::BOARDS {
        if model.recovery.blocked(board) {
            model.stop_modeled_outputs(board, 0);
        }
    }
}
pub(crate) fn receive_model_packet(
    board: Board,
    packet: &Packet,
    sample: crate::testing_board_lifecycle::ClockSample,
) -> TelemetryResult<Option<Packet>> {
    use crate::testing_board_lifecycle::Action;
    if !crate::runtime_mode::is_testing() {
        return Ok(None);
    }
    let observed_utc = sample.current();
    if !crate::testing_board_lifecycle::enabled() {
        // A constructed but unselected Dummy is not application proof.
        let p = packet.payload();
        if packet.data_type() != crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
            || p.len() != 32
            || p[0] != 1
            || p[1] != 0
            || packet.sender() != "GS"
        {
            return Ok(None);
        }
        let mut wire = [0; 40];
        wire[0] = 1;
        wire[1] = 7;
        wire[2] = 255;
        wire[4..12].copy_from_slice(&p[4..12]);
        wire[32..40].copy_from_slice(&p[24..32]);
        return crate::testing_board_lifecycle::status_packet(board, wire, observed_utc).map(Some);
    }
    let mut model = sim().lock().unwrap();
    let observed_utc = sample.current();
    let decision = model.recovery.receive(board, packet, observed_utc);
    match decision.action {
        Action::None => {}
        Action::Stop => {
            model.stop_modeled_outputs_at(board, observed_utc, get_current_timestamp_ms())
        }
        Action::Ordinary(ty, value) => model.apply_modeled_packet_at(
            board,
            ty,
            value,
            packet.timestamp(),
            observed_utc,
            get_current_timestamp_ms(),
        ),
    }
    let wire = decision.reply.map(|reply| {
        model
            .recovery
            .status(board, reply, model.modeled_outputs(board), observed_utc)
    });
    drop(model);
    wire.map(|wire| crate::testing_board_lifecycle::status_packet(board, wire, observed_utc))
        .transpose()
}

pub(crate) fn service_model_recovery(
    sample: crate::testing_board_lifecycle::ClockSample,
    boards: &[Board],
) -> TelemetryResult<Vec<(Board, Packet)>> {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return Ok(Vec::new());
    }
    // No wait can turn an old clock observation into fresh authorization.
    let Ok(mut model) = sim().try_lock() else {
        return Ok(Vec::new());
    };
    let jobs = model.recovery.ready_jobs();
    let mut replies = Vec::new();
    for (board, intent) in jobs {
        if !boards.contains(&board) {
            continue;
        }
        let observed_utc = sample.current();
        if model.recovery.ticket_current(board, &intent, observed_utc) {
            model.stop_modeled_outputs_at(board, observed_utc, get_current_timestamp_ms());
        }
        let reply = model.recovery.finish(board, &intent, sample.current());
        if reply.result == 0 {
            model.retire_completed_reports(board, intent.source);
        }
        replies.push((
            board,
            model
                .recovery
                .status(board, reply, model.modeled_outputs(board), observed_utc),
        ));
    }
    drop(model);
    replies
        .into_iter()
        .map(|(board, wire)| {
            crate::testing_board_lifecycle::status_packet(board, wire, sample.current())
                .map(|packet| (board, packet))
        })
        .collect()
}

pub(crate) fn handle_command_stamped(
    cmd: &TelemetryCommand,
    source: u64,
    observed_utc: u64,
) -> bool {
    if !crate::runtime_mode::is_testing() || !crate::testing_board_lifecycle::enabled() {
        return false;
    }
    let mut model = sim().lock().unwrap();
    let boards: &[Board] = if matches!(cmd, TelemetryCommand::RetractPlumbing) {
        &[Board::ActuatorBoard]
    } else {
        &[
            Board::ActuatorBoard,
            Board::ValveBoard,
            Board::FlightComputer,
        ]
    };
    if boards
        .iter()
        .any(|b| !model.recovery.source_allowed(*b, source, observed_utc))
    {
        return false;
    }
    let accepted = model.apply_command(cmd, source);
    if accepted && matches!(cmd, TelemetryCommand::Launch) {
        for &board in boards {
            model.recovery.note_launch(board);
        }
    }
    accepted
}

/// Prepared outside App/Stop/SDK gates; no packet or state authority is minted.
pub(crate) struct PreparedAutomaticReadiness {
    model: Option<&'static Mutex<FlightSimState>>,
}
pub(crate) struct AutomaticReadinessGuard<'a> {
    model: Option<std::sync::MutexGuard<'a, FlightSimState>>,
}
pub(crate) fn prepare_automatic_readiness() -> PreparedAutomaticReadiness {
    PreparedAutomaticReadiness {
        model: (crate::runtime_mode::is_testing() && sim_mode_enabled()).then(sim),
    }
}
impl PreparedAutomaticReadiness {
    pub(crate) fn try_guard(&self) -> Option<AutomaticReadinessGuard<'_>> {
        {
            let model = match self.model {
                None => None,
                Some(model) => {
                    let model = model.try_lock().ok()?;
                    if !matches!(model.flight_state, FlightState::Startup | FlightState::Idle)
                        || model.launch_sequence_started_ms.is_some()
                        || model.actuator_igniter_sequence_started_ms.is_some()
                        || model.launch_time_ms.is_some()
                    {
                        return None;
                    }
                    Some(model)
                }
            };
            Some(AutomaticReadinessGuard { model })
        }
    }
}
impl AutomaticReadinessGuard<'_> {
    /// Scalar assignments only. No queue/schema/clock/provider or packet build.
    pub(crate) fn admitted(&mut self) {
        if let Some(model) = self.model.as_mut() {
            if model.flight_state == FlightState::Startup {
                model.flight_state = FlightState::Idle;
                model.saw_dump_open_after_n2 = false;
                model.saw_dump_closed_after_n2 = false;
                model.nitrous_fill_started_ms = None;
            }
            model.automatic_idle_volatile = true;
        }
    }
}

/// Purely visual/model projection of a GS automatic prelaunch phase. It cannot
/// note per-board state, construct an FC Packet or change any motion/Launch owner.
pub(crate) struct PreparedAutomaticPhase {
    model: Option<&'static Mutex<FlightSimState>>,
    expected: FlightState,
    target: FlightState,
}
pub(crate) struct AutomaticPhaseGuard<'a> {
    model: Option<std::sync::MutexGuard<'a, FlightSimState>>,
    target: FlightState,
}
pub(crate) fn prepare_automatic_phase(
    expected: crate::types::FlightState,
    target: crate::types::FlightState,
) -> PreparedAutomaticPhase {
    PreparedAutomaticPhase {
        model: if crate::runtime_mode::is_testing() {
            let allowed = crate::testing_board_lifecycle::enabled();
            (allowed && sim_mode_enabled()).then(sim)
        } else {
            None
        },
        expected,
        target,
    }
}
impl PreparedAutomaticPhase {
    pub(crate) fn try_guard(&self) -> Option<AutomaticPhaseGuard<'_>> {
        {
            let model = match self.model {
                None => None,
                Some(model) => {
                    let model = model.try_lock().ok()?;
                    let matches = model.flight_state == self.expected
                        || (self.expected == FlightState::Startup
                            && model.flight_state == FlightState::Idle);
                    if !matches
                        || model.launch_time_ms.is_some()
                        || model.launch_sequence_started_ms.is_some()
                        || model.actuator_igniter_sequence_started_ms.is_some()
                    {
                        return None;
                    }
                    Some(model)
                }
            };
            Some(AutomaticPhaseGuard {
                model,
                target: self.target,
            })
        }
    }
}
impl AutomaticPhaseGuard<'_> {
    pub(crate) fn admitted(&mut self) {
        if let Some(model) = self.model.as_mut() {
            model.flight_state = self.target;
            if self.target != FlightState::FillTest {
                model.saw_dump_open_after_n2 = false;
                model.saw_dump_closed_after_n2 = false;
            }
            if !matches!(self.target, FlightState::NitrousFill | FlightState::Armed) {
                model.nitrous_fill_started_ms = None;
            }
            model.automatic_idle_volatile = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::board_recovery::ReadyIgnitionFixture;
    /// The modeled FC reports its Kalman filter from Launch on, so a
    /// simulated flight shows it running instead of warning it never started.
    #[test]
    fn the_modeled_fc_reports_its_kalman_filter_from_launch() {
        use crate::types::FlightState as F;
        let estimator = |sim: &super::FlightSimState| {
            sim.queued
                .iter()
                .filter(|pkt| {
                    pkt.data_type() == crate::telemetry_schema::data_type("BOARD_HEALTH")
                        && pkt.sender() == "FC"
                })
                .map(|pkt| {
                    let words: Vec<u32> = pkt
                        .payload()
                        .chunks(4)
                        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                        .collect();
                    crate::fc_estimator::decode(&words).expect("estimator words")
                })
                .collect::<Vec<_>>()
        };
        let mut sim = super::FlightSimState::new();
        sim.flight_state = F::Armed;
        sim.queue_housekeeping(1_000);
        assert!(estimator(&sim).is_empty(), "nothing before Launch");
        sim.queued.clear();
        sim.set_flight_state(F::Launch, 5_000);
        let started = estimator(&sim);
        assert_eq!(started.len(), 1, "reported at once");
        assert_eq!(
            (started[0].phase, started[0].start_tick),
            (crate::fc_estimator::Phase::Running, Some(4_992))
        );
        sim.queued.clear();
        sim.set_flight_state(F::Ascent, 6_000);
        sim.queue_housekeeping(7_000);
        let later = estimator(&sim);
        assert_eq!(later.len(), 1, "one start per flight");
        assert_eq!(
            (later[0].phase, later[0].cycles, later[0].start_tick),
            (crate::fc_estimator::Phase::Converged, 101, Some(4_992))
        );
        sim.queued.clear();
        sim.set_flight_state(F::Aborted, 8_000);
        sim.queue_housekeeping(9_000);
        assert!(estimator(&sim).is_empty());
    }
    async fn ready_launch_fixture() -> ReadyIgnitionFixture {
        crate::board_recovery::ready_ignition_fixture_for_test().await
    }
    #[tokio::test]
    async fn retained_stop_orders_actual_testing_model_launch_and_visual_idle_does_not_rearm() {
        crate::mode_suite!(Testing);
        if crate::operator_queue::isolated_simulated_case(
            module_path!(),
            "retained_stop_orders_actual_testing_model_launch_and_visual_idle_does_not_rearm",
        ) {
            return;
        }
        let stopped_ready = ready_launch_fixture().await;
        let state = stopped_ready.state.clone();
        let mut model = super::FlightSimState::new();
        model.flight_state = crate::types::FlightState::Armed;
        let ticket = crate::gse::inhibit_automatic_actions_for_launch(&state).unwrap();
        state.manual_abort_intent.request();
        assert!(
            crate::gse::admit_simulated_launch(&state, ticket, || model
                .apply_command(&crate::types::TelemetryCommand::Launch, 1000))
            .is_err()
        );
        assert_eq!(model.flight_state, crate::types::FlightState::Armed);
        let current_ready = ready_launch_fixture().await;
        let current = current_ready.state.clone();
        let ticket = crate::gse::inhibit_automatic_actions_for_launch(&current).unwrap();
        crate::gse::admit_simulated_launch(&current, ticket, || {
            model.apply_command(&crate::types::TelemetryCommand::Launch, 1000)
        })
        .unwrap();
        assert_eq!(model.flight_state, crate::types::FlightState::Launch);
        model.flight_state = crate::types::FlightState::Idle;
        current.set_local_flight_state(crate::types::FlightState::Idle);
        assert!(crate::gse::inhibit_automatic_actions_for_launch(&current).is_err());
        assert!(
            crate::telemetry_task::command_at_dispatch(
                &current,
                crate::types::TelemetryCommand::AutomaticAbort {
                    generation: crate::gse::automatic_generation(&current)
                }
            )
            .is_none()
        );
    }
    #[tokio::test]
    async fn private_fill_and_cold_flow_wrappers_require_the_real_dispatch_owner() {
        crate::mode_suite!(Testing);
        let state = crate::state::tests::test_app_state().await;
        let origin = crate::fill_recording::Captured::capture(&state).bind(
            crate::fill_recording::Authority::Physical {
                current: std::sync::Arc::new(|| true),
            },
            None,
        );
        let key = crate::sequence_progress::RunKey {
            backend_instance: "1".repeat(32),
            reset_epoch: "2".repeat(16),
            run_id: "3".repeat(32),
        };
        assert!(key.valid());
        let mut sim = super::FlightSimState::new();
        let valves = sim.valves.clone();
        let flight_state = sim.flight_state;
        let pressure = sim.ox_tank_pressure_psi;
        let mass = sim.loadcell_mass_kg;
        assert!(sim.queued.is_empty());
        for command in [
            crate::types::TelemetryCommand::FillWithRecording { origin },
            crate::types::TelemetryCommand::ColdFlowPanelRelease {
                key,
                generation: crate::gse::automatic_generation(&state),
                awaiting_at_edge: true,
            },
        ] {
            assert!(!sim.apply_command(&command, 1000));
            assert_eq!(sim.valves, valves);
            assert_eq!(sim.flight_state, flight_state);
            assert_eq!(sim.ox_tank_pressure_psi, pressure);
            assert_eq!(sim.loadcell_mass_kg, mass);
            assert!(sim.queued.is_empty());
            assert!(sim.launch_sequence_started_ms.is_none());
            assert!(sim.actuator_igniter_sequence_started_ms.is_none());
        }
    }

    #[test]
    fn automatic_abort_intent_requires_the_normal_dispatch_guard() {
        crate::mode_suite!(Testing);
        let mut sim = super::FlightSimState::new();
        let valves = sim.valves.clone();
        let flight_state = sim.flight_state;
        assert!(!sim.apply_command(
            &crate::types::TelemetryCommand::AutomaticAbort { generation: 1 },
            1_000
        ));
        assert_eq!(sim.valves, valves);
        assert_eq!(sim.flight_state, flight_state);
    }

    #[test]
    fn hitl_controls_are_forwarded_without_simulating_output_effects() {
        // Compiled only by feature combinations no build used: in no suite.
        if !crate::runtime_mode::test_support::suite(&[]) {
            return;
        }
        use crate::types::TelemetryCommand::*;
        let mut sim = super::FlightSimState::new();
        let valves = sim.valves.clone();
        for command in [
            ToggleGroundStationControl,
            ToggleAvBayUnderglow,
            ToggleFlightBuzzer,
            AdvanceFlightState,
            RewindFlightState,
            DeployParachute,
            ExpandParachute,
            ReinitSensors,
            ReinitBarometer,
            ReinitIMU,
            DisableIMU,
            Postinit,
        ] {
            assert!(
                !sim.apply_command(&command, 1_000),
                "absorbed HITL control {command:?}"
            );
            assert_eq!(sim.valves, valves);
        }
    }

    #[test]
    fn fc_operator_commands_are_forwarded_not_simulated() {
        crate::mode_suite!(Testing);
        use crate::types::TelemetryCommand::*;
        // Sensor re-inits and Kalman stop/reset exist in testing mode: the
        // telemetry task sends them to the FC; the model never absorbs them.
        let mut sim = super::FlightSimState::new();
        let (valves, state) = (sim.valves.clone(), sim.flight_state);
        for command in [
            ReinitSensors,
            ReinitBarometer,
            ReinitIMU,
            DisableIMU,
            KalmanStop,
            KalmanReset,
        ] {
            assert!(!sim.apply_command(&command, 1_000), "absorbed {command:?}");
            assert_eq!(sim.valves, valves);
            assert_eq!(sim.flight_state, state);
        }
    }

    #[test]
    fn backend_sequence_commands_are_not_consumed_by_the_flight_simulator() {
        crate::mode_suite!(Testing);
        use crate::types::TelemetryCommand::*;
        for command in [
            StartFill,
            PauseFill,
            CancelFill,
            ValveSelfTest,
            NitrogenTest,
        ] {
            assert!(!super::handle_command(&command));
        }
    }
    #[test]
    fn queued_flight_state_is_prioritized_for_launch_clock_sync() {
        crate::mode_suite!(Testing);
        let mut sim = super::FlightSimState::new();
        // The ordering oracle needs TWO reportable frames. TestFire's
        // default volatile Idle intentionally cannot create an FC origin.
        // Startup is reportable in every selected Testing mode; keep the
        // provenance flag unchanged rather than bypassing that safety rule.
        sim.flight_state = crate::types::FlightState::Startup;
        sim.recovery.initialize(0, 0, 0);
        sim.queue_umbilical_status(super::ActuatorBoardCommands::IgniterOn as u8, true, 1_000);
        let status_original = sim.queued.front().unwrap().packet.clone();
        sim.queue_flight_state(1_000);
        assert_eq!(
            sim.queued.len(),
            2,
            "both real queue producers must execute before testing priority"
        );
        let flight_original = sim
            .queued
            .iter()
            .find(|p| p.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .expect("explicit reportable Startup must produce the priority candidate")
            .packet
            .clone();

        let pkt = sim
            .pop_next_queued()
            .expect("queued flight state packet should be returned");

        assert_eq!(
            pkt.data_type(),
            crate::telemetry_schema::data_type("FLIGHT_STATE")
        );
        assert_eq!(
            pkt.sender(),
            crate::types::Board::FlightComputer.sender_id()
        );
        assert_eq!(pkt.payload(), [crate::types::FlightState::Startup as u8]);
        assert_eq!(
            (pkt.packet_id(), pkt.timestamp()),
            (flight_original.packet_id(), flight_original.timestamp())
        );
        let next = sim
            .pop_next_queued()
            .expect("lower-priority status must remain owned");
        assert_eq!(
            next.data_type(),
            crate::telemetry_schema::data_type("UMBILICAL_STATUS")
        );
        assert_eq!(
            (next.packet_id(), next.timestamp(), next.payload()),
            (
                status_original.packet_id(),
                status_original.timestamp(),
                status_original.payload()
            )
        );
        assert!(sim.pop_next_queued().is_none());
    }

    #[test]
    fn volatile_testfire_idle_does_not_mint_fc_origin_frame() {
        // Compiled only by feature combinations no build used: in no suite.
        if !crate::runtime_mode::test_support::suite(&[]) {
            return;
        }
        let mut sim = super::FlightSimState::new();
        assert_eq!(sim.flight_state, crate::types::FlightState::Idle);
        assert!(sim.automatic_idle_volatile);
        sim.queue_umbilical_status(super::ActuatorBoardCommands::IgniterOn as u8, true, 1_000);
        let original = sim.queued.front().unwrap().packet.clone();
        assert_eq!(sim.queued.len(), 1);
        sim.queue_flight_state(1_000);
        // Refusing to mint an FC report is the production provenance contract,
        // not a priority failure. Preserve the existing status original.
        assert_eq!(sim.queued.len(), 1);
        assert!(
            sim.queued
                .iter()
                .all(|p| p.data_type() != crate::telemetry_schema::data_type("FLIGHT_STATE"))
        );
        assert_eq!(sim.flight_state, crate::types::FlightState::Idle);
        assert!(sim.automatic_idle_volatile);
        let packet = sim.pop_next_queued().unwrap();
        assert_eq!(
            packet.data_type(),
            crate::telemetry_schema::data_type("UMBILICAL_STATUS")
        );
        assert_eq!(
            (
                packet.packet_id(),
                packet.timestamp(),
                packet.sender(),
                packet.payload()
            ),
            (
                original.packet_id(),
                original.timestamp(),
                original.sender(),
                original.payload()
            )
        );
        assert!(sim.pop_next_queued().is_none());
    }

    #[test]
    fn housekeeping_queues_actuator_valve_states() {
        crate::mode_suite!(Testing);
        let mut sim = super::FlightSimState::new();
        sim.queue_housekeeping(1_000);

        let mut actuator_statuses = std::collections::HashSet::new();
        while let Some(pkt) = sim.queued.pop_front() {
            if pkt.data_type() != crate::telemetry_schema::data_type("UMBILICAL_STATUS") {
                continue;
            }
            if pkt.sender() != crate::types::Board::ActuatorBoard.sender_id() {
                continue;
            }
            let payload = pkt.payload();
            if let Some(cmd_id) = payload.first().copied() {
                actuator_statuses.insert(cmd_id);
            }
        }

        assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::NitrogenOpen as u8)));
        assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::NitrousOpen as u8)));
        assert!(actuator_statuses.contains(&(super::ActuatorBoardCommands::RetractPlumbing as u8)));
    }

    #[test]
    fn kalman_filter_packets_are_scheduled_for_the_matching_flight_phase() {
        crate::mode_suite!(Testing);
        use crate::types::FlightState;

        for state in [
            FlightState::Startup,
            FlightState::Idle,
            FlightState::PreFill,
            FlightState::FillTest,
            FlightState::NitrogenFill,
            FlightState::NitrousFill,
            FlightState::Armed,
            FlightState::Aborted,
        ] {
            let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
            assert!(
                !sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
            );
            assert!(
                !sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
            );
        }

        for state in [
            FlightState::Launch,
            FlightState::Ascent,
            FlightState::Coast,
            FlightState::Apogee,
        ] {
            let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
            assert!(
                sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
            );
            assert!(
                !sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
            );
        }

        for state in [
            FlightState::Descent,
            FlightState::Reefing,
            FlightState::Landed,
            FlightState::Recovery,
        ] {
            let sequence = super::sensor_sequence_for_state(state, super::SimLink::AvBay);
            assert!(
                sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("DESCENT_STATE"))
            );
            assert!(
                !sequence
                    .iter()
                    .any(|spec| spec.dtype == crate::telemetry_schema::data_type("ASCENT_STATE"))
            );
        }
    }

    #[test]
    fn fill_system_schedule_is_separate_from_av_bay_schedule() {
        crate::mode_suite!(Testing);
        use crate::types::FlightState;

        let av_bay = super::sensor_sequence_for_state(FlightState::Idle, super::SimLink::AvBay);
        let fill = super::sensor_sequence_for_state(FlightState::Idle, super::SimLink::FillSystem);

        assert!(av_bay.iter().all(|spec| {
            matches!(
                spec.sender,
                crate::types::Board::FlightComputer
                    | crate::types::Board::PowerBoard
                    | crate::types::Board::RFBoard
            )
        }));
        assert!(fill.iter().all(|spec| {
            matches!(
                spec.sender,
                crate::types::Board::DaqBoard
                    | crate::types::Board::GatewayBoard
                    | crate::types::Board::ValveBoard
            )
        }));
        assert!(fill.iter().any(|spec| spec.dtype
            == crate::telemetry_schema::data_type("OX_TANK_PRESSURE")
            && spec.sender == crate::types::Board::ValveBoard));
        assert!(
            av_bay
                .iter()
                .any(|spec| spec.dtype == crate::telemetry_schema::data_type("IMU_DATA"))
        );
    }

    #[test]
    fn operator_mode_state_controls_are_forwarded_without_model_effects() {
        // Compiled only by feature combinations no build used: in no suite.
        if !crate::runtime_mode::test_support::suite(&[]) {
            return;
        }
        let mut sim = super::FlightSimState::new();
        sim.flight_state = crate::types::FlightState::Armed;
        sim.launch_sequence_started_ms = Some(10);
        sim.actuator_igniter_sequence_started_ms = Some(20);
        sim.launch_time_ms = Some(30);
        let valves = sim.valves.clone();
        let timers = (
            sim.launch_sequence_started_ms,
            sim.actuator_igniter_sequence_started_ms,
            sim.launch_time_ms,
        );
        let queued = sim.queued.len();
        for command in [
            crate::types::TelemetryCommand::AdvanceFlightState,
            crate::types::TelemetryCommand::RewindFlightState,
        ] {
            assert!(
                !sim.apply_command(&command, 60_000),
                "model consumed {command:?}"
            );
            assert_eq!(sim.flight_state, crate::types::FlightState::Armed);
            assert_eq!(sim.valves, valves);
            assert_eq!(
                (
                    sim.launch_sequence_started_ms,
                    sim.actuator_igniter_sequence_started_ms,
                    sim.launch_time_ms
                ),
                timers
            );
            assert_eq!(sim.queued.len(), queued);
        }
    }

    /// The modeled FC sends BAROMETER_DATA as its own `baro { alt, prs, tmp }`,
    /// and every station consumer reads it back that way.
    #[test]
    fn modeled_barometer_round_trips_in_fc_order() {
        use crate::telemetry_schema::baro;
        let mut sim = super::FlightSimState::new();
        sim.altitude_ft = 1_000.5;
        let spec = super::SimSensorSpec {
            dtype: crate::telemetry_schema::types::BAROMETER_DATA,
            sender: super::Board::FlightComputer,
        };
        let pkt = sim
            .next_sensor_packet(spec, 1_000)
            .unwrap()
            .expect("barometer packet");
        let values = pkt.data_as_f32().unwrap();
        assert_eq!(values.len(), 3);
        let altitude_m = sim.altitude_ft * 0.3048;
        assert!(altitude_m > 300.0);
        assert!(
            (values[baro::ALTITUDE_M] - altitude_m).abs() < 1e-3,
            "{values:?}"
        );
        assert!(
            (95_000.0..100_000.0).contains(&values[baro::PRESSURE_PA]),
            "{values:?}"
        );
        assert!(
            (20.0..24.0).contains(&values[baro::TEMPERATURE_C]),
            "{values:?}"
        );
        let reference = crate::fc_estimator::reference_pressure(&values).expect("plausible sample");
        assert!((reference - 101_325.0).abs() < 100.0, "{reference}");
        let row = crate::types::TelemetryRow {
            timestamp_ms: 1_000,
            data_type: "BAROMETER_DATA".into(),
            sender_id: "FC".into(),
            values: values.iter().copied().map(Some).collect(),
            over_range: 0,
            over_range_low: 0,
        };
        let maxima = crate::flight_maxima::samples(&row);
        assert_eq!(maxima.len(), 1);
        assert!((maxima[0].1 - f64::from(altitude_m)).abs() < 1e-3);
        let mut warnings = std::collections::HashSet::new();
        crate::safety_task::check_baro_thresholds(&values, &mut warnings);
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}

#[cfg(test)]
mod automatic_phase_tests;

#[cfg(test)]
#[path = "flight_sim/expanded_plant_tests.rs"]
mod expanded_plant_tests;

#[cfg(test)]
#[path = "flight_sim/sdk_model_tests.rs"]
mod sdk_model_tests;
