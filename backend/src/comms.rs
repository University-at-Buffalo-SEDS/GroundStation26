#[path = "i2c_packet.rs"]
#[allow(dead_code)]
mod i2c_packet;
pub(crate) mod ingress_hold;
#[path = "comms/link_quality.rs"]
pub(crate) mod link_quality;
#[path = "picofi_tcp.rs"]
mod picofi_tcp;
#[cfg(test)]
pub(crate) use picofi_tcp::PicoFiTcp;
pub(crate) use picofi_tcp::ota_port::{
    Failed as PicoFiFailed, NO_LINK as PICOFI_NO_LINK, OtaPort as PicoFiOtaPort,
    PortError as PicoFiPortError, current as picofi_ota_port,
};
#[path = "comms/radio_link_stats.rs"]
pub(crate) mod radio_link_stats;
#[cfg(test)]
#[path = "comms/retry_tracker_tests.rs"]
pub(crate) mod retry_tracker_tests;
#[path = "comms/rfd_capacity.rs"]
pub(crate) mod rfd_capacity;
#[path = "comms/rfd_modem.rs"]
pub(crate) mod rfd_modem;
#[path = "comms/rfd_profile.rs"]
pub(crate) mod rfd_profile;
#[cfg(any(target_os = "linux", test))]
#[path = "comms/virtual_uart.rs"]
pub(crate) mod virtual_uart;

mod air_turn;
mod dummy;
mod fd_io;
mod i2c;
pub(crate) mod link_frame_v2;
pub(crate) mod mac_policy;
pub(crate) mod radio_fec;
mod raw_uart_frame;
pub(crate) mod slot_grid;
mod spi_can;
mod uart;
mod uart_device;
mod uart_recovery;
mod uart_send;
pub(crate) use air_turn::*;
pub use dummy::*;
use fd_io::*;
pub use i2c::*;
pub(crate) use raw_uart_frame::*;
pub use spi_can::*;
pub use uart::*;
#[cfg(target_os = "linux")]
type MailboxReceiveResult = Result<Option<(u8, Vec<u8>)>, Box<dyn std::error::Error + Send + Sync>>;
use crate::comms_config::{
    CanLinkConfig, CommsLinkConfig, I2cLinkConfig, SerialLinkConfig, SerialProtocol, SpiLinkConfig,
};
use crate::dummy_packets::get_dummy_packet;
use anyhow::Context;
use sedsnet::{
    TelemetryError, TelemetryResult,
    packet::Packet,
    router::{Router, RouterSideId},
    wire_format as serialize,
};
use serialport::SerialPort;
use std::collections::VecDeque;
use std::error::Error;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::File;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::mem::size_of;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::time::SystemTime;
use std::time::{Duration, Instant};

pub const ROCKET_COMMS_PORT: &str = "/dev/ttyAMA0";
pub const COMMS_BAUD_RATE: usize = 57_600;
pub const MAX_PACKET_SIZE: usize = 256;
const STREAM_PACKET_MAX_SIZE: usize = 4_096;
const RAW_UART_FRAME_SYNC_0: u8 = 0xA5;
const RAW_UART_FRAME_SYNC_1: u8 = 0x5A;
const RAW_UART_COMMAND_SYNC_0: u8 = 0xA6;
const RAW_UART_COMMAND_SYNC_1: u8 = 0x5B;
const RAW_UART_ASCII_SYNC_0: u8 = 0xA7;
const RAW_UART_ASCII_SYNC_1: u8 = 0x7A;
const RAW_UART_FRAME_HEADER_SIZE: usize = 4;
const UART_READ_CHUNK_BYTES: usize = 512;
// A read can finish a maximum-sized payload and also start the next frame.
// Keep the framing header and one read of headroom before applying the cap.
const RAW_UART_MAX_FRAME_BYTES: usize =
    STREAM_PACKET_MAX_SIZE + RAW_UART_FRAME_HEADER_SIZE + UART_READ_CHUNK_BYTES;
const RAW_UART_DEBUG_PREVIEW_BYTES: usize = 48;
// Recovery never hashes more than four bounded receive buffers per call.
const RAW_UART_RECOVERY_CRC_BUDGET_BYTES: usize = RAW_UART_MAX_FRAME_BYTES * 4;
const RADIO_SCHED_MAGIC_0: u8 = 0x52;
const RADIO_SCHED_MAGIC_1: u8 = 0x53;
const RADIO_SCHED_VERSION: u8 = 1;
const RADIO_SCHED_FLAG_HAS_MORE: u8 = 0x01;
const RADIO_SCHED_FLAG_YIELD: u8 = 0x02;
const UART_STARTUP_TIMEOUT: Duration = Duration::from_millis(500);
const UART_NORMAL_TIMEOUT: Duration = Duration::from_millis(50);
#[cfg(target_os = "linux")]
const UART_TX_POLL_TIMEOUT: Duration = Duration::from_millis(10);
/// After part of a frame was accepted, how long the writer keeps waiting for
/// the UART to drain (plus the rest of the frame's wire time at 100 us/byte).
#[cfg(target_os = "linux")]
const UART_PARTIAL_WRITE_RESUME: Duration = Duration::from_millis(500);
#[cfg(target_os = "linux")]
const I2C_SLOT_SIZE: usize = 32;
#[cfg(target_os = "linux")]
const I2C_SLOT_HEADER_SIZE: usize = 18;
#[cfg(target_os = "linux")]
const I2C_SLOT_PAYLOAD_SIZE: usize = I2C_SLOT_SIZE - I2C_SLOT_HEADER_SIZE;
#[cfg(target_os = "linux")]
const I2C_SLOT_MAGIC_0: u8 = 0x49;
#[cfg(target_os = "linux")]
const I2C_SLOT_MAGIC_1: u8 = 0x32;
#[cfg(target_os = "linux")]
const I2C_SLOT_VERSION: u8 = 1;
#[cfg(target_os = "linux")]
const I2C_KIND_IDLE: u8 = 0;
#[cfg(target_os = "linux")]
const I2C_KIND_DATA: u8 = 1;
#[cfg(target_os = "linux")]
const I2C_FLAG_START: u8 = 0x01;
#[cfg(target_os = "linux")]
const I2C_FLAG_END: u8 = 0x02;
#[cfg(target_os = "linux")]
// This is an inactivity timeout, not a limit on the total transfer duration.
// A maximum-size SEDSNet topology uses hundreds of 14-byte Pico-Fi slots and
// can legitimately take much longer than 50 ms to cross Linux I2C.  Expiring
// from the first slot silently discarded discovery while small telemetry kept
// working, leaving only chatty boards visible at GroundStation.
const I2C_PARTIAL_PACKET_TIMEOUT: Duration = Duration::from_millis(250);

const DUMMY_ROCKET_TIMESYNC_SOURCES: &[&str] = &["RF", "FC", "PB"];
const DUMMY_UMBILICAL_TIMESYNC_SOURCES: &[&str] = &["GB", "VB", "AB", "DAQ"];

// ======================================================================
//  Comms Device Trait
// ======================================================================
/// A trusted command/receipt queue selection can request an immediate packet
/// boundary. Header presence alone is insufficient: unsequenced SDK headers
/// also occur on best-effort traffic. Stateful SDT stays opaque and ordered.
/// Radio priority the station's HEARTBEAT carries when it travels as SDT
/// (set by the radio budget): it may borrow airtime like a receipt, so the FC
/// (GND_TIMEOUT 3 s) never waits for an ordinary turn.
pub(crate) const RADIO_LIVENESS_PRIORITY: u8 = 251;
/// The same for SDT time sync, which goes after receipts.
pub(crate) const RADIO_TIME_SYNC_PRIORITY: u8 = 250;
fn radio_liveness_frame(priority: u8, payload: &[u8]) -> bool {
    // With compact bundles the SDK hands over canonical frames instead of SDT.
    matches!(priority, RADIO_LIVENESS_PRIORITY | RADIO_TIME_SYNC_PRIORITY)
        && (sedsnet::side_peek::is_side_transport_frame(payload)
            || sedsnet::wire_bundle::frame_bundleable(payload))
}

/// Largest compact bundle the station writes at once (SDK bytes before the RR
/// envelope and UART header). A collision truncates the received packet and a
/// bundle has one CRC, so it is lost whole: keep bundles about the size of the
/// largest single frames (RF uses the same 160 B).
pub(crate) const RADIO_BUNDLE_MAX_BYTES: usize = 160;
/// At most this many SDK frames share one compact bundle.
pub(crate) const RADIO_BUNDLE_MAX_FRAMES: usize = 12;

/// The pacing class a frame shares with every other record of one compact
/// bundle: (closes the packet batch, is an end-to-end receipt). `None` keeps
/// the frame out of bundles: ABORT and its FLIGHT_STATE write, operator
/// commands (their own batch), side-wrapped (SDT) and sealed frames.
pub(crate) fn radio_bundle_class(priority: u8, payload: &[u8]) -> Option<(bool, bool)> {
    if !sedsnet::wire_bundle::frame_bundleable(payload)
        || is_abort_frame(payload)
        || is_abort_flight_state(payload)
        || is_radio_batch_command(priority, payload)
    {
        return None;
    }
    Some((
        closes_radio_packet_batch(priority, payload),
        radio_batch_control_contract(priority, payload).is_some_and(|(_, receipt)| receipt),
    ))
}

/// The SDK frames one write completes on air: the frame itself, or every
/// record of the compact bundle that carried it (they all end together).
fn sdk_wire_frames(frame: &[u8], sdk_wire: &[u8]) -> Vec<Vec<u8>> {
    if sedsnet::wire_bundle::is_bundle(sdk_wire)
        && let Ok(records) = sedsnet::wire_bundle::unpack_bundle_frames(sdk_wire)
    {
        return records;
    }
    vec![frame.to_vec()]
}

/// Transmit-complete stamps for one SDK write (see `sdk_wire_frames`).
fn note_sdk_wire_written(
    side: Option<sedsnet::router::RouterSideId>,
    frame: &[u8],
    sdk_wire: &[u8],
    stop_us: Option<u64>,
    baud: u32,
) {
    for record in sdk_wire_frames(frame, sdk_wire) {
        crate::telemetry_task::note_frame_written(side, &record, stop_us, 0, baud);
    }
}

/// A read-only board status query: BOARD_RECOVERY_REQUEST with version 1
/// and operation 0 (board_recovery::board_query; RECOVER, RESYNC and
/// RESET_ANY carry operations 1-3). It is admitted as an ordinary frame, not
/// at control capacity: in the full-bay network stage background queries to
/// the AV bay waited 7-8 s for the control loans (bucket_wait_ms 7302/8502),
/// and the ordered query stream held every other board's query behind them.
/// A sealed or unreadable frame is not one (it keeps the control path).
pub(crate) fn is_readonly_board_query(payload: &[u8]) -> bool {
    serialize::peek_frame_info_unchecked(payload).is_ok_and(|info| {
        info.envelope.ty == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
    }) && serialize::unpack_packet(payload).is_ok_and(|packet| {
        let body = packet.payload();
        body.len() == 32 && body[0] == 1 && body[1] == 0
    })
}

pub(crate) fn closes_radio_packet_batch(priority: u8, payload: &[u8]) -> bool {
    if priority < 200
        || sedsnet::side_peek::is_side_transport_frame(payload)
        || is_readonly_board_query(payload)
    {
        return false;
    }
    let Ok(info) = serialize::peek_frame_info(payload) else {
        return false;
    };
    let ty = info.envelope.ty;
    if sedsnet::discovery::is_discovery_type(ty) {
        return false;
    }
    matches!(
        ty,
        sedsnet::config::DataType::ReliableAck
            | sedsnet::config::DataType::ReliablePartialAck
            | sedsnet::config::DataType::ReliablePacketRequest
    ) || (sedsnet::is_reliable_type(ty) && sedsnet::message_priority(ty) >= 16)
}

/// Only completed SDK ordinary data is eligible to certify one physical owner.
/// Host protocol frames use their separate retained Mesh classification.
fn is_completed_sdk_ordinary_owner(priority: u8, payload: &[u8]) -> bool {
    if priority >= 254 || closes_radio_packet_batch(priority, payload) {
        return false;
    }
    if sedsnet::side_peek::is_side_transport_frame(payload) {
        return payload.len() >= 8
            && crc32fast::hash(&payload[..payload.len() - 4])
                == u32::from_le_bytes(payload[payload.len() - 4..].try_into().unwrap());
    }
    serialize::peek_frame_info(payload).is_ok()
}

/// A separate bounded promotion is reserved for actual canonical receipts.
/// Mesh priority may be capped at254; validate the wire type and payload rather
/// than inferring a receipt from that scheduling band or an outer wrapper.
#[cfg(test)]
pub(crate) fn is_radio_packet_receipt(priority: u8, payload: &[u8]) -> bool {
    radio_packet_receipt_contract(priority, payload).is_some()
}
#[cfg(test)]
pub(crate) fn radio_packet_receipt_contract(priority: u8, payload: &[u8]) -> Option<u64> {
    radio_packet_boundary_contract(priority, payload)
        .and_then(|(id, receipt)| receipt.then_some(id))
}
pub(crate) fn radio_packet_boundary_contract(priority: u8, payload: &[u8]) -> Option<(u64, bool)> {
    if !closes_radio_packet_batch(priority, payload) {
        return None;
    }
    let packet = serialize::unpack_packet(payload).ok()?;
    if packet.data_type() == sedsnet::config::DataType::ReliableAck {
        Some((u64::from_le_bytes(packet.payload().try_into().ok()?), true))
    } else {
        Some((packet.packet_id(), false))
    }
}

/// Two or more SDK frames of one bundle class, as `bundle_followers` selects.
/// A lone frame also leaves as a one-record bundle when that is smaller: the
/// record names its source and ACK targets by 1-byte node index (a
/// ReliableAck shrinks from about 59 to about 30 SDK bytes). Only canonical
/// frames qualify, and the router hands those only to a compact-bundle side.
pub(crate) fn single_radio_bundle_smaller(priority: u8, payload: &[u8]) -> bool {
    radio_bundle_class(priority, payload).is_some()
        && sedsnet::wire_bundle::pack_bundle(&[payload])
            .is_ok_and(|bundle| bundle.len() < payload.len())
}

pub(crate) fn is_radio_bundle(frames: &[(u8, &[u8])]) -> bool {
    if frames.len() == 1 {
        return single_radio_bundle_smaller(frames[0].0, frames[0].1);
    }
    frames.len() > 1
        && frames.len() <= RADIO_BUNDLE_MAX_FRAMES
        && radio_bundle_class(frames[0].0, frames[0].1).is_some_and(|class| {
            frames[1..]
                .iter()
                .all(|(priority, payload)| radio_bundle_class(*priority, payload) == Some(class))
        })
}

// Share one existing radio-frame-sized admission; never enlarge modem FIFOs.
pub(crate) const RADIO_COMMAND_BATCH_MAX_BYTES: usize = 192;
/// Relayed pairs include actual canonical end-to-end receipts. Sequenced,
/// ACK-only, partial-request and SDT traffic keeps individual admissions.
pub(crate) fn radio_batch_control_contract(priority: u8, payload: &[u8]) -> Option<(u64, bool)> {
    let contract = radio_packet_boundary_contract(priority, payload)?;
    let info = serialize::peek_frame_info(payload).ok()?;
    if !info.reliable.is_none_or(|header| {
        header.flags == serialize::RELIABLE_FLAG_UNSEQUENCED && header.seq == 0 && header.ack == 0
    }) {
        return None;
    }
    (contract.1 || is_radio_batch_command(priority, payload)).then_some(contract)
}

/// Only CRC-valid, self-contained application commands may share one admission.
pub(crate) fn is_radio_batch_command(priority: u8, payload: &[u8]) -> bool {
    if !radio_packet_boundary_contract(priority, payload).is_some_and(|(_, receipt)| !receipt) {
        return false;
    }
    serialize::peek_frame_info(payload).is_ok_and(|info| {
        // Ordered delivery and piggyback receipts keep individual admissions;
        // preserving byte order alone does not make these commands independent.
        info.reliable.is_none_or(|header| {
            header.flags == serialize::RELIABLE_FLAG_UNSEQUENCED
                && header.seq == 0
                && header.ack == 0
        }) && !matches!(
            info.envelope.ty,
            sedsnet::config::DataType::ReliableAck
                | sedsnet::config::DataType::ReliablePartialAck
                | sedsnet::config::DataType::ReliablePacketRequest
        )
    })
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::too_many_arguments,
    reason = "Independent wire, capacity clocks and byte admission accounting remain explicit"
)]
fn trace_virtual_uart_admission(
    path: &str,
    side: Option<RouterSideId>,
    contract: Option<(u64, bool)>,
    wire_clock_ms: Option<u64>,
    capacity_clock_ms: Option<u64>,
    stop_us: Option<u64>,
    next_packet_ms: Option<u64>,
    #[cfg(test)] capacity_ledger: (Option<u64>, (u64, u64)),
    promoted: bool,
    encoded_bytes: usize,
    accepted_bytes: usize,
    complete: bool,
) {
    if wire_clock_ms.is_none() || std::env::var_os("GS_SIM_TRACE_RELIABLE").is_none() {
        return;
    }
    log::info!(
        "full-bay UART admission path={path} side={side:?} contract={contract:?} wire_clock_ms={wire_clock_ms:?} capacity_clock_ms={capacity_clock_ms:?} stop_us={stop_us:?} next_packet_ms={next_packet_ms:?} promoted={promoted} encoded_bytes={encoded_bytes} accepted_bytes={accepted_bytes} complete={complete}"
    );
    #[cfg(test)]
    log::info!(
        "full-bay UART capacity path={path} side={side:?} wire_clock_ms={wire_clock_ms:?} capacity_clock_ms={capacity_clock_ms:?} stop_us={stop_us:?} air_next_ms={:?} air_bps={} share_percent={} encoded_bytes={encoded_bytes} accepted_bytes={accepted_bytes} complete={complete}",
        capacity_ledger.0,
        capacity_ledger.1.0,
        capacity_ledger.1.1
    );
}

/// Ordinary service state never treats a temporarily blocked owner as absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrdinaryLaneState {
    Empty,
    Ready,
    Blocked,
}

#[derive(Default)]
pub(crate) struct BackgroundProgress {
    pub physical_completed: bool,
    pub ordinary_charge: usize,
}

// Existing accepted RAW payload/header bounds and validated profile overhead.
// This limits arbitration history, never the encoded frame or Capacity ledger.
pub(crate) const MAX_ORDINARY_SERVICE_CHARGE: usize =
    STREAM_PACKET_MAX_SIZE + RAW_UART_FRAME_HEADER_SIZE + 256;

pub trait CommsDevice: Send {
    /// Shared local connection ownership; zero means disconnected. Reading this
    /// atomic never opens, configures, schedules or probes a transport.
    fn connection_generation(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        None
    }

    /// Whether the peer is connected, for transports that know it (Pico-Fi
    /// TCP). While it reports `Some(false)` the TX workers make no write
    /// attempts and keep every queued frame, in order, for the peer's return.
    /// `None` (the default): no presence signal; writes are attempted as usual.
    fn peer_connected(&self) -> Option<bool> {
        None
    }

    /// True only for the selected pureTesting SDK-backed dummy device.
    fn testing_model_link(&self) -> bool {
        false
    }

    fn bind_retry_tracker(
        &mut self,
        _tracker: sedsnet::router::RetryTracker,
    ) -> TelemetryResult<()> {
        Ok(())
    }

    /// Unsupported transports retain ownership but never manufacture physical-drain proof.
    fn send_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Unknown transports may fail after a physical prefix. Conservatively
        // start before delegated IO, but never claim a platform drain here.
        start_write_leases(leases)?;
        if frames.len() == 1 {
            self.send_data_with_priority(frames[0].1, frames[0].0)
        } else {
            self.send_command_batch(frames)
        }
    }

    /// An independent writer for full-duplex transports. Shared-bus devices
    /// keep the default so reads and writes remain serialized.
    fn send_tracked_counted(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<Option<usize>, Box<dyn Error + Send + Sync>> {
        self.send_tracked(frames, leases)?;
        Ok(None)
    }
    fn ordinary_background_state(&self) -> Option<OrdinaryLaneState> {
        None
    }
    /// Whether `send_tracked_counted` takes an Abort's ABORT and its
    /// FLIGHT_STATE=15 together, in one write.
    fn supports_abort_pair(&self) -> bool {
        false
    }

    fn try_clone_tx(&self) -> std::io::Result<Option<Box<dyn CommsDevice>>> {
        Ok(None)
    }

    /// Whether the transport can accept another complete frame now. A false
    /// result leaves ownership and priority selection in the caller's queue.
    fn transmit_ready(&self) -> bool {
        true
    }
    fn transmit_ready_for(&self, _priority: u8, _payload: &[u8]) -> bool {
        self.transmit_ready()
    }

    /// Exact wire cost for bounded opportunistic batching; unsupported links
    /// retain their single-frame path. This never waits for future commands.
    fn command_batch_frame_len(&self, _priority: u8, _payload: &[u8]) -> Option<usize> {
        None
    }
    /// SDK bytes `payload` adds to a compact bundle that `first` opened (or
    /// opens, with `first` None). `None` keeps it out: unsupported link, or a
    /// frame that must go alone or in another class. The caller decides whether
    /// the link negotiated bundles; it pops followers in its own priority order.
    fn bundle_frame_len(
        &self,
        _priority: u8,
        _payload: &[u8],
        _first: Option<(u8, &[u8])>,
    ) -> Option<usize> {
        None
    }
    fn send_command_batch(
        &mut self,
        _frames: &[(u8, &[u8])],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into())
    }

    /// Enable capacity backpressure on the actual radio UART only.
    fn enable_radio_capacity_control(&mut self) {}

    /// Service already queued transport controls before selecting SDK bytes.
    /// This performs bounded work without transferring ownership of SDK data.
    fn service_transmit(&mut self) -> TelemetryResult<()> {
        Ok(())
    }

    /// Background mode metadata may use ordinary capacity only after the TX
    /// worker verifies no eligible SDK critical work is queued.
    fn service_background_mode(&mut self) -> TelemetryResult<()> {
        Ok(())
    }

    /// One owed settings framing offer or station-mode reply on a primary
    /// radio, written only when the caller found no pending control. Returns
    /// whether a frame was completely written.
    fn service_owed_settings_turn(&mut self) -> TelemetryResult<bool> {
        Ok(false)
    }

    /// The TX worker calls this only after its current SDK critical selection
    /// is empty. Unknown transports retain their existing mode-only behavior.
    fn service_background_transmit(&mut self) -> TelemetryResult<()> {
        self.service_background_mode()
    }

    /// A primary matched-radio ordinary turn. None retains generic behavior;
    /// Some counts only complete counted writes with a successful drain.
    fn service_background_transmit_counted(
        &mut self,
        _allow_ordinary: bool,
    ) -> TelemetryResult<Option<BackgroundProgress>> {
        self.service_background_transmit()?;
        Ok(None)
    }

    /// Typed recovery negotiation only, at a complete physical-frame boundary.
    /// Caller defers to SDK commands/receipts, pending control tail and failed owners.
    fn service_paid_budget_transmit_counted(
        &mut self,
    ) -> TelemetryResult<Option<BackgroundProgress>> {
        Ok(None)
    }
    fn recovery_budget_configured(&self) -> bool {
        false
    }
    /// After a refused write, how long the TX worker waits before trying
    /// again (None: its usual gap). On the locked radio slot grid a slot's
    /// start window is 3 ms, so the worker retries by the next slot opening.
    fn radio_retry_gap_ms(&self) -> Option<u64> {
        None
    }

    /// True only when the last bounded receive exhausted its work budget.
    fn receive_budget_exhausted(&self) -> bool {
        false
    }
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()>;
    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>>;
    /// Retain the actual queue selection through serial offload. Devices
    /// without a packetizing radio keep their existing send implementation.
    fn send_data_with_priority(
        &mut self,
        payload: &[u8],
        _priority: u8,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.send_data(payload)
    }
    fn set_side_id(&mut self, side_id: RouterSideId);
    fn recv_serialized_packets(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
    ) -> TelemetryResult<()> {
        let _ = packet_sink;
        Err(TelemetryError::HandlerError(
            "serialized packet receive not supported for this comms device",
        ))
    }
    fn recv_serialized_packets_with_timeout(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        timeout: Duration,
    ) -> TelemetryResult<()> {
        let _ = timeout;
        self.recv_serialized_packets(packet_sink)
    }
    fn recv_serialized_packets_with_budget(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        timeout: Duration,
        max_packets: usize,
    ) -> TelemetryResult<()> {
        let _ = max_packets;
        self.recv_serialized_packets_with_timeout(packet_sink, timeout)
    }
    fn take_radio_window_update(&mut self) -> Option<RadioWindowUpdate> {
        None
    }
    fn send_radio_scheduler_status(
        &mut self,
        seq: u8,
        has_more: bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let _ = seq;
        let _ = has_more;
        Err("radio scheduler status is only supported by raw UART links".into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioWindowKind {
    DownlinkOpen,
    UplinkOpen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioWindowUpdate {
    pub kind: RadioWindowKind,
    pub seq: u8,
    pub credit: usize,
    pub turnaround_ms: u64,
    pub received_at: std::time::Instant,
}

pub fn link_description(cfg: &CommsLinkConfig) -> String {
    match cfg {
        CommsLinkConfig::Serial { serial } => serial_description("serial", serial),
        CommsLinkConfig::RaspberryPiGpioUart { serial } => {
            serial_description("raspberry_pi_gpio_uart", serial)
        }
        CommsLinkConfig::CustomSerial { serial } => serial_description("custom_serial", serial),
        CommsLinkConfig::Spi { spi } => spi_description(spi),
        CommsLinkConfig::Can { can } => can_description(can),
        CommsLinkConfig::I2c { i2c } => i2c_description(i2c),
        CommsLinkConfig::PicoFiTcp { tcp } => format!("picofi_tcp {:?} {}", tcp.mode, tcp.address),
    }
}

pub fn open_link(cfg: &CommsLinkConfig) -> anyhow::Result<Box<dyn CommsDevice>> {
    match cfg {
        CommsLinkConfig::Serial { serial }
        | CommsLinkConfig::RaspberryPiGpioUart { serial }
        | CommsLinkConfig::CustomSerial { serial } => Ok(Box::new(UartComms::open(serial)?)),
        CommsLinkConfig::Spi { spi } => Ok(Box::new(SpiComms::open(spi)?)),
        CommsLinkConfig::Can { can } => Ok(Box::new(CanComms::open(can)?)),
        CommsLinkConfig::I2c { i2c } => Ok(Box::new(I2cComms::open(i2c)?)),
        CommsLinkConfig::PicoFiTcp { tcp } => Ok(Box::new(picofi_tcp::PicoFiTcp::open(tcp)?)),
    }
}

pub fn startup_failure_hint(cfg: &CommsLinkConfig) -> String {
    match cfg {
        CommsLinkConfig::PicoFiTcp { .. } => "Check Ethernet discovery, opposite client/server mode, DHCP/link-local addressing, and PICOFI1 firmware. Manual endpoints require matching addresses and peer settings. The TCP port is separate from the web UI port.".into(),
        CommsLinkConfig::Serial { serial } | CommsLinkConfig::CustomSerial { serial } => {
            format!(
                "Check that {} exists, is the correct serial device, and is not already in use. Prefer a stable /dev/serial/by-id path when available.",
                serial.port
            )
        }
        CommsLinkConfig::RaspberryPiGpioUart { serial } => format!(
            "Check that {} exists and that the Raspberry Pi UART is enabled. On Raspberry Pi OS or Ubuntu on Pi: set enable_uart=1, disable the serial login console/getty, reboot, then retry. This UART path is generic Linux serial access; it does not require rppal.",
            serial.port
        ),
        CommsLinkConfig::Spi { spi } => format!(
            "Check that {} exists and that SPI is enabled. On Raspberry Pi OS or Ubuntu on Pi: enable SPI in the boot config so /dev/spidev* appears, then confirm mode {} and {} Hz match the attached device.",
            spi.port, spi.spi_mode, spi.spi_speed_hz
        ),
        CommsLinkConfig::Can { can } => format!(
            "Check that CAN interface {} exists and is up. Example: `sudo ip link set {} type can bitrate 500000` then `sudo ip link set {} up`. Confirm the remote device uses tx_id=0x{:x} / rx_id=0x{:x}.",
            can.port, can.port, can.port, can.can_tx_id, can.can_rx_id
        ),
        CommsLinkConfig::I2c { i2c } => format!(
            "Check that /dev/i2c-{} exists, I2C is enabled on the Pi, the remote Pico is at address 0x{:02x}, and SDA/SCL plus pull-ups are correct.",
            i2c.bus, i2c.addr
        ),
    }
}

fn tap_non_groundstation_gps_payload(payload: &[u8], packet_tap: &mut dyn FnMut(&Packet)) {
    // A compact bundle carries several canonical frames; the router expands
    // it itself, this tap looks at each record.
    if sedsnet::wire_bundle::is_bundle(payload) {
        if let Ok(frames) = sedsnet::wire_bundle::unpack_bundle_frames(payload) {
            for frame in &frames {
                tap_non_groundstation_gps_payload(frame, packet_tap);
            }
        }
        return;
    }
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return;
    };
    let ty = pkt.data_type();
    let is_gps = ty == crate::telemetry_schema::data_type("GPS_DATA")
        || ty == crate::telemetry_schema::data_type("GPS_NAV")
        || ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER");
    if !is_gps {
        return;
    }
    let has_groundstation = pkt
        .endpoints()
        .contains(&crate::telemetry_schema::endpoint("GROUND_STATION"));
    if !has_groundstation {
        packet_tap(&pkt);
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_valid_serialized_packet_or_ack(payload: &[u8]) -> bool {
    let Ok(frame) = serialize::peek_frame_info(payload) else {
        return false;
    };
    frame.ack_only() || serialize::unpack_packet(payload).is_ok()
}

fn serial_description(name: &str, serial: &SerialLinkConfig) -> String {
    format!(
        "interface={name} port={} baud_rate={} protocol={:?} hardware_flow_control={}",
        serial.port, serial.baud_rate, serial.protocol, serial.hardware_flow_control
    )
}

fn spi_description(spi: &SpiLinkConfig) -> String {
    format!(
        "interface=spi port={} speed_hz={} mode={} bits_per_word={}",
        spi.port, spi.spi_speed_hz, spi.spi_mode, spi.spi_bits_per_word
    )
}

fn can_description(can: &CanLinkConfig) -> String {
    format!(
        "interface=can ifname={} tx_id=0x{:x} rx_id=0x{:x}",
        can.port, can.can_tx_id, can.can_rx_id
    )
}

fn i2c_description(i2c: &I2cLinkConfig) -> String {
    format!(
        "interface=i2c bus={} addr=0x{:02x} chunk_delay_ms={} initial_wait_ms={}",
        i2c.bus, i2c.addr, i2c.chunk_delay_ms, i2c.initial_wait_ms
    )
}

#[cfg(target_os = "linux")]
fn i2c_rx_poll_burst() -> usize {
    static BURST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BURST.get_or_init(|| {
        std::env::var("GS_I2C_RX_POLL_BURST")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(8)
            .clamp(1, 4096)
    })
}

#[cfg(test)]
mod ordinary_starvation_tests {
    use super::*;
    /// Faithful HITL run (S5=1, unproven so paced for S5=10, busy AV bay):
    /// receipts kept the radio's air debt just ahead, so the ordinary lane
    /// never became ready; a parked schema chunk stayed counted as control
    /// and recovery quiesce failed with "a control frame is still being
    /// written". An ordinary frame now gets a bounded critical turn after
    /// waiting ORDINARY_STARVATION_MS.
    #[test]
    fn ordinary_frame_gets_a_turn_while_receipts_keep_the_air_busy() {
        let wall = Instant::now();
        let mut state = UartWriteState {
            radio_capacity: Some(rfd_capacity::Capacity::new(30_000, 18, 16)),
            ..Default::default()
        };
        let mut ordinary_at = None;
        for now in 0..5_000u64 {
            let cap = state.radio_capacity.as_mut().unwrap();
            // A receipt whenever a critical turn is open: the debt stays ahead.
            if cap.ready_for(wall, Some(now), true) {
                cap.committed(wall, Some(now), 50);
            }
            if ordinary_at.is_none() && state.ordinary_ready(wall, Some(now), false) {
                ordinary_at = Some(now);
                state
                    .radio_capacity
                    .as_mut()
                    .unwrap()
                    .committed(wall, Some(now), 200);
                state.ordinary_waiting = None;
            }
        }
        assert!(
            ordinary_at.is_some_and(|at| at <= ORDINARY_STARVATION_MS + 300),
            "ordinary frame sent at {ordinary_at:?}"
        );
    }
}

#[derive(Clone, Copy, serde::Serialize)]
pub(crate) struct EffectiveRadioBudget {
    uart_baud: u32,
    capacity_uart_baud: u32,
    usable_air_bps: u64,
    frame_overhead_bytes: u64,
    packet_burst_ms: u16,
    packet_gap_ms: u16,
    fixed_share: bool,
    hardware_flow_control: bool,
}

impl UartComms {}

#[cfg(test)]
#[path = "comms/portable_write_tests.rs"]
mod portable_write_tests;

#[cfg(test)]
mod native_uart_integrity_tests;

#[cfg(test)]
mod offer_model_wire_tests {
    use super::*;
    /// A frame the station's ingress had no room for is offered again on the
    /// next call, before the model is polled; nothing is lost.
    #[test]
    fn a_frame_refused_by_a_full_ingress_is_kept_and_offered_again() {
        let mut held = None;
        let mut delivered = Vec::new();
        let first = offer_model_wire(
            &mut held,
            || Ok(Some(vec![1])),
            |_| Err(TelemetryError::Io("shared priority queue saturated")),
        )
        .unwrap();
        assert_eq!(first, Some(Ok(())), "a full ingress backpressures the link");
        assert_eq!(held, Some(vec![1]));
        let second = offer_model_wire(
            &mut held,
            || panic!("the held frame goes first"),
            |wire| {
                delivered.push(wire.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(second, Some(Ok(())));
        assert_eq!(delivered, vec![vec![1]]);
        assert_eq!(held, None);
        assert_eq!(
            offer_model_wire(&mut held, || Ok(None), |_| unreachable!()).unwrap(),
            None
        );
        let other = offer_model_wire(
            &mut held,
            || Ok(Some(vec![2])),
            |_| Err(TelemetryError::BadArg),
        )
        .unwrap();
        assert_eq!(
            other,
            Some(Err(TelemetryError::BadArg)),
            "any other refusal is reported as before"
        );
        assert_eq!(held, None);
    }
}

#[cfg(target_os = "linux")]
#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(test)]
mod raw_uart_tests;

#[cfg(all(test, target_os = "linux"))]
mod i2c_v2_transaction_tests;

#[cfg(all(test, unix))]
mod uart_duplex_tests {
    use super::*;

    #[test]
    fn cloned_uart_writer_sends_while_receive_handle_is_locked() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(2)).unwrap();
        let receiver = UartComms {
            #[cfg(target_os = "linux")]
            inner: port,
            #[cfg(not(target_os = "linux"))]
            inner: Box::new(port),
            side_id: None,
            rx_buf: Vec::new(),
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: SerialProtocol::PacketFramed,
            recovery: None,
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 57600,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        };
        let receiver = std::sync::Mutex::new(receiver);
        let receive_guard = receiver.lock().unwrap();
        let mut writer = receive_guard.try_clone_tx().unwrap().unwrap();
        let send = std::thread::spawn(move || writer.send_data(&[1, 2, 3]).unwrap());
        let mut wire = [0; 5];
        let result = peer.read_exact(&mut wire);
        drop(receive_guard);
        send.join().unwrap();
        result.unwrap();
        assert_eq!(wire, [3, 0, 1, 2, 3]);
    }
}

#[cfg(test)]
#[path = "comms/reference_decoder.rs"]
pub(crate) mod reference_decoder;

#[cfg(test)]
#[path = "comms/captured_prefix_tests.rs"]
mod captured_prefix_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "comms/budget_writer_tests.rs"]
mod budget_writer_tests;

#[cfg(test)]
#[path = "comms/testing_recovery_tests.rs"]
mod testing_recovery_tests;

#[cfg(test)]
mod radio_test_filter_tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
/// Radio test mode (radio_reject_test): `framed` without the raw-UART frames
/// the test rejects, or None when it keeps them all (or the link carries no
/// recovery mesh: only the primary's AV-bay radio is ever filtered).
/// Unparseable bytes are dropped too while a test runs.
fn radio_test_wire(recovery: bool, framed: &[u8]) -> Option<Vec<u8>> {
    let filter = crate::radio_reject_test::active_filter();
    if !recovery || filter == crate::radio_reject_test::FILTER_OFF {
        return None;
    }
    radio_test_wire_with(framed, crate::radio_reject_test::admit_tx)
}
