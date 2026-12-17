//! The operator's view of the protection: the degraded status row, sensor
//! fault text, the GSE status fields and the acknowledge route.
use super::*;

/// Raise or clear the persistent "protection degraded" status row. Called on
/// every GSE tick, after the monitor has judged the latest readings.
pub(crate) fn publish_degraded(state: &AppState) {
    let reason = {
        let rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.overpressure.lock().degraded_readout(now)
    };
    publish_readout(state, reason);
    crate::alert_condition_runtime::report_presence(state, presence(state));
}

/// Board presence for the condition display (`alert_conditions::presence`):
/// heard since this start, heard now, and needed. Every board is needed outside
/// Startup and Idle; the Valve Board also while a GSE sequence runs or while
/// its last valid reading this run showed a pressurised tank (above
/// `TRUST_ZERO_PSI`, 30 psi).
/// Read only; it decides no protection, refusal or command.
fn presence(state: &AppState) -> crate::alert_conditions::Presence {
    use crate::alert_conditions::{BoardKey, Presence};
    const BOARDS: [BoardKey; 8] = [
        BoardKey::Gs,
        BoardKey::Rf,
        BoardKey::Fc,
        BoardKey::Pb,
        BoardKey::Gb,
        BoardKey::Ab,
        BoardKey::Vb,
        BoardKey::Daq,
    ];
    let mut presence = Presence::default();
    {
        let health = state.network_health.lock().unwrap();
        let now = std::time::Instant::now();
        for board in BOARDS {
            if health.sides(board.sender()).is_some() {
                presence.heard.insert(board);
            }
            if health.connected_for(board.sender(), now).is_some() {
                presence.connected.insert(board);
            }
        }
    }
    let flight = state.local_flight_state_snapshot();
    if !matches!(
        flight,
        crate::types::FlightState::Startup | crate::types::FlightState::Idle
    ) {
        presence.needed.extend(BOARDS);
    }
    let vb_needed = {
        let rt = state.gse.lock().unwrap();
        let sequence = rt.engine.status.phase != Phase::Idle
            || rt.turbocharge.is_some()
            || rt.cold_flow.is_some()
            || rt.fill_trim.is_some();
        let pressurised = rt
            .overpressure
            .lock()
            .last_valid
            .is_some_and(|sample| sample.value > TRUST_ZERO_PSI);
        sequence || pressurised
    };
    if vb_needed {
        presence.needed.insert(BoardKey::Vb);
    }
    presence
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct DegradedReadout {
    pub(super) message: String,
    pub(super) missing_fresh_reading: bool,
}

/// How long a new degraded reason must hold, while the error is already
/// active, before its message (and its outage link) replaces the published one.
pub(crate) const REASON_HOLD_MS: u64 = 5_000;

#[derive(Clone, Debug, Default)]
pub(crate) struct ReasonDebounce {
    published: Option<DegradedReadout>,
    pending: Option<(DegradedReadout, u64)>,
}

impl ReasonDebounce {
    /// The readout to publish now: a first reason at once; a changed reason
    /// only after it held for [`REASON_HOLD_MS`], so a reason flipping with a
    /// flaky link neither rewrites the journal row nor broadcasts each flip.
    fn admit(&mut self, readout: DegradedReadout, active: bool, now: u64) -> DegradedReadout {
        let Some(published) = self.published.clone().filter(|_| active) else {
            self.published = Some(readout.clone());
            self.pending = None;
            return readout;
        };
        if published == readout {
            self.pending = None;
            return readout;
        }
        match &self.pending {
            Some((waiting, since)) if *waiting == readout => {
                if now.saturating_sub(*since) >= REASON_HOLD_MS {
                    self.published = Some(readout.clone());
                    self.pending = None;
                    return readout;
                }
            }
            _ => self.pending = Some((readout, now)),
        }
        published
    }
    fn clear(&mut self) {
        *self = Self::default();
    }
}

fn debounce(
    state: &AppState,
    reason: Option<DegradedReadout>,
    active: bool,
) -> Option<DegradedReadout> {
    let rt = state.gse.lock().unwrap();
    let now = rt.now();
    let mut monitor = rt.overpressure.lock();
    match reason {
        Some(readout) => Some(monitor.reason_debounce.admit(readout, active, now)),
        None => {
            monitor.reason_debounce.clear();
            None
        }
    }
}
#[cfg(test)]
#[path = "status_review_tests.rs"]
mod review_tests;

/// Whether the station hears the Valve Board now (the same link view as the
/// GSE status's `vb_connected`; never heard this session counts as absent).
fn vb_connected(state: &AppState) -> bool {
    state
        .network_health
        .lock()
        .unwrap()
        .connected_for(
            crate::types::Board::ValveBoard.sender_id(),
            std::time::Instant::now(),
        )
        .is_some()
}

fn publish_readout(state: &AppState, reason: Option<DegradedReadout>) {
    use crate::alert_conditions::{BoardKey, ConditionState, Key, ReadoutSource};
    let key = Key::TankOverpressureProtectionDegraded;
    let current = state.alert_conditions.current_state(key);
    let active = current == Some(ConditionState::Active);
    let at_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let restored_message =
        "Tank overpressure protection restored: the tank pressure is trusted again";
    let reason = debounce(state, reason, active);
    match reason {
        Some(readout) => {
            if !active {
                log::warn!("{}", readout.message);
            }
            let source = readout.missing_fresh_reading.then(|| ReadoutSource {
                board: BoardKey::Vb,
                absent: !vb_connected(state),
            });
            crate::alert_condition_runtime::observe_status_readout(
                state,
                key,
                ConditionState::Active,
                readout.message,
                at_ms,
                source,
            );
        }
        None if active => {
            let _ = crate::alert_condition_runtime::observe(
                state,
                key,
                ConditionState::Resolved,
                restored_message.into(),
                at_ms,
            );
        }
        // A row restored from an earlier session (Unknown) with no reading this
        // session: trust earned now clears it; otherwise it stays unconfirmed,
        // linked to the Valve Board outage while the station does not hear the VB.
        None if current == Some(ConditionState::Unknown) => {
            let (trusted, no_reading) = {
                let rt = state.gse.lock().unwrap();
                let monitor = rt.overpressure.lock();
                (
                    monitor.trusted,
                    monitor.last_sample_at.is_none() && monitor.board_sensor.is_none(),
                )
            };
            if trusted {
                let _ = crate::alert_condition_runtime::observe(
                    state,
                    key,
                    ConditionState::Resolved,
                    restored_message.into(),
                    at_ms,
                );
            } else {
                let source = (no_reading && !vb_connected(state)).then_some(ReadoutSource {
                    board: BoardKey::Vb,
                    absent: true,
                });
                crate::alert_condition_runtime::report_readout_source(state, source);
            }
        }
        _ => {}
    }
}
pub(crate) fn sensor_fault_message(fault: &SensorFault) -> String {
    format!(
        "Tank pressure sensor implausible or not connected: valve-board reading jumped {:.0} -> {:.0} psi in {} ms. Overpressure protection ignores readings until they settle; this is not an overpressure.",
        fault.from_psi, fault.to_psi, fault.step_ms
    )
}
/// `vb_connected`: the Valve Board is on the network now. Its stale-sensor
/// report is hidden while it is offline; the board-offline alert covers that.
pub(in crate::gse) fn decorate_status(
    rt: &Runtime,
    vb_connected: bool,
    response: &mut serde_json::Value,
) {
    let monitor = rt.overpressure.lock().clone();
    response["overpressure_latched"] = serde_json::json!(monitor.latched());
    // Whether automatic protection may act on the Valve Board tank PT, and
    // why not: for the operator and the tank-source selection.
    response["ox_tank_pt_trusted"] = serde_json::json!(monitor.trusted);
    response["ox_tank_pt_untrusted_reason"] =
        serde_json::json!(monitor.untrusted_reason().map(UntrustCause::as_str));
    response["overpressure"] =
        monitor
            .latch
            .as_ref()
            .map_or(serde_json::json!({"latched": false}), |l| {
                serde_json::json!({
                    "latched": true,
                    "message": l.message,
                    "peak_psi": l.peak_psi,
                    "threshold_psi": l.threshold_psi,
                    "relief_commanded": l.relief_commanded,
                    "abort": format!("{:?}", l.abort),
                    "at_ms": l.at_ms,
                })
            });
    response["overpressure"]["valve_board"] =
        monitor.board.as_ref().map_or(serde_json::Value::Null, |b| {
            serde_json::json!({
                "stage": b.code.to_string(),
                "psi": b.psi,
                "trip": b.trip,
                "holds_relief": monitor.board_owns(rt.now()),
            })
        });
    response["overpressure"]["sensor"] = sensor_status(&monitor, rt.now(), vb_connected);
}

/// Tank pressure sensor health for the operator: an implausible step on the
/// station's own check, or a Valve Board sensor fault report. Never a trip.
fn sensor_status(monitor: &Monitor, now: u64, vb_connected: bool) -> serde_json::Value {
    let station = monitor.sensor_fault_recent(now);
    let board = monitor
        .board_sensor
        .as_ref()
        .filter(|b| now.saturating_sub(b.at_ms) <= SENSOR_FAULT_SHOW_MS)
        .filter(|b| vb_connected || b.code != 'S');
    let message = match (station, board) {
        (Some(fault), _) => Some(sensor_fault_message(fault)),
        (None, Some(b)) => Some(match b.code {
            'I' => format!(
                "Valve Board: tank pressure sensor implausible or not connected (reading {} psi); not an overpressure.",
                b.psi
            ),
            'F' => format!(
                "Valve Board: tank pressure sensor invalid (raw ADC {}); not an overpressure.",
                b.psi
            ),
            'U' => format!(
                "Valve Board: tank pressure reading {} psi untrusted, not acted on (Nitrogen and Nitrous closed only).",
                b.psi
            ),
            _ => "Valve Board: tank pressure sensor stale; overpressure protection has no reading."
                .to_string(),
        }),
        (None, None) => None,
    };
    serde_json::json!({
        "fault": message.is_some(),
        "implausible": station.is_some() || board.is_some_and(|b| b.code == 'I'),
        "settling": monitor.settling(),
        "trusted": monitor.trusted,
        "message": message,
        "station": station.map(|f| serde_json::json!({
            "from_psi": f.from_psi,
            "to_psi": f.to_psi,
            "step_ms": f.step_ms,
            "at_ms": f.at_ms,
            "count": f.count,
            "first_at_ms": f.first_at_ms,
        })),
        "valve_board": board.map(|b| serde_json::json!({
            "code": b.code.to_string(),
            "value": b.psi,
            "at_ms": b.at_ms,
        })),
    })
}

pub(in crate::gse) async fn acknowledge_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if !principal.allows_command_name("CancelFill") {
        return StatusCode::FORBIDDEN.into_response();
    }
    match acknowledge(&state) {
        Ok(()) => {
            crate::sequences::refresh_action_policy_now(&state);
            Json(serde_json::json!({"acknowledged": true})).into_response()
        }
        Err(error) => (StatusCode::CONFLICT, error).into_response(),
    }
}
