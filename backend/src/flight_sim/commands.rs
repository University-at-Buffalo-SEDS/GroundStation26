//! `FlightSimState`: construction, queued packets and command application.

use super::*;

impl FlightSimState {
    pub(super) fn new() -> Self {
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
            drift_m: 0.0,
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
            origin: origin::DEFAULT_ORIGIN,
            queued: VecDeque::new(),
        }
    }
    pub(super) fn reset(&mut self, now_ms: u64) {
        let retained = crate::runtime_mode::is_testing().then(|| {
            let mut owner = std::mem::replace(
                &mut self.recovery,
                crate::testing_board_lifecycle::Owner::new(),
            );
            owner.reboot();
            owner
        });
        let origin = self.origin;
        *self = Self::new();
        // The caller re-reads the configured origin after the reset
        // (`refresh_origin`); until then the model keeps its current one.
        self.origin = origin;
        // reset() is reached only from the explicit owned ResetSim command;
        // unlike constructor/readiness it intentionally restores model authority.
        self.automatic_idle_volatile = false;
        if let Some(retained) = retained {
            self.recovery = retained;
        }
        self.queue_flight_state(now_ms);
        self.queue_housekeeping(now_ms);
    }
    pub(super) fn valve_on(&self, cmd_id: u8) -> bool {
        self.valves.get(&cmd_id).copied().unwrap_or(false)
    }
    pub(super) fn set_flight_state(&mut self, fs: FlightState, now_ms: u64) {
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
    pub(super) fn queue_fc_estimator_health(&mut self, now_ms: u64) {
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
    pub(super) fn queue_flight_state(&mut self, now_ms: u64) {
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
    pub(super) fn pop_next_queued(&mut self) -> Option<QueuedPacket> {
        let flight_state_idx = self
            .queued
            .iter()
            .position(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"));
        flight_state_idx
            .and_then(|idx| self.queued.remove(idx))
            .or_else(|| self.queued.pop_front())
    }
    pub(super) fn queue_abort(&mut self, board: Board, reason: &str, now_ms: u64) {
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
    pub(super) fn queue_umbilical_status(&mut self, cmd_id: u8, on: bool, now_ms: u64) {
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
    pub(super) fn queue_board_heartbeat(&mut self, board: Board, now_ms: u64) {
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
    pub(super) fn queue_scalar_f32(
        &mut self,
        dtype: DataType,
        sender: Board,
        value: f32,
        now_ms: u64,
    ) {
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
    pub(super) fn queue_housekeeping(&mut self, now_ms: u64) {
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
    pub(super) fn apply_command(&mut self, cmd: &TelemetryCommand, now_ms: u64) -> bool {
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
    pub(super) fn update_actuator_igniter_sequence(&mut self, now_ms: u64) {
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
}
