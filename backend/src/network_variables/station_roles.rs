//! Role initialization, station takeover outputs and inbound flight states.

use super::*;

/// Production bootstrap respects restored durable recovery closure. Register
/// services without synthesizing any cache/default write while CLOSED. An
/// ordinary open bootstrap owns the same actual producer lease through IO/SDK.
pub fn initialize_for_state(state: &crate::state::AppState, router: &Router) -> Result<()> {
    // The retained FLIGHT_STATE and recovery/manual-Stop marks keep their
    // epochs: never let the network epoch fall below them, even after a
    // whole-stack power cycle.
    let retained_epoch = store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values
        .flight_state_epoch;
    router.raise_network_time_epoch(
        retained_epoch.max(state.launch_history.lock().unwrap().retained_epoch()),
    );
    let claim = crate::gse::capture_operator_origin(state)
        .and_then(|generation| crate::gse::claim_operator_dispatch(state, generation));
    if claim.is_some() {
        initialize(router)
    } else {
        initialize_for_role_seed(router, crate::rrls::is_rrls(), false)
    }
}
pub(super) fn initialize_for_role(router: &Router, observer: bool) -> Result<()> {
    initialize_for_role_seed(router, observer, true)
}
/// The managed variables a primary station owns (READ_WRITE) and answers
/// requests for itself. Every other node holds read-only replicas.
pub(super) const STATION_VARIABLES: [&str; 11] = [
    UNDERGLOW_TYPE,
    FLIGHT_BUZZER_TYPE,
    FLIGHT_STATE_TYPE,
    DAQ_CALIBRATION_TYPE,
    DAQ_KG50_CALIBRATION_TYPE,
    "DAQ_LOG_CLOCK",
    "DAQ_THERMAL_CALIBRATION",
    "DAQ_FILTER_CALIBRATION",
    "DAQ_KG50_INPUT",
    "DAQ_KG1000_INPUT",
    DAQ_MCP_REFERENCE_TYPE,
];
/// Whether this station owns and serves `ty`, so a request for it needs no
/// other node (an RRLS is a read-only observer and serves nothing).
pub(crate) fn station_serves(ty: sedsnet::config::DataType) -> bool {
    !crate::rrls::is_rrls()
        && STATION_VARIABLES
            .iter()
            .any(|name| crate::telemetry_schema::data_type(name) == ty)
}
/// RRLS takeover: the cosmetic outputs (underglow, buzzer) become writable
/// while it owns the AV bay and read-only again when it hands back.
/// FLIGHT_STATE stays read-only: a writable variable answers the boards'
/// requests from the station's cache, and an RRLS serving a cached
/// FLIGHT_STATE (the flight computer's own report, or its own earlier Abort)
/// is how a stale value could come back after an Abort or a Reset. Its
/// operator's Abort write is sent read-only (`publish_flight_state`).
pub(crate) fn set_takeover_outputs_writable(router: &Router, writable: bool) -> Result<()> {
    for output in NetworkOutput::ALL {
        router.enable_network_variable(
            crate::telemetry_schema::data_type(output.data_type()),
            if writable {
                NetworkVariablePermissions::READ_WRITE
            } else {
                NetworkVariablePermissions::READ_ONLY
            },
        )?;
    }
    Ok(())
}
/// Stations this router forgot (an RRLS in takeover forgets the primary),
/// as SEDSnet end-to-end owner hashes. An ABORT is never completed by the
/// forgetting, so one every AV-bay board acknowledged can stay owed to the
/// forgotten station until its retries run out: that owner is no board and
/// is not reported as an unnamed one.
pub(super) static FORGOTTEN_STATIONS: std::sync::Mutex<Vec<u64>> =
    std::sync::Mutex::new(Vec::new());
pub(super) fn station_owner_hash(name: &str) -> u64 {
    sedsnet::packet::hash_bytes_u64(0x517C_C1B7_2722_0A95, name.as_bytes())
}
/// `owner` is a station this router has forgotten (see FORGOTTEN_STATIONS).
pub(crate) fn is_forgotten_station(owner: u64) -> bool {
    FORGOTTEN_STATIONS.lock().unwrap().contains(&owner)
}
/// An RRLS's takeover changed. Starting one, it has decided the primary is
/// out of range: the primary is forgotten as a destination now, so a write
/// completes once the AV bay acknowledges it instead of waiting out its
/// retries on a station that cannot answer (it stayed listed for the 30 s
/// discovery route lifetime after the cut). It returns with its next
/// discovery announcement.
pub(crate) fn takeover_changed(router: &Router, takeover: bool) -> Result<()> {
    set_takeover_outputs_writable(router, takeover)?;
    if !takeover {
        // Handing back: leave as a station now (sent in the hand-back grace,
        // rrls::HANDBACK_GRACE_MS), so the AV bay stops addressing a
        // listening RRLS that no longer acknowledges anything.
        router.announce_leave()?;
    }
    if !takeover {
        FORGOTTEN_STATIONS.lock().unwrap().clear();
    }
    if takeover {
        FORGOTTEN_STATIONS
            .lock()
            .unwrap()
            .push(station_owner_hash(Board::GroundStation.sender_id()));
        let retired = router.forget_peer(Board::GroundStation.sender_id())?;
        log::info!(
            "RRLS takeover: the primary is no longer a destination ({retired} pending frame(s) released)"
        );
    }
    Ok(())
}
/// Received FLIGHT_STATE values to save, in order of receipt, on a thread of
/// their own.
pub(super) static INBOUND_FLIGHT_STATES: std::sync::LazyLock<InboundFlightStates> =
    std::sync::LazyLock::new(InboundFlightStates::start);
pub(super) struct InboundFlightStates(
    pub(super) std::sync::mpsc::Sender<(Packet, NetworkFlightState)>,
);
impl InboundFlightStates {
    pub(super) fn start() -> Self {
        let (received, saves) = std::sync::mpsc::channel::<(Packet, NetworkFlightState)>();
        let saver = std::thread::Builder::new()
            .name("flight_state_save".into())
            .spawn(move || {
                for (packet, state) in saves {
                    if let Err(err) = save_inbound_flight_state(&packet, state) {
                        log::warn!(
                            "failed to persist inbound flight-state network variable: {err}"
                        );
                    }
                }
            });
        if let Err(err) = saver {
            log::error!("inbound flight states are not saved: {err}");
        }
        Self(received)
    }
    pub(super) fn send(&self, received: (Packet, NetworkFlightState)) {
        let _ = self.0.send(received);
    }
}
pub(super) fn save_inbound_flight_state(
    packet: &Packet,
    received: NetworkFlightState,
) -> Result<()> {
    let state = received as u8;
    let mut guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    if crate::types::canonical_sender_id(packet.sender()) == "FC"
        && (state == 15
            || guard.values.flight_state == 15
            || (matches!(guard.values.flight_state, 7..=14 | 16) && state <= 6))
    {
        return Ok(());
    }
    // The store keeps the GS-internal phase: Fill received while the
    // store already holds a fill sub-phase is the same network value.
    let state = if network_phase(guard.values.flight_state).ok() == Some(received) {
        guard.values.flight_state
    } else {
        received.local() as u8
    };
    let mut next = guard.values;
    if next.flight_state != state || next.flight_state_stamp == 0 {
        next.flight_state_stamp = packet.timestamp();
        next.flight_state_epoch = packet.time_epoch();
    }
    next.flight_state = state;
    guard.commit_flight_state(next)
}
pub(super) fn initialize_for_role_seed(router: &Router, observer: bool, seed: bool) -> Result<()> {
    for data_type in STATION_VARIABLES {
        router.enable_network_variable(
            crate::telemetry_schema::data_type(data_type),
            if observer {
                NetworkVariablePermissions::READ_ONLY
            } else {
                NetworkVariablePermissions::READ_WRITE
            },
        )?;
    }
    // Inbound values of the cosmetic variables, from any sender, are their
    // network readback. The router only calls this for inbound updates.
    for output in NetworkOutput::ALL {
        router.on_network_variable_update(
            crate::telemetry_schema::data_type(output.data_type()),
            move |packet| {
                record_network_value(output, packet);
                Ok(())
            },
        )?;
    }
    router.on_network_variable_update(
        crate::telemetry_schema::data_type(FLIGHT_STATE_TYPE),
        move |packet| {
            // A per-board state report is not a write of the host's aggregate
            // desired state. SDK cache refreshes retain its original provenance;
            // only the authority's source can reach our durable GS seed.
            if !matches!(
                crate::types::canonical_sender_id(packet.sender()),
                "GS" | "FC"
            ) {
                return Ok(());
            }
            let wire =
                packet
                    .payload()
                    .first()
                    .copied()
                    .ok_or(sedsnet::TelemetryError::HandlerError(
                        "empty flight-state network variable",
                    ))?;
            // Set (a) only; a retired value from old firmware maps to its
            // nearest network value and is logged once.
            let Some(received) =
                crate::types::network_flight_state_from_wire(wire, packet.sender())
            else {
                return Err(sedsnet::TelemetryError::HandlerError(
                    "out-of-range flight-state network variable",
                ));
            };
            let state = received as u8;
            if !observer && crate::types::canonical_sender_id(packet.sender()) == "GS" {
                // Explicit local publishers own their local/durable transition.
                // A reflected original packet is telemetry, never fresh intent.
                return Ok(());
            }
            if crate::types::canonical_sender_id(packet.sender()) == "FC" && state == 15 {
                return Ok(());
            }
            // Saving waits for a disk, and this callback runs on the router
            // worker: nothing is received or retried until it returns. The
            // primary, whose Launch saves hold this store, saves the flight
            // computer's reports on a thread of their own.
            if !observer {
                INBOUND_FLIGHT_STATES.send((packet.clone(), received));
                return Ok(());
            }
            save_inbound_flight_state(packet, received).map_err(|err| {
                log::warn!("failed to persist inbound flight-state network variable: {err}");
                sedsnet::TelemetryError::HandlerError(
                    "persist inbound flight-state network variable",
                )
            })
        },
    )?;
    // RRLS receives the primary's values. Seeding its local disk defaults as
    // GS-owned packets creates competing managed-variable refresh traffic,
    // even though the recovery transport ultimately discards those packets.
    if observer || !seed {
        return Ok(());
    }
    {
        let mut guard = store()
            .lock()
            .expect("network-variable store lock poisoned");
        if guard.values.daq_log_clock_stamp == 0 {
            let pair = guard.values.daq_log_clock;
            commit_daq_clock_pair(&mut guard, pair, get_current_timestamp_ms())?;
        } else if !guard.path.exists() {
            persist(&guard.path, guard.values)?;
            guard.durable = true;
        }
    }
    // Seeded with the stamp the station's writes carry, so a board that is
    // given the seed and then a write orders them the same way.
    for output in NetworkOutput::ALL {
        router.seed_managed_variable(network_output_packet(router, output, output.requested())?)?;
    }
    // Retained Launch is history, never a fresh launch intent on restart.
    // Unknown board proofs and partial admission must not execute it again.
    if let Some(packet) = retained_non_launch_packet()? {
        router.seed_managed_variable(packet)?;
    }
    let selected = crate::loadcell::load_or_default();
    crate::board_config_sync::note_daq_reference(selected.mcp_vref_v);
    router.seed_managed_variable(mcp_reference_packet(&selected)?)?;
    router.seed_managed_variable(kg50_input_packet(&selected)?)?;
    router.seed_managed_variable(kg1000_input_packet(&selected)?)?;
    let calibration = crate::loadcell::daq_board_calibration(&selected);
    if let Ok(identity) = daq_calibration_identity(&selected) {
        crate::board_config_sync::note_daq_published(router, identity);
    }
    router.seed_managed_variable(calibration_packet(&calibration)?)?;
    router.seed_managed_variable(kg50_calibration_packet(&calibration)?)?;
    router.seed_managed_variable(cached_daq_log_clock_packet()?)?;
    router.seed_managed_variable(thermal_packet(&calibration)?)?;
    router.seed_managed_variable(filter_packet(&calibration)?)?;
    Ok(())
}
pub fn publish_bootstrap_for_state(
    state: &crate::state::AppState,
    router: &Router,
) -> Result<bool> {
    let Some(generation) = crate::gse::capture_operator_origin(state) else {
        return Ok(false);
    };
    let Some(_claim) = crate::gse::claim_operator_dispatch(state, generation) else {
        return Ok(false);
    };
    publish_current(router)?;
    Ok(true)
}
pub fn publish_current(router: &Router) -> Result<()> {
    let request = crate::qualification_requests::Request::begin("publish_current");
    publish_network_output(&request, router, NetworkOutput::Underglow, true, 0)?;
    publish_network_output(&request, router, NetworkOutput::FlightBuzzer, true, 0)?;
    if let Some(packet) = retained_non_launch_packet()? {
        request.submit(router, packet)?;
    }
    set_daq_calibration(router, &crate::loadcell::load_or_default())?;
    request.submit(router, cached_daq_log_clock_packet()?)?;
    Ok(())
}
