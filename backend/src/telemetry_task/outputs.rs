//! Umbilical valve state, fill output packets and guarded plumbing commands.

use super::*;

pub(super) fn umbilical_state_key(cmd_id: u8, on: bool) -> Option<(u8, bool)> {
    use ActuatorBoardCommands as A;
    use ValveBoardCommands as V;

    match cmd_id {
        x if x == V::PilotOpen as u8 => Some((V::PilotOpen as u8, on)),
        x if x == V::PilotClose as u8 => Some((V::PilotOpen as u8, false)),
        x if x == V::NormallyOpenOpen as u8 => Some((V::NormallyOpenOpen as u8, on)),
        x if x == V::NormallyOpenClose as u8 => Some((V::NormallyOpenOpen as u8, false)),
        x if x == V::DumpOpen as u8 => Some((V::DumpOpen as u8, on)),
        x if x == V::DumpClose as u8 => Some((V::DumpOpen as u8, false)),
        x if x == A::IgniterOn as u8 => Some((A::IgniterOn as u8, on)),
        x if x == A::IgniterOff as u8 => Some((A::IgniterOn as u8, false)),
        x if x == A::NitrogenOpen as u8 => Some((A::NitrogenOpen as u8, on)),
        x if x == A::NitrogenClose as u8 => Some((A::NitrogenOpen as u8, false)),
        x if x == A::NitrousOpen as u8 => Some((A::NitrousOpen as u8, on)),
        x if x == A::NitrousClose as u8 => Some((A::NitrousOpen as u8, false)),
        x if x == A::RetractPlumbing as u8 => Some((A::RetractPlumbing as u8, on)),
        _ => None,
    }
}
pub(super) fn effective_umbilical_valve_state(state: &AppState, key_cmd_id: u8) -> Option<bool> {
    state
        .get_pending_umbilical_valve_state(key_cmd_id)
        .or_else(|| state.get_umbilical_valve_state(key_cmd_id))
}
/// The fill-side controller packet an operator output press sends now: the
/// direction its dispatch arm above picks from the effective valve state.
/// None for any other command.
pub(crate) fn fill_output_packet(state: &AppState, name: &str) -> Option<(DataType, u8)> {
    use ActuatorBoardCommands as A;
    use ValveBoardCommands as V;
    let on = |key: u8| effective_umbilical_valve_state(state, key).unwrap_or(false);
    let valve = crate::telemetry_schema::data_type("VALVE_COMMAND");
    let actuator = crate::telemetry_schema::data_type("ACTUATOR_COMMAND");
    let pick = |is_on: bool, off: u8, open: u8| if is_on { off } else { open };
    Some(match name {
        "Pilot" => (
            valve,
            pick(
                on(V::PilotOpen as u8),
                V::PilotClose as u8,
                V::PilotOpen as u8,
            ),
        ),
        "NormallyOpen" => {
            let key = V::NormallyOpenOpen as u8;
            let close = effective_umbilical_valve_state(state, key)
                .unwrap_or(state.local_flight_state_snapshot() == FlightState::Armed);
            (
                valve,
                pick(close, V::NormallyOpenClose as u8, V::NormallyOpenOpen as u8),
            )
        }
        "Dump" => (
            valve,
            pick(on(V::DumpOpen as u8), V::DumpClose as u8, V::DumpOpen as u8),
        ),
        "Igniter" => (
            actuator,
            pick(
                on(A::IgniterOn as u8),
                A::IgniterOff as u8,
                A::IgniterOn as u8,
            ),
        ),
        "Nitrogen" => (
            actuator,
            pick(
                on(A::NitrogenOpen as u8),
                A::NitrogenClose as u8,
                A::NitrogenOpen as u8,
            ),
        ),
        "Nitrous" => (
            actuator,
            pick(
                on(A::NitrousOpen as u8),
                A::NitrousClose as u8,
                A::NitrousOpen as u8,
            ),
        ),
        "NitrogenClose" => (actuator, A::NitrogenClose as u8),
        "NitrousClose" => (actuator, A::NitrousClose as u8),
        _ => return None,
    })
}
pub(super) fn queue_guarded_plumbing_motion(
    state: &Arc<AppState>,
    router: &Router,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
) {
    let key = ActuatorBoardCommands::RetractPlumbing as u8;
    if state.get_umbilical_valve_state(key).is_none() {
        emit_notification_warning(
            state,
            "Plumbing state is unconfirmed; wait for fresh board feedback.",
        );
        return;
    }
    if state.get_pending_umbilical_valve_state(key) == Some(true)
        || effective_umbilical_valve_state(state, key) == Some(true)
    {
        return;
    }
    match crate::gse::queue_plumbing_with_stop_fence(state, router, origin) {
        Ok(()) => {}
        Err(message) => {
            emit_notification_warning(state, message);
            return;
        }
    }
    state.set_pending_umbilical_valve_state(key, true);
    flush_command_tx(router, "RetractPlumbing command tx");
    sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
}
pub(super) fn queue_guarded_fill_command(
    state: &Arc<AppState>,
    router: &Router,
    data_type: DataType,
    key_cmd_id: u8,
    desired_state: bool,
    cmd_payload: u8,
    label: &str,
) {
    if desired_state
        && key_cmd_id != ValveBoardCommands::DumpOpen as u8
        && state.get_umbilical_valve_state(key_cmd_id).is_none()
    {
        emit_warning(
            state,
            "Valve state is unconfirmed; wait for fresh board feedback or use an explicit close/abort action",
        );
        return;
    }
    /* A second operator action must be able to reverse an unacknowledged
     * command. Previously any pending open suppressed the following close,
     * so the UI appeared to work in one direction only whenever the status
     * return path was delayed. Only deduplicate the same target. */
    if state.get_pending_umbilical_valve_state(key_cmd_id) == Some(desired_state) {
        return;
    }
    if effective_umbilical_valve_state(state, key_cmd_id) == Some(desired_state) {
        return;
    }
    match crate::gse::queue_controller_with_stop_fence(state, router, data_type, &[cmd_payload]) {
        Ok(true) => {}
        Ok(false) => {
            let ota = crate::firmware_update::controller_board(data_type)
                .and_then(|board| state.ota_interlock.refusal(board));
            if let Some(reason) = ota {
                emit_notification_warning(state, format!("{label} refused: {reason}"));
                return;
            }
            emit_notification_warning(
                state,
                if state.abort_indicator_latched() {
                    crate::gse::ABORT_LATCH_OUTPUT_REFUSAL
                } else {
                    "Manual Stop is pending; control command was not queued"
                },
            );
            return;
        }
        Err(err) => {
            log_telemetry_error(&format!("failed to queue {label}"), err);
            return;
        }
    }
    log_command_dispatch(label, "umbilical_comms", data_type, &[cmd_payload]);
    state.set_pending_umbilical_valve_state(key_cmd_id, desired_state);
    flush_command_tx(router, &format!("{label} tx"));
    sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
}
pub(super) const VALVE_STATE_DATA_TYPE: &str = "VALVE_STATE";
pub(super) fn bool_to_f32(value: Option<bool>) -> Option<f32> {
    value.map(|v| if v { 1.0 } else { 0.0 })
}
pub(super) fn valve_state_values(state: &AppState) -> [Option<f32>; 8] {
    use ActuatorBoardCommands as A;
    use ValveBoardCommands as V;

    [
        bool_to_f32(state.get_umbilical_valve_state(V::PilotOpen as u8)),
        bool_to_f32(state.get_umbilical_valve_state(V::NormallyOpenOpen as u8)),
        bool_to_f32(state.get_umbilical_valve_state(V::DumpOpen as u8)),
        bool_to_f32(state.get_umbilical_valve_state(A::IgniterOn as u8)),
        bool_to_f32(state.get_umbilical_valve_state(A::NitrogenOpen as u8)),
        bool_to_f32(state.get_umbilical_valve_state(A::NitrousOpen as u8)),
        bool_to_f32(state.get_umbilical_valve_state(A::RetractPlumbing as u8)),
        None,
    ]
}
pub(super) const DB_RETRIES: usize = 5;
pub(super) const DB_RETRY_DELAY_MS: u64 = 50;
