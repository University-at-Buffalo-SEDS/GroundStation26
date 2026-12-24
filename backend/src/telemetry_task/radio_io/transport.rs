//! Retired writes, heartbeat skipping, recovery-control classification and transport activity.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum RefusalStage {
    DuplicateCommand,
    ControlBudget,
    OrdinaryBudget,
    AggregateCeiling,
    LargeFrameReservation,
    ManagedRequestRate,
    TransportBusy,
    Other,
}
pub(super) fn discard_retired_write(
    budget: Option<&TxQueueBudget>,
    activity: Option<&TransportTxActivity>,
    priority: u8,
    payload: &[u8],
) -> bool {
    let retired = budget
        .and_then(|budget| budget.write_lease(payload))
        .is_some_and(|lease| lease.discard_if_retired())
        || crate::abort_retirement::suppress_write(payload)
        // Time sync is never sent late; the next one replaces it.
        || budget.is_some_and(|budget| budget.stale_time_sync(payload));
    if !retired {
        return false;
    }
    if let Some(budget) = budget {
        budget.complete(priority, payload);
    }
    if let Some(activity) = activity {
        activity.complete_frame(payload);
    }
    true
}
/// Longest the station leaves the AV-bay radio without a HEARTBEAT when it
/// skips one that would share a write with other station traffic. FC treats
/// the ground as lost after GND_TIMEOUT = 3000 ms without a GS HEARTBEAT (the
/// only liveness it counts); AB/VB allow 5000 ms but hear the umbilical copy.
/// One heartbeat per second keeps two consecutive radio losses inside FC's
/// window. Skipping happens only on a negotiated compact-bundle link, so the
/// HEARTBEAT is never the write's only content when it is dropped.
pub(crate) const RADIO_HEARTBEAT_MAX_GAP_MS: u64 = 1000;
/// `GS_RADIO_HEARTBEAT_SKIP=0` keeps every station HEARTBEAT on the radio.
pub(super) fn radio_heartbeat_skip_enabled() -> bool {
    std::env::var("GS_RADIO_HEARTBEAT_SKIP").map_or(true, |value| value.trim() != "0")
}
pub(super) fn is_station_heartbeat_frame(payload: &[u8]) -> bool {
    !sedsnet::side_peek::is_side_transport_frame(payload)
        && serialize::peek_frame_info_unchecked(payload)
            .is_ok_and(|info| info.envelope.ty == crate::telemetry_schema::data_type("HEARTBEAT"))
}
/// Indices of station HEARTBEATs to drop from one write: only when the write
/// also carries other station traffic and the last HEARTBEAT on the radio
/// went out less than RADIO_HEARTBEAT_MAX_GAP_MS ago.
pub(super) fn radio_heartbeats_to_drop(
    frames: &[&[u8]],
    since_last_heartbeat_ms: Option<u64>,
) -> Vec<usize> {
    if since_last_heartbeat_ms.is_none_or(|ms| ms >= RADIO_HEARTBEAT_MAX_GAP_MS)
        || frames.iter().all(|f| is_station_heartbeat_frame(f))
    {
        return Vec::new();
    }
    (0..frames.len())
        .filter(|&i| is_station_heartbeat_frame(frames[i]))
        .collect()
}
/// A skipped HEARTBEAT is complete: it is best effort and the next one is due.
pub(super) fn complete_skipped_heartbeat(
    budget: Option<&TxQueueBudget>,
    activity: Option<&TransportTxActivity>,
    priority: u8,
    payload: &[u8],
) {
    if let Some(budget) = budget {
        budget.complete(priority, payload);
    }
    if let Some(activity) = activity {
        activity.complete_frame(payload);
    }
}
pub(super) fn send_owned_write(
    comms: &mut dyn CommsDevice,
    budget: Option<&TxQueueBudget>,
    priority: u8,
    payload: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let lease = budget.and_then(|budget| budget.write_lease(payload));
    comms.send_tracked(&[(priority, payload)], lease.as_slice())
}
/// Side effects that must drain before verified board recovery. Routine
/// samples, board readbacks, ACKs and discovery do not own controller outputs.
pub(crate) const RECOVERY_CONTROL_TYPES: &[&str] = &[
    "ABORT",
    "VALVE_COMMAND",
    "ACTUATOR_COMMAND",
    "FLIGHT_COMMAND",
    "FLIGHT_STATE",
    "BOARD_RECOVERY_REQUEST",
    "AB_FILL_DRIVE_SETTINGS",
    "AV_BAY_UNDERGLOW",
    "FLIGHT_BUZZER",
    "DAQ_LOADCELL_CALIBRATION",
    "DAQ_KG50_CALIBRATION",
    "DAQ_LOG_CLOCK",
    "DAQ_THERMAL_CALIBRATION",
    "DAQ_FILTER_CALIBRATION",
    "DAQ_KG50_INPUT",
    "DAQ_KG1000_INPUT",
    "DAQ_MCP_REFERENCE",
    "DAQ_SD_RETRY",
    "RESERVED_135",
    "RESERVED_136",
];
pub(crate) fn is_recovery_control_frame(payload: &[u8]) -> bool {
    let Ok(info) = serialize::peek_frame_info_unchecked(payload) else {
        return true;
    };
    // Receipts, discovery and time sync are never work owed to the boards a
    // recovery resets (time sync is sent about once a second).
    if info.ack_only()
        || sedsnet::discovery::is_discovery_type(info.envelope.ty)
        || matches!(
            info.envelope.ty,
            sedsnet::config::DataType::ReliableAck
                | sedsnet::config::DataType::ReliablePartialAck
                | sedsnet::config::DataType::ReliablePacketRequest
                | sedsnet::config::DataType::TimeSyncAnnounce
                | sedsnet::config::DataType::TimeSyncRequest
                | sedsnet::config::DataType::TimeSyncResponse
        )
    {
        return false;
    }
    if RECOVERY_CONTROL_TYPES
        .iter()
        .any(|name| info.envelope.ty == crate::telemetry_schema::data_type(name))
    {
        return true;
    }
    static KNOWN: OnceLock<Vec<sedsnet::config::DataType>> = OnceLock::new();
    let known = KNOWN.get_or_init(|| {
        let schema: serde_json::Value =
            serde_json::from_slice(include_bytes!("../../../config/telemetry_config.json"))
                .expect("compiled schema");
        schema["types"]
            .as_array()
            .expect("compiled types")
            .iter()
            .map(|row| crate::telemetry_schema::data_type(row["name"].as_str().expect("type name")))
            .collect()
    });
    !known.contains(&info.envelope.ty)
}
/// One cache per physical side; template identifiers are not global. Only a
/// CRC-valid canonical template can teach an ordinary type; misses stay control.
#[derive(Default)]
pub struct RecoveryFrameClassifier {
    pub(super) templates: Mutex<VecDeque<(u32, bool, sedsnet::config::DataType)>>,
    /// SDT chunk transfers by id: whether the frame they carry is recovery
    /// control. Learned from the first chunk; an unknown transfer is control.
    pub(super) chunk_transfers: Mutex<VecDeque<(u32, bool)>>,
}
impl RecoveryFrameClassifier {
    /// Call once per frame the transport accepted, in callback order: only
    /// accepted templates are ever referenced by later compact frames.
    pub fn classify(&self, bytes: &[u8]) -> bool {
        if !sedsnet::side_peek::is_side_transport_frame(bytes) {
            return is_recovery_control_frame(bytes);
        }
        if sedsnet::side_peek::is_side_transport_chunk(bytes) {
            return self.classify_chunk(bytes);
        }
        let mut templates = self.templates.lock().unwrap();
        if let Some((key, frame)) = sedsnet::side_peek::side_full_frame(bytes) {
            let Ok(info) = serialize::peek_frame_info_unchecked(&frame) else {
                return true;
            };
            let control = is_recovery_control_frame(&frame);
            if let Some(i) = templates.iter().position(|(id, _, _)| *id == key) {
                templates.remove(i);
            }
            if templates.len() >= 256 {
                templates.pop_front();
            }
            templates.push_back((key, control, info.envelope.ty));
            return control;
        }
        if !sedsnet::side_peek::is_side_compact_frame(bytes) {
            return true;
        }
        sedsnet::side_peek::side_template_id(bytes)
            .and_then(|id| {
                templates
                    .iter()
                    .find(|(key, _, _)| *key == id)
                    .map(|(_, control, _)| *control)
            })
            .unwrap_or(true)
    }
    /// A schema or other bulk transfer split into SDT chunks is not recovery
    /// control (it never blocks recovery quiesce); a chunked control frame,
    /// or a chunk of a transfer whose first chunk was not seen, is.
    pub(super) fn classify_chunk(&self, bytes: &[u8]) -> bool {
        let Some(chunk) = sedsnet::side_peek::side_chunk(bytes) else {
            return true;
        };
        let id = u32::from(chunk.transfer);
        let mut transfers = self.chunk_transfers.lock().unwrap();
        if chunk.index != 0 {
            return transfers
                .iter()
                .find(|(known, _)| *known == id)
                .is_none_or(|(_, control)| *control);
        }
        let data = chunk.payload;
        let frame = if sedsnet::side_peek::is_side_full_frame(data) {
            let Some(frame) = sedsnet::side_peek::side_full_frame_prefix(data) else {
                return true;
            };
            frame
        } else {
            data
        };
        let control = is_recovery_control_frame(frame);
        transfers.retain(|(known, _)| *known != id);
        if transfers.len() >= 32 {
            transfers.pop_front();
        }
        transfers.push_back((id, control));
        control
    }
    /// The wire type of a canonical frame or of an SDT frame whose template
    /// this side already accepted. Read-only: a refused frame teaches nothing.
    pub(super) fn peek_type(&self, bytes: &[u8]) -> Option<sedsnet::config::DataType> {
        if !sedsnet::side_peek::is_side_transport_frame(bytes) {
            return serialize::peek_frame_info(bytes)
                .ok()
                .map(|info| info.envelope.ty);
        }
        if let Some((_, frame)) = sedsnet::side_peek::side_full_frame(bytes) {
            return serialize::peek_frame_info(&frame)
                .ok()
                .map(|info| info.envelope.ty);
        }
        if !sedsnet::side_peek::is_side_compact_frame(bytes) {
            return None;
        }
        let id = sedsnet::side_peek::side_template_id(bytes)?;
        self.templates
            .lock()
            .unwrap()
            .iter()
            .find(|(key, _, _)| *key == id)
            .map(|(_, _, ty)| *ty)
    }
}
/// Owners one side holds before `try_enqueue_owned` refuses a frame that is
/// not safing (`is_safing_frame`) with `side owner tracking busy`.
///
/// Safing frames have no second ceiling past this limit; their number
/// relies on upstream bounds. Safing commands queued while the umbilical is
/// away are dropped (`away_drops`). ABORT and FLIGHT_STATE=15 are kept: the
/// SDK's retries for an absent side stop once its discovery route lapses
/// (30 s TTL), but each new send still adds about one owner while the side
/// is away. `manual_abort_resend` sends one copy at a time, only after the
/// last ran out of retries (4.8 s), and only while an AV-bay board does not
/// read Aborted: at most about 12 a minute each, hours from this limit
/// (`owner_limit_tests`). `complete_frame` searches the list linearly under
/// its lock, so the list must stay short.
pub(crate) const OWNER_LIMIT: usize = 4096;
/// ABORT, the Abort's FLIGHT_STATE=15 and the safing directions of
/// `gse::abort_safe_control` (Pilot close, Vent open, Dump open, Igniter off,
/// Nitrogen close, Nitrous close, the AB overpressure Abort), manual or
/// automatic: never refused by the owner limit. Read from a canonical frame
/// or an SDT full frame. ABORT is known by its header alone (its payload is
/// not decoded, nor its CRC checked); FLIGHT_STATE and the commands need a
/// decodable payload. Compact and chunked SDT frames are never safing: the
/// SDK sends reliable types (ABORT, VALVE_COMMAND, ACTUATOR_COMMAND) and
/// managed-variable writes (FLIGHT_STATE) canonical, so only best-effort
/// traffic travels that way, and they are refused at the limit like every
/// other frame, launch-class commands included.
pub(super) fn is_safing_frame(bytes: &[u8]) -> bool {
    let full;
    let frame = if !sedsnet::side_peek::is_side_transport_frame(bytes) {
        bytes
    } else if let Some((_, canonical)) = sedsnet::side_peek::side_full_frame(bytes) {
        full = canonical;
        &full
    } else {
        return false;
    };
    let Ok(info) = serialize::peek_frame_info_unchecked(frame) else {
        return false;
    };
    let ty = info.envelope.ty;
    if ty == crate::telemetry_schema::data_type("ABORT") {
        return true;
    }
    let Ok(packet) = serialize::unpack_packet(frame) else {
        return false;
    };
    let body = packet.payload();
    (ty == crate::telemetry_schema::data_type("FLIGHT_STATE") && body == [15])
        || crate::gse::abort_safe_control(ty, body)
}
/// Ownership lasts through queue pop and an entire partial/failed physical
/// write. Classification is an immutable canonical header; opaque frames stay
/// conservative, never inferred to be telemetry from their scheduling priority.
#[derive(Default)]
pub struct TransportTxActivity {
    pub(super) pending: AtomicUsize,
    pub(super) pending_control: AtomicUsize,
    pub(super) owners: Mutex<Vec<(usize, usize, bool)>>,
}
impl TransportTxActivity {
    #[cfg(test)]
    pub fn try_enqueue(
        &self,
        send: impl FnOnce() -> sedsnet::TelemetryResult<()>,
    ) -> sedsnet::TelemetryResult<()> {
        self.try_enqueue_classified(true, send)
    }
    pub fn try_enqueue_classified(
        &self,
        control: bool,
        send: impl FnOnce() -> sedsnet::TelemetryResult<()>,
    ) -> sedsnet::TelemetryResult<()> {
        if control {
            self.pending_control
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
                .map_err(|_| sedsnet::TelemetryError::Io("side control tx busy"))?;
        }
        if self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .is_err()
        {
            if control {
                self.pending_control.fetch_sub(1, Ordering::AcqRel);
            }
            return Err(sedsnet::TelemetryError::Io("side tx busy"));
        }
        if let Err(error) = send() {
            self.complete_classified(control);
            return Err(error);
        }
        Ok(())
    }
    pub fn try_enqueue_owned(
        &self,
        control: bool,
        payload: Vec<u8>,
        send: impl FnOnce(Vec<u8>) -> sedsnet::TelemetryResult<()>,
    ) -> sedsnet::TelemetryResult<()> {
        let mut owners = self.owners.lock().unwrap();
        // The class is read only at the limit: ABORT and safing commands
        // are never refused by it (rows 391, 426).
        if owners.len() >= OWNER_LIMIT && !is_safing_frame(&payload) {
            return Err(sedsnet::TelemetryError::Io("side owner tracking busy"));
        }
        let identity = (payload.as_ptr() as usize, payload.len(), control);
        self.try_enqueue_classified(control, || {
            owners.push(identity);
            let result = send(payload);
            if result.is_err() {
                owners.pop();
            }
            result
        })
    }
    #[cfg(test)]
    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }
    pub fn has_pending_control(&self) -> bool {
        self.pending_control.load(Ordering::Acquire) != 0
    }
    pub(super) fn complete_classified(&self, control: bool) {
        if control {
            let old = self.pending_control.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(old != 0, "unowned controller completion");
        }
        let old = self.pending.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(old != 0, "unowned software completion");
    }
    pub(crate) fn complete_frame(&self, payload: &[u8]) {
        let mut owners = self.owners.lock().unwrap();
        let control = owners
            .iter()
            .position(|(ptr, len, _)| *ptr == payload.as_ptr() as usize && *len == payload.len())
            .map(|index| owners.swap_remove(index).2)
            .unwrap_or(true);
        self.complete_classified(control);
    }
    #[cfg(test)]
    pub(super) fn complete(&self) {
        self.complete_classified(true);
    }
}
pub struct CommsWorkerHandle {
    pub transport_activity: Option<Arc<TransportTxActivity>>,
    pub name: &'static str,
    /// Used by the generic worker; legacy/dedicated workers leave this None.
    pub tx_budget: Option<Arc<TxQueueBudget>>,
    pub comms: Arc<Mutex<Box<dyn CommsDevice>>>,
    pub tx_comms: Option<Arc<Mutex<Box<dyn CommsDevice>>>>,
    pub side_id: RouterSideId,
    pub tx_rx: mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
    pub legacy_single_worker: bool,
    pub prioritize_rx: bool,
    pub dedicated_radio_io: bool,
}
pub(super) const COMMS_TX_BURST: usize = 1;
pub(super) const COMMS_TX_GAP_MS: u64 = 10;
pub(super) const GENERAL_COMMS_TX_BURST: usize = 16;
pub(super) const COMMS_IDLE_SLEEP_MS: u64 = 1;
