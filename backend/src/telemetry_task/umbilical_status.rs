//! Umbilical status ownership, validation and application at ingress.

use super::*;

// Status ownership follows the raw firmware command, before close aliases are
// normalized. Relays preserve the original sender; compact addresses resolve
// through the router's discovered hostname before the owner comparison.
pub(super) const UNOWNED_UMBILICAL_STATUS: &str = "umbilical status sender does not own command";
pub(super) fn umbilical_status_owner(command: u8) -> Option<Board> {
    match command {
        0..=6 => Some(Board::ValveBoard),
        7..=13 => Some(Board::ActuatorBoard),
        _ => None,
    }
}
pub(super) fn owned_umbilical_status(
    state: &AppState,
    pkt: &Packet,
) -> Result<(Board, u8, bool), &'static str> {
    let data = pkt
        .data_as_u8()
        .map_err(|_| "expected 2-byte umbilical status payload")?;
    if data.len() != 2 {
        return Err("expected 2-byte umbilical status payload");
    }
    if data[1] > 1 {
        return Err("umbilical status state must be 0 or 1");
    }
    let owner = umbilical_status_owner(data[0]).ok_or("unknown umbilical status command")?;
    if state.board_from_network_sender(pkt.sender()) != Some(owner) {
        return Err(UNOWNED_UMBILICAL_STATUS);
    }
    Ok((owner, data[0], data[1] == 1))
}
/// Validated once at physical ingress. Fields stay private so later discovery
/// cannot replace its owner, command, packet identity or arrival clocks.
pub(crate) struct ValidatedUmbilicalStatus {
    pub(super) packet: Packet,
    pub(super) owner: Board,
    pub(super) command: u8,
    pub(super) on: bool,
    pub(super) received_ms: u64,
    pub(super) receipt: crate::gse::ValveReceipt,
}
impl ValidatedUmbilicalStatus {
    pub(crate) fn owner(&self) -> Board {
        self.owner
    }
    pub(crate) fn received_ms(&self) -> u64 {
        self.received_ms
    }
}
pub(super) fn validate_umbilical_status(
    state: &AppState,
    pkt: &Packet,
) -> Result<ValidatedUmbilicalStatus, &'static str> {
    let monotonic_at = std::time::Instant::now();
    let simulation_ms = crate::simulation_clock_ms();
    let received_ms = get_current_timestamp_ms();
    // Network time now in the report's own time base: `network_ms - source`
    // is its true age across any network clock step.
    let receipt = crate::gse::ValveReceipt {
        network_ms: crate::network_stamp::receipt_ms_for_packet(
            pkt,
            recording_network_utc_ms().unwrap_or(received_ms as i64),
        ),
        source_epoch: pkt.time_epoch(),
        monotonic_at,
        simulation_ms,
    };
    let (owner, command, on) = owned_umbilical_status(state, pkt)?;
    Ok(ValidatedUmbilicalStatus {
        packet: pkt.clone(),
        owner,
        command,
        on,
        received_ms,
        receipt,
    })
}
#[cfg(test)]
pub(super) fn umbilical_status_is_owned(state: &AppState, pkt: &Packet) -> bool {
    owned_umbilical_status(state, pkt).is_ok()
}
/// Rejections use the existing recording-only envelope and retain their exact
/// packet/arrival decision even if discovery learns the owner before recording.
pub(crate) fn capture_umbilical_status_at_ingress(
    state: &Arc<AppState>,
    pkt: &Packet,
) -> Option<ValidatedUmbilicalStatus> {
    match validate_umbilical_status(state, pkt) {
        Ok(capture) => Some(capture),
        Err(detail) => {
            let sender_id = pkt.sender().to_string();
            if detail == UNOWNED_UMBILICAL_STATUS {
                if let Some(board) = pkt
                    .data_as_u8()
                    .ok()
                    .and_then(|data| data.first().copied())
                    .and_then(umbilical_status_owner)
                {
                    crate::valve_report_health::observe(
                        board,
                        u8::MAX,
                        false,
                        crate::valve_report_health::Refusal::Unowned,
                    );
                }
            }
            // A board's link-hold report shares the type; it is no valve report.
            if !crate::link_hold::observe_packet(state, pkt) {
                report_parse_error(state, &sender_id, &pkt.data_type().as_str(), detail);
            }
            let row = TelemetryRow {
                timestamp_ms: get_current_timestamp_ms() as i64,
                data_type: pkt.data_type().as_str().to_string(),
                sender_id,
                values: Vec::new(),
                over_range: 0,
                over_range_low: 0,
            };
            state.ring_buffer.lock().unwrap().push(
                crate::ring_buffer::ReceivedPacket::AppliedStatus {
                    packet: pkt.clone(),
                    row,
                },
            );
            None
        }
    }
}
/// Apply confirmations before the recording queue can delay them. Source
/// clocks may reset: ordered delivery, not timestamp comparison, governs state.
#[cfg(test)]
pub(crate) fn apply_umbilical_status_at_ingress(
    state: &Arc<AppState>,
    pkt: &Packet,
) -> Option<TelemetryRow> {
    match validate_umbilical_status(state, pkt) {
        Ok(capture) => apply_captured_umbilical_status(state, capture),
        Err(detail) => {
            report_parse_error(state, pkt.sender(), &pkt.data_type().as_str(), detail);
            None
        }
    }
}
/// Applies board output reports in arrival order on a thread of its own.
/// Applying one waits for the GSE owner, which a Launch holds while it is
/// saved; the router worker that receives it must not, or no other board
/// packet (an Abort readback among them) is received and nothing the router
/// retries (an ABORT among them) is sent until the disk answers.
pub(crate) struct UmbilicalReports(
    pub(super) std::sync::mpsc::Sender<(Packet, ValidatedUmbilicalStatus)>,
);
impl UmbilicalReports {
    pub(crate) fn start(state: &Arc<AppState>) -> std::io::Result<Self> {
        let (reports, received) = std::sync::mpsc::channel::<(Packet, ValidatedUmbilicalStatus)>();
        let state = Arc::downgrade(state);
        std::thread::Builder::new()
            .name("board_reports".to_string())
            .spawn(move || {
                for (packet, capture) in received {
                    let Some(state) = state.upgrade() else { return };
                    // Judged by the clocks captured at ingress, not by this wait.
                    if let Some(row) = apply_captured_status_inner(&state, capture) {
                        state.cache_recent_telemetry(row.clone());
                        let _ = state.ws_tx.send(row.clone());
                        state.ring_buffer.lock().unwrap().push(
                            crate::ring_buffer::ReceivedPacket::AppliedStatus { packet, row },
                        );
                    }
                }
            })?;
        Ok(Self(reports))
    }
    /// One valid board output report received by this station.
    pub(crate) fn receive(
        &self,
        state: &AppState,
        packet: &Packet,
        capture: ValidatedUmbilicalStatus,
    ) {
        state.mark_packet_received(capture.received_ms());
        note_umbilical_status_heard(state, &capture);
        let _ = self.0.send((packet.clone(), capture));
    }
}
pub(super) fn note_umbilical_status_heard(state: &AppState, capture: &ValidatedUmbilicalStatus) {
    state.mark_board_seen_at(
        capture.owner.sender_id(),
        capture.received_ms,
        capture.receipt.monotonic_at,
        capture.receipt.simulation_ms,
    );
}
#[cfg(test)]
pub(crate) fn apply_captured_umbilical_status(
    state: &Arc<AppState>,
    capture: ValidatedUmbilicalStatus,
) -> Option<TelemetryRow> {
    note_umbilical_status_heard(state, &capture);
    apply_captured_status_inner(state, capture)
}
pub(super) fn apply_captured_status_inner(
    state: &Arc<AppState>,
    capture: ValidatedUmbilicalStatus,
) -> Option<TelemetryRow> {
    let ValidatedUmbilicalStatus {
        packet: pkt,
        owner,
        command: cmd_id,
        on,
        received_ms,
        receipt,
    } = capture;
    let sender_id = owner.sender_id().to_string();
    {
        if cmd_id == ValveBoardCommands::Sequence as u8 {
            // Only this already validated VB owner can publish sequence activity.
            // Retained launch metadata and unrelated board states do not own it.
            if !state.operator_queue.observe_fill_launch_active(
                on,
                pkt.timestamp() as i64,
                pkt.packet_id(),
                receipt,
            ) {
                return None;
            }
            // Its end ends the lock on valves and igniter by hand.
            crate::launch_lock::report(state, on);
            if on {
                start_launch_clock_from_valve_sequence_status(state);
            }
            return None;
        }
        if let Some((key_cmd_id, key_on)) = umbilical_state_key(cmd_id, on) {
            let fresh_confirmation = state.set_umbilical_valve_state_captured(
                key_cmd_id,
                key_on,
                pkt.timestamp() as i64,
                pkt.packet_id(),
                receipt,
            );
            // Operator-facing freshness only; valve evidence is unchanged.
            crate::valve_report_health::observe(
                owner,
                key_cmd_id,
                fresh_confirmation,
                crate::valve_report_health::classify_refusal(
                    pkt.timestamp() as i64,
                    receipt.network_ms,
                ),
            );
            if fresh_confirmation && key_on && key_cmd_id == ActuatorBoardCommands::IgniterOn as u8
            {
                // The AB reports its igniter output on (operator or sequence).
                crate::igniter_fire_confirm::note_fire(
                    state,
                    crate::igniter_fire_confirm::Evidence::BoardReport,
                );
            }
            if fresh_confirmation && key_on && key_cmd_id == ValveBoardCommands::PilotOpen as u8 {
                // The VB reports PILOT open: ABORT repeats stop for this
                // Launch attempt (abort_after_pilot; reads only).
                crate::abort_after_pilot::note_evidence(
                    state,
                    crate::abort_after_pilot::Evidence::ValvePilotOpen,
                );
            }
            if fresh_confirmation {
                crate::gse::qd_confirmation(
                    state,
                    &sender_id,
                    key_cmd_id,
                    key_on,
                    crate::network_stamp::Stamp::of(&pkt),
                );
                crate::gse::report_safety(state);
                state.reconcile_pending_umbilical_valve_state(
                    key_cmd_id,
                    key_on,
                    crate::state::UMBILICAL_PENDING_VALVE_TIMEOUT,
                );
                if key_cmd_id == ValveBoardCommands::PilotOpen as u8
                    && key_on
                    && crate::gse::pilot_report_can_advance_launch_clock(state)
                {
                    transition_launch_clock_to_t_plus_from_pilot_open(state);
                }
            }
            sequences::refresh_action_policy_now(state);
            state.broadcast_action_policy_snapshot();
            return Some(TelemetryRow {
                timestamp_ms: received_ms as i64,
                data_type: VALVE_STATE_DATA_TYPE.to_string(),
                sender_id,
                values: valve_state_values(state).into_iter().collect(),
                over_range: 0,
                over_range_low: 0,
            });
        }
    }
    report_parse_error(
        state,
        &sender_id,
        &pkt.data_type().as_str(),
        "expected 2-byte umbilical status payload",
    );
    None
}
pub(super) async fn persist_umbilical_status(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: &Packet,
    row: &TelemetryRow,
) {
    let values_json = serde_json::to_string(
        &row.values
            .iter()
            .map(|v| v.map(|n| n as f64))
            .collect::<Vec<_>>(),
    )
    .ok();
    queue_db_write(
        state,
        db_tx,
        db_overflow,
        DbWrite::Telemetry {
            timestamp_ms: row.timestamp_ms,
            source_timestamp_ms: Some(pkt.timestamp() as i64),
            data_type: row.data_type.clone(),
            sender_id: row.sender_id.clone(),
            values_json,
            payload_json: payload_json_from_pkt(pkt),
        },
    )
    .await;
}
// The same fan-out feeds live clients and /api/recent after reconnect.
pub(super) fn publish_received_telemetry_rows(state: &AppState, rows: Vec<TelemetryRow>) {
    for row in rows {
        state.cache_recent_telemetry(row.clone());
        let _ = state.ws_tx.send(row);
    }
}
