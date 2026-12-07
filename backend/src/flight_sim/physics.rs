//! `FlightSimState`: launch/ground sequences, physics, the ground plant, flight profiles and sensor packets.

use super::*;

impl FlightSimState {
    pub(super) fn update_launch_sequence(&mut self, now_ms: u64) {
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
    pub(super) fn update_ground_sequence(&mut self, now_ms: u64) {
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
    pub(super) fn update_physics(&mut self, now_ms: u64) {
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
    pub(super) fn apply_flight_profile(&mut self, t: f32, dt_s: f32, now_ms: u64) {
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
    pub(super) fn next_sensor_packet(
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
                    (self.origin.lat_deg + f64::from(dlat_deg)) as f32,
                    (self.origin.lon_deg + f64::from(dlon_deg)) as f32,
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
            // The simulated RF board sends its fix as GPS_NAV (11 values).
            ty if ty == crate::telemetry_schema::data_type("GPS_NAV") => {
                let dlat_deg = (self.altitude_ft / 5_280.0) * 0.00001;
                let dlon_deg = dlat_deg * 0.8;
                // The track drifts with altitude (lat/lon above), so its
                // horizontal velocity follows the vertical rate.
                const M_PER_DEG: f32 = 111_320.0;
                let dlat_deg_per_s = (self.velocity_fps / 5_280.0) * 0.00001;
                let vel_n = dlat_deg_per_s * M_PER_DEG;
                let vel_e = dlat_deg_per_s
                    * 0.8
                    * M_PER_DEG
                    * self.origin.lat_deg.to_radians().cos() as f32;
                let vel_d = -self.velocity_fps * 0.3048;
                // GPS_NAV altitude is MSL: the pad's height plus the height
                // above the pad (the pad height alone when none is configured).
                let alt_msl_m =
                    self.origin.alt_msl_m.unwrap_or(0.0) + f64::from(self.altitude_ft * 0.3048);
                crate::gps_fix::payload_bytes(&crate::gps_fix::nav_values(
                    (self.origin.lat_deg
                        + f64::from(dlat_deg)
                        + rng.random_range(-0.00002..0.00002_f64)) as f32,
                    (self.origin.lon_deg
                        + f64::from(dlon_deg)
                        + rng.random_range(-0.00002..0.00002_f64)) as f32,
                    alt_msl_m as f32,
                    Some([vel_n, vel_e, vel_d]),
                    Some(2.5),
                    Some(4.0),
                    Some(0.3),
                    3,
                    12,
                ))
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
/// The tank plant's parameters with the regulator set pressures from
/// Settings (station_parameters).
pub(super) fn plant_parameters(
    values: &crate::station_parameters::Values,
) -> ground_plant::Parameters {
    use crate::station_parameters::N2O_REGULATOR_SET_PSI;
    ground_plant::Parameters {
        nitrogen_supply_psi: crate::station_parameters::n2_supply_psi(values),
        nitrous_regulator_psi: values.get(N2O_REGULATOR_SET_PSI),
        ..Default::default()
    }
}
impl FlightSimState {
    pub(super) fn update_ground_plant(&mut self, now: u64) {
        let parameters = plant_parameters(&crate::station_parameters::current());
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
    pub(super) fn modeled_outputs(&self, board: Board) -> u32 {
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
    pub(super) fn stop_modeled_outputs(&mut self, board: Board, now: u64) {
        self.stop_modeled_outputs_at(board, now, now);
    }
    pub(super) fn stop_modeled_outputs_at(
        &mut self,
        board: Board,
        now: u64,
        receipt_model_ms: u64,
    ) {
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
    pub(super) fn apply_modeled_packet(
        &mut self,
        board: Board,
        ty: crate::testing_board_lifecycle::Kind,
        value: u8,
        now: u64,
    ) {
        self.apply_modeled_packet_at(board, ty, value, now, now, now);
    }
    pub(super) fn apply_modeled_packet_at(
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
    pub(super) fn retire_completed_reports(&mut self, board: Board, boundary: u64) {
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
