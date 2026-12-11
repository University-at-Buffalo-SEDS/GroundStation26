//! Sensor sequences and packet builders.

use super::*;

pub(super) fn sensor_sequence_for_state(
    state: FlightState,
    link: SimLink,
) -> &'static [SimSensorSpec] {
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
pub(super) fn next_sensor_index(state: &mut FlightSimState, link: SimLink, len: usize) -> usize {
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
pub(super) fn next_scheduled_sensor_packet(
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
pub(super) fn next_scheduled_loadcell_packet(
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
pub(super) fn next_scheduled_pressure_transducer_packet(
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
pub(super) fn sim_endpoints_for_datatype(dtype: DataType) -> Vec<DataEndpoint> {
    match dtype {
        ty if ty == crate::telemetry_schema::data_type("GPS_DATA")
            || ty == crate::telemetry_schema::data_type("GPS_NAV") =>
        {
            vec![
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            ]
        }
        ty if ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER") => {
            vec![crate::telemetry_schema::endpoint("GROUND_STATION")]
        }
        _ => vec![crate::telemetry_schema::endpoint("GROUND_STATION")],
    }
}
pub(super) fn next_due_link(state: &FlightSimState, now_ms: u64) -> Option<SimLink> {
    let fill_due = now_ms.saturating_sub(state.last_fill_system_sensor_emit_ms)
        >= FILL_SYSTEM_SENSOR_PERIOD_MS;
    let av_due = now_ms.saturating_sub(state.last_av_bay_sensor_emit_ms) >= AV_BAY_SENSOR_PERIOD_MS;

    match (fill_due, av_due) {
        (true, true) | (true, false) => Some(SimLink::FillSystem),
        (false, true) => Some(SimLink::AvBay),
        (false, false) => None,
    }
}
pub(super) fn mark_sensor_link_emitted(state: &mut FlightSimState, link: SimLink, now_ms: u64) {
    match link {
        SimLink::AvBay => state.last_av_bay_sensor_emit_ms = now_ms,
        SimLink::FillSystem => state.last_fill_system_sensor_emit_ms = now_ms,
    }
}
pub(super) fn is_valve_board_command(cmd_id: u8) -> bool {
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
pub(super) fn sim() -> &'static Mutex<FlightSimState> {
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
pub(super) fn sim_requested() -> bool {
    std::env::var("GS_SIM_MODE")
        .ok()
        .as_deref()
        .map(|v| !matches!(v, "0" | "false" | "FALSE" | "off" | "OFF"))
        .unwrap_or(true)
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
