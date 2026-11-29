#[path = "i2c_packet.rs"]
#[allow(dead_code)]
mod i2c_packet;
pub(crate) mod ingress_hold;
#[path = "comms/link_quality.rs"]
pub(crate) mod link_quality;
#[path = "picofi_tcp.rs"]
mod picofi_tcp;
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

pub(crate) fn closes_radio_packet_batch(priority: u8, payload: &[u8]) -> bool {
    if priority < 200 || sedsnet::side_peek::is_side_transport_frame(payload) {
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

// ======================================================================
//  Real Comms Implementation
// ======================================================================
// Match RF's damaged-frame recovery window. Track simulation time separately:
// slow instruction emulation must not expire valid frames using wall time.
struct RawUartPartialStart {
    header: [u8; RAW_UART_FRAME_HEADER_SIZE],
    wall: Instant,
    simulated_ms: Option<u64>,
}
struct RawUartFrameWait {
    // Bytes still belonging to the last CRC-rejected frame. A new boundary
    // outside this prefix returns to ordinary partial-frame handling.
    failed_prefix: usize,
    started: Option<RawUartPartialStart>,
    timeout: Duration,
}
impl Default for RawUartFrameWait {
    fn default() -> Self {
        Self::for_baud(115_200)
    }
}
impl RawUartFrameWait {
    fn for_baud(baud: u32) -> Self {
        let wire_ms = ((STREAM_PACKET_MAX_SIZE + RAW_UART_FRAME_HEADER_SIZE) as u64 * 10 * 1_000)
            .div_ceil(u64::from(baud.max(1)));
        Self {
            failed_prefix: 0,
            started: None,
            timeout: Duration::from_millis(wire_ms.saturating_add(500).max(2_000)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryEgressSelection {
    All,
    ModeReplyOnly,
    /// One settings framing offer or mode reply owed after a long wait.
    OwedSettings,
    PrimaryBackground,
    PrimaryBackgroundControls,
    PaidBudgetOnly,
}

/// An ordinary frame that waited this long for radio capacity may take one
/// bounded critical turn. Receipts and commands keep the air debt a little
/// ahead, so on a link they fill (faithful HITL: an unproven S5=10 pace and
/// a busy AV bay) the ordinary lane otherwise never became ready: a parked
/// schema chunk stayed counted as control and blocked recovery quiesce.
const ORDINARY_STARVATION_MS: u64 = 1_000;

impl UartWriteState {
    /// Brings the station's air-turn gate up to date before a readiness
    /// check: the AV bay's last air, and whether the frame being admitted is
    /// one that is never held for a turn (ABORT, RR mesh control).
    fn sync_turn(&mut self, bypass: bool, own: bool) {
        if let Some(cap) = self.radio_capacity.as_mut()
            && cap.turn_gated()
        {
            if let Some(at) = last_air_rx() {
                cap.note_air_rx(at);
            }
            if let Some(at) = last_av_bay_air() {
                cap.note_heard_source(rfd_capacity::HeardSource::AvBay, at);
            }
            // An RRLS that has taken over the AV bay transmits AV-bay traffic
            // as the station does, so it follows the station's turn rules.
            cap.set_turn_standby(self.relay_link && !crate::rrls::takeover_active());
            cap.set_turn_relaying(!self.relay_link && crate::rrls::primary_relaying());
            cap.set_turn_bypass(bypass);
            cap.set_turn_mesh_own(false);
            // A standby RRLS's own frames wait (bounded) for quiet air.
            cap.set_turn_sense(own, Instant::now(), crate::simulation_clock_ms());
        }
    }
    /// Whether the ordinary frame now asking has waited long enough for a
    /// critical turn; starts its wait otherwise.
    fn ordinary_starved(&mut self, wall: Instant, clock: Option<u64>) -> bool {
        let since = *self.ordinary_waiting.get_or_insert((wall, clock));
        match (since.1, clock) {
            (Some(then), Some(now)) => now.saturating_sub(then) >= ORDINARY_STARVATION_MS,
            _ => {
                wall.saturating_duration_since(since.0)
                    >= Duration::from_millis(ORDINARY_STARVATION_MS)
            }
        }
    }
    /// Ordinary radio readiness: the normal airtime check, or one bounded
    /// critical turn once the frame has waited ORDINARY_STARVATION_MS.
    fn ordinary_ready(&mut self, wall: Instant, clock: Option<u64>, close: bool) -> bool {
        let Some(cap) = self.radio_capacity.as_ref() else {
            return true;
        };
        if cap.ready_for(wall, clock, close) {
            return true;
        }
        let loan = cap.ready_for(wall, clock, true);
        !close && self.ordinary_starved(wall, clock) && loan
    }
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

/// Per-packet air overhead charged for bytes heard from other modems.
const RADIO_HEARD_PACKET_OVERHEAD_BYTES: u64 = 16;

#[derive(Default)]
struct UartWriteState {
    radio_capacity: Option<rfd_capacity::Capacity>,
    /// Since when an ordinary frame has waited for radio capacity.
    ordinary_waiting: Option<(Instant, Option<u64>)>,
    heard_air: rfd_capacity::HeardAir,
    cts_ready: bool,
    retry_tracker: Option<sedsnet::router::RetryTracker>,
    retry_peer_session: Option<Option<u32>>,
    #[cfg(target_os = "linux")]
    wire: virtual_uart::WireDrain,
    /// An RRLS link: the turn gate stands by except during an RRLS takeover.
    relay_link: bool,
    /// Since when a write of RR mesh control alone (HEALTH, READY, budget and
    /// RF-profile control) has waited for the station's turn gap.
    mesh_control_held: Option<(Instant, Option<u64>)>,
    /// Abort-critical SDK packets (see `abort_critical_id`) this link has
    /// written: a link's first write of one is a new Abort there (see
    /// `UartWriteState::new_abort_write`), whatever other links carried it.
    abort_written: VecDeque<u64>,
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

pub struct UartComms {
    #[cfg(target_os = "linux")]
    inner: serialport::TTYPort,
    #[cfg(not(target_os = "linux"))]
    inner: Box<dyn SerialPort>,
    side_id: Option<RouterSideId>,
    rx_buf: Vec<u8>,
    raw_uart_frame_wait: RawUartFrameWait,
    raw_uart_data_frames: VecDeque<Vec<u8>>,
    /// Bytes buffered behind each data frame in `raw_uart_data_frames` when
    /// it was decoded: they arrived after it, so its last byte reached the
    /// UART that many byte times before the read that delivered them.
    raw_uart_data_trailing: VecDeque<usize>,
    /// `raw_uart_data_trailing` of the frame `try_take_packet` returned last.
    last_take_trailing: usize,
    radio_window_updates: VecDeque<RadioWindowUpdate>,
    protocol: SerialProtocol,
    recovery: Option<crate::rrls::Shared>,
    write_lock: std::sync::Arc<std::sync::Mutex<UartWriteState>>,
    /// Raw-UART radio: air bytes received from other modems since the writer
    /// last charged them to its pacing (the channel is shared, half duplex).
    heard_air: std::sync::Arc<std::sync::atomic::AtomicU64>,
    baud_rate: u32,
    hardware_flow_control: bool,
    slow_start_deadline: Option<Instant>,
    /// When the newest received bytes were read: time sync receive stamp.
    last_rx_read: Option<crate::telemetry_task::RxReadStamp>,
}

#[cfg(not(target_os = "linux"))]
fn serial_open_baud(cfg: &SerialLinkConfig) -> u32 {
    #[cfg(target_os = "macos")]
    if macos_fixture_pty(
        &cfg.port,
        std::env::var("GS_SIMULATED_SERIAL_PTY").as_deref() == Ok("1"),
    ) {
        // serialport explicitly accepts baud 0 for PTYs, avoiding IOSSIOSPEED.
        // Retain cfg.baud_rate for framing deadlines and simulated wire pacing.
        return 0;
    }
    cfg.baud_rate as u32
}
#[cfg(target_os = "macos")]
fn macos_fixture_pty(port: &str, simulator_enabled: bool) -> bool {
    simulator_enabled
        && port.strip_prefix("/dev/ttys").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}
#[cfg(all(test, target_os = "macos"))]
#[test]
fn macos_pty_fixture_never_changes_a_hardware_ports_baud() {
    assert!(macos_fixture_pty("/dev/ttys023", true));
    for port in [
        "/dev/ttys023",
        "/dev/cu.usbserial-fixture",
        "/dev/tty.usbserial-fixture",
        "/dev/ttys",
        "/dev/ttysABC",
    ] {
        assert!(!macos_fixture_pty(port, false));
        if port != "/dev/ttys023" {
            assert!(!macos_fixture_pty(port, true));
        }
    }
}
impl UartComms {
    fn observe_retry_peer_session(&self, session: Option<u32>) {
        let mut state = self.write_lock.lock().unwrap();
        if state.retry_peer_session.is_some_and(|old| old != session)
            && let Some(tracker) = &state.retry_tracker
            && let Err(error) = tracker.invalidate_generation()
        {
            log::warn!("radio retry fence unavailable: {error}");
        }
        state.retry_peer_session = Some(session);
    }
    fn invalidate_retry_on_metadata(&self, bytes: &[u8]) {
        // A cheap envelope check keeps ordinary telemetry off this CRC/parse path.
        // Only a complete protocol-valid Leave proves a peer epoch change.
        if serialize::peek_envelope(bytes)
            .is_ok_and(|env| env.ty == sedsnet::config::DataType::DiscoveryLeave)
            && serialize::unpack_packet(bytes).is_ok_and(|packet| {
                packet.data_type() == sedsnet::config::DataType::DiscoveryLeave
                    && packet.payload().is_empty()
                    && !packet.sender().is_empty()
                    && packet
                        .endpoints()
                        .contains(&sedsnet::config::DataEndpoint::Discovery)
            })
            && let Some(tracker) = &self.write_lock.lock().unwrap().retry_tracker
            && let Err(error) = tracker.invalidate_generation()
        {
            log::warn!("radio retry fence unavailable: {error}");
        }
    }

    fn poll_hardware_flow_control(&mut self) -> std::io::Result<bool> {
        if !self.hardware_flow_control {
            return Ok(true);
        }
        let ready = self.inner.read_clear_to_send();
        // Status errors must not leave an old CTS assertion authorizing TX.
        self.write_lock.lock().unwrap().cts_ready = ready.as_ref().copied().unwrap_or(false);
        ready.map_err(std::io::Error::other)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_scalar_limit(&self, limit: Option<usize>) -> Option<usize> {
        SCALAR_UART_WRITE_BUDGET.with(|slot| {
            let old = slot.get().map(|(_, n)| n);
            slot.set(limit.map(|n| (self.inner.as_raw_fd(), n)));
            old
        })
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_mesh_pty(inner: serialport::TTYPort, recovery: crate::rrls::Shared) -> Self {
        Self {
            inner,
            side_id: None,
            rx_buf: Vec::new(),
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: SerialProtocol::RawUart,
            recovery: Some(recovery),
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 115200,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        }
    }

    /// Test hook: the station's shipped air turn gate on this writer.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn enable_turn_gate_for_test(&mut self, share_percent: u64) {
        let mut capacity =
            rfd_capacity::Capacity::new(64000, share_percent, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        self.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        self.enable_radio_capacity_control();
    }

    pub fn open(cfg: &SerialLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        let inner = serialport::new(&cfg.port, cfg.baud_rate as u32)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(if cfg.hardware_flow_control {
                serialport::FlowControl::Hardware
            } else {
                serialport::FlowControl::None
            })
            .timeout(UART_STARTUP_TIMEOUT)
            .open_native()
            .context("failed to configure serial port")?;
        #[cfg(not(target_os = "linux"))]
        let inner = serialport::new(&cfg.port, serial_open_baud(cfg))
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(if cfg.hardware_flow_control {
                serialport::FlowControl::Hardware
            } else {
                serialport::FlowControl::None
            })
            .timeout(UART_STARTUP_TIMEOUT)
            .open()
            .context("failed to configure serial port")?;
        #[cfg(target_os = "linux")]
        configure_linux_raw_serial(
            inner.as_raw_fd(),
            cfg.baud_rate as u32,
            cfg.hardware_flow_control,
        )
        .context("failed to switch serial port into raw mode")?;
        Ok(Self {
            inner,
            side_id: None,
            rx_buf: Vec::with_capacity(STREAM_PACKET_MAX_SIZE),
            raw_uart_frame_wait: RawUartFrameWait::for_baud(cfg.baud_rate as u32),
            raw_uart_data_frames: VecDeque::with_capacity(16),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::with_capacity(8),
            protocol: cfg.protocol.clone(),
            recovery: crate::rrls::attach(&cfg.port),
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: cfg.baud_rate as u32,
            hardware_flow_control: cfg.hardware_flow_control,
            slow_start_deadline: Some(Instant::now() + UART_STARTUP_TIMEOUT),
            last_rx_read: None,
        })
    }

    fn update_uart_timeout_mode(&mut self) -> std::io::Result<()> {
        if self
            .slow_start_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
            self.slow_start_deadline = None;
        }
        Ok(())
    }

    /// Raw-UART radio: count received bytes plus the modem's per-packet
    /// overhead (air packets of about 256 bytes) as air another modem used.
    fn note_heard_air(&self, n: usize) {
        if matches!(self.protocol, SerialProtocol::RawUart) {
            note_air_rx_now();
            let n = n as u64;
            let air = n + RADIO_HEARD_PACKET_OVERHEAD_BYTES * n.div_ceil(256);
            self.heard_air
                .fetch_add(air, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn fill_rx_buf(&mut self) -> std::io::Result<()> {
        let timeout = if self.slow_start_deadline.is_some() {
            UART_STARTUP_TIMEOUT
        } else {
            UART_NORMAL_TIMEOUT
        };
        self.fill_rx_buf_with_timeout(timeout)
    }

    fn fill_rx_buf_with_timeout(&mut self, timeout: Duration) -> std::io::Result<()> {
        self.update_uart_timeout_mode()?;
        #[cfg(target_os = "linux")]
        {
            let mut scratch = [0u8; UART_READ_CHUNK_BYTES];
            match read_once_fd_with_poll(self.inner.as_raw_fd(), &mut scratch, timeout) {
                Ok(0) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Ok(n) => {
                    if self.slow_start_deadline.take().is_some() {
                        self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
                    }
                    maybe_log_raw_uart_read_outcome(
                        "read returned bytes",
                        self.rx_buf.len(),
                        Some(n),
                        &self.protocol,
                    );
                    self.rx_buf.extend_from_slice(&scratch[..n]);
                    self.last_rx_read = Some(crate::telemetry_task::RxReadStamp::now());
                    maybe_log_raw_uart_rx(&scratch[..n], &self.protocol);
                    self.note_heard_air(n);
                    Ok(())
                }
                Err(err) if is_idle_serial_timeout(&err) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Err(err) => {
                    maybe_log_raw_uart_read_error(&err, self.rx_buf.len(), &self.protocol);
                    Err(err)
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let original_timeout = if timeout != UART_NORMAL_TIMEOUT {
                let original = if self.slow_start_deadline.is_some() {
                    UART_STARTUP_TIMEOUT
                } else {
                    UART_NORMAL_TIMEOUT
                };
                self.inner.set_timeout(timeout)?;
                Some(original)
            } else {
                None
            };
            let mut scratch = [0u8; UART_READ_CHUNK_BYTES];
            let result = match self.inner.read(&mut scratch) {
                Ok(0) => {
                    maybe_log_raw_uart_read_outcome(
                        "read returned 0 bytes",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Ok(n) => {
                    if self.slow_start_deadline.take().is_some() {
                        self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
                    }
                    maybe_log_raw_uart_read_outcome(
                        "read returned bytes",
                        self.rx_buf.len(),
                        Some(n),
                        &self.protocol,
                    );
                    self.rx_buf.extend_from_slice(&scratch[..n]);
                    self.last_rx_read = Some(crate::telemetry_task::RxReadStamp::now());
                    maybe_log_raw_uart_rx(&scratch[..n], &self.protocol);
                    self.note_heard_air(n);
                    Ok(())
                }
                Err(err) if is_idle_serial_timeout(&err) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Err(err) => {
                    maybe_log_raw_uart_read_error(&err, self.rx_buf.len(), &self.protocol);
                    Err(err)
                }
            };
            if let Some(original_timeout) = original_timeout {
                let _ = self.inner.set_timeout(original_timeout);
            }
            result
        }
    }

    fn drain_recovery_frames(&mut self) -> TelemetryResult<()> {
        let shared = self.recovery.as_ref().unwrap().clone();
        {
            let mut mesh = shared.lock().unwrap();
            let now = mesh.now();
            while let Some((kind, payload)) = take_raw_uart_framed_payload_with_clock(
                &mut self.rx_buf,
                &mut self.raw_uart_frame_wait,
                Instant::now(),
                crate::simulation_clock_ms(),
            )? {
                if kind == RawUartFrameKind::Ascii {
                    continue;
                }
                // Radio test mode: a rejected frame was never heard.
                if !crate::radio_reject_test::admit_rx(&payload) {
                    continue;
                }
                note_heard_frame(&payload);
                if let Some(frame) = mesh.incoming(kind == RawUartFrameKind::Command, &payload, now)
                {
                    if frame.command {
                        if let Some(window) = parse_radio_window_update(&frame.bytes) {
                            self.radio_window_updates.push_back(window);
                        }
                    } else {
                        self.raw_uart_data_frames.push_back(frame.bytes);
                        self.raw_uart_data_trailing.push_back(self.rx_buf.len());
                    }
                }
            }
            mesh.tick(now);
            let session = mesh.operating_mode_session(now);
            drop(mesh);
            self.observe_retry_peer_session(session);
        }
        // RX never selects primary ordinary Mesh work independently of the
        // SDK TX backlog. The RRLS remains the sole owner of its Mesh egress.
        let minimum_priority = if shared.lock().unwrap().role == crate::rrls::Role::Primary {
            255
        } else {
            0
        };
        self.flush_recovery_output(minimum_priority)
    }

    fn refresh_recovery_capacity(
        &self,
        state: &mut UartWriteState,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        let mut charge_heard = true;
        let requested = if let Some(shared) = self.recovery.as_ref() {
            let mut mesh = shared.lock().unwrap();
            if let Some(expected) = mesh.budget_expected_profile() {
                mesh.note_budget_effective(state.radio_capacity.as_ref().map(|cap| {
                    cap.effective_budget_snapshot(self.baud_rate, self.hardware_flow_control)
                }));
                let matches = self.baud_rate == expected.baud
                    && !self.hardware_flow_control
                    && state
                        .radio_capacity
                        .as_ref()
                        .is_some_and(|cap| cap.recovery_profile_matches(expected));
                if !mesh.budget_effective_transport(matches) {
                    return false;
                }
            }
            let now = mesh.now();
            charge_heard = mesh.charges_heard_air(now);
            mesh.recovery_air_share(now)
        } else {
            None
        };
        if let Some(capacity) = state.radio_capacity.as_mut() {
            // Pace for the copies the modems actually send (S5), not only
            // the profile's, while they differ.
            let link_cap = rfd_profile::active().and_then(|profile| {
                rfd_modem::link_share_cap_percent(
                    profile.modem.air_bps,
                    profile.transport.usable_air_bps,
                    rfd_modem::pacing_global_retries(),
                )
            });
            let requested = match link_cap {
                None => requested,
                Some(cap) => {
                    Some(requested.map_or(cap.min(capacity.default_share()), |r| r.min(cap)))
                }
            };
            capacity.apply_recovery_share(requested, wall, virtual_ms);
            let heard = self.heard_air.swap(0, std::sync::atomic::Ordering::Relaxed);
            if charge_heard {
                state.heard_air.charge(capacity, wall, virtual_ms, heard);
            } else {
                // A relaying RRLS: heard air is not charged, and no pending
                // charge carries over when relaying ends. The reset credit is
                // the normal ceiling, so the first charge afterwards takes no
                // more than the normal 150 ms credit (HEARD_CREDIT_MAX_US).
                state.heard_air = rfd_capacity::HeardAir::default();
            }
            crate::telemetry_task::set_radio_paced_bytes_per_s(capacity.paced_bytes_per_s());
        }
        true
    }

    fn flush_recovery_output(&mut self, minimum_priority: u8) -> TelemetryResult<()> {
        self.flush_recovery_selection(minimum_priority, RecoveryEgressSelection::All)
    }
    fn flush_recovery_selection(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<()> {
        self.flush_recovery_selection_counted(minimum_priority, selection)
            .map(|_| ())
    }
    fn flush_recovery_selection_counted(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<BackgroundProgress> {
        let result = self.flush_recovery_selection_gated(minimum_priority, selection);
        // The mesh-control turn bypass covers only the frame being admitted.
        if let Some(cap) = self.write_lock.lock().unwrap().radio_capacity.as_mut() {
            cap.set_turn_bypass(false);
        }
        result
    }
    fn flush_recovery_selection_gated(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<BackgroundProgress> {
        let owed_settings = selection == RecoveryEgressSelection::OwedSettings;
        let mode_only = selection == RecoveryEgressSelection::ModeReplyOnly || owed_settings;
        let budget_only = selection == RecoveryEgressSelection::PaidBudgetOnly;
        let primary_background = matches!(
            selection,
            RecoveryEgressSelection::PrimaryBackground
                | RecoveryEgressSelection::PrimaryBackgroundControls
        );
        let allow_background_ordinary =
            selection != RecoveryEgressSelection::PrimaryBackgroundControls;
        if !self.poll_hardware_flow_control()? {
            return Ok(BackgroundProgress::default());
        }
        let shared = self.recovery.as_ref().unwrap().clone();
        self.enable_radio_capacity_control();
        let mut serviced_frames = 0;
        let mut progress = BackgroundProgress::default();
        while serviced_frames
            < if mode_only || primary_background || budget_only {
                1
            } else {
                4
            }
        {
            // A bounded pair stays one retained owner until the full write
            // completes; refusal restores both original logical frames.
            #[cfg(target_os = "linux")]
            let mut write_state = self.write_lock.lock().unwrap();
            #[cfg(not(target_os = "linux"))]
            let mut write_state = self.write_lock.lock().unwrap();
            #[cfg(target_os = "linux")]
            let virtual_wire_now = if simulated_serial_pty() {
                crate::simulation_clock_ms()
            } else {
                None
            };
            #[cfg(target_os = "linux")]
            if let Some(now) = virtual_wire_now
                && !write_state.wire.ready(now)
            {
                break;
            }
            let capacity_wall = Instant::now();
            let capacity_clock = crate::simulation_clock_ms();
            if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                ));
            }
            // Selection may reach mesh control, which is never held for an air
            // turn; the selected frame's turn is checked again below.
            write_state.sync_turn(true, false);
            let normal_ready = !write_state
                .radio_capacity
                .as_ref()
                .is_some_and(|cap| !cap.ready(capacity_wall, capacity_clock));
            // The owed settings turn may use the bounded critical loan, as a
            // receipt does; otherwise a receipt stream keeps the normal bucket
            // just short of ready and the turn would never be taken.
            let owed_ready = owed_settings
                && write_state
                    .radio_capacity
                    .as_ref()
                    .is_none_or(|cap| cap.ready_for(capacity_wall, capacity_clock, true));
            if (mode_only || budget_only) && !normal_ready && !owed_ready {
                break;
            }
            let transmission = {
                let mut mesh = shared.lock().unwrap();
                let now = mesh.now();
                if !mode_only && let Some(capacity) = write_state.radio_capacity.as_ref() {
                    mesh.prioritize_receipt_over_replays(|id| capacity.replayed_command(id));
                }
                #[cfg(target_os = "linux")]
                {
                    if budget_only {
                        mesh.begin_paid_budget_transmission(now)
                    } else if owed_settings {
                        mesh.begin_owed_settings_transmission(now)
                    } else if mode_only {
                        mesh.begin_mode_reply_transmission(now)
                    } else if primary_background {
                        mesh.begin_primary_background_transmission(
                            now,
                            minimum_priority,
                            normal_ready,
                            allow_background_ordinary,
                        )
                    } else {
                        // A still-open packet may have only one remaining
                        // command slot. Do not reserve a fresh pair against it.
                        let frame_budget =
                            if write_state.radio_capacity.as_ref().is_none_or(|cap| {
                                cap.ready_for(capacity_wall, capacity_clock, true)
                            }) {
                                4 - serviced_frames
                            } else {
                                1
                            };
                        let selected = mesh.begin_bounded_transmission(
                            now,
                            minimum_priority,
                            !normal_ready,
                            frame_budget,
                        );
                        if selected.as_ref().is_some_and(|tx| {
                            tx.batch_contracts().is_some_and(|contracts| {
                                contracts.iter().any(|(id, receipt)| {
                                    !receipt
                                        && write_state
                                            .radio_capacity
                                            .as_ref()
                                            .is_some_and(|cap| cap.replayed_command(*id))
                                })
                            })
                        }) {
                            // Preserve both retained owners, then select just
                            // one retry. A paired write must not bypass the
                            // per-contract requirement for a real idle boundary.
                            mesh.finish_bounded_transmission(selected.unwrap(), false);
                            mesh.begin_bounded_transmission(now, minimum_priority, !normal_ready, 1)
                        } else {
                            selected
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    if budget_only {
                        mesh.begin_paid_budget_transmission(now)
                    } else if owed_settings {
                        mesh.begin_owed_settings_transmission(now)
                    } else if mode_only {
                        mesh.begin_mode_reply_transmission(now)
                    } else if primary_background {
                        mesh.begin_primary_background_transmission(
                            now,
                            minimum_priority,
                            normal_ready,
                            allow_background_ordinary,
                        )
                    } else {
                        mesh.begin_bounded_transmission(now, minimum_priority, !normal_ready, 1)
                    }
                }
            };
            let Some(transmission) = transmission else {
                if let Some(cap) = write_state.radio_capacity.as_mut() {
                    cap.set_turn_bypass(false);
                }
                break;
            };
            if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
                shared
                    .lock()
                    .unwrap()
                    .finish_bounded_transmission(transmission, false);
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                ));
            }
            let control_may_bypass = write_state.mesh_control_may_bypass(
                &transmission.frame().bytes,
                transmission
                    .follower_frame()
                    .map(|follower| &follower.bytes[..]),
                capacity_wall,
                capacity_clock,
            );
            if let Some(cap) = write_state.radio_capacity.as_mut() {
                cap.set_turn_bypass(mesh_write_bypasses_turn(
                    &transmission.frame().bytes,
                    transmission
                        .follower_frame()
                        .map(|follower| &follower.bytes[..]),
                    control_may_bypass,
                ));
                // Mesh control alone does not spend the station's turn: an
                // Abort re-send waiting for the gap (range6: HEALTH took the
                // gaps and the ABORT re-send left 1.3 s after the press) or the
                // turn's ordinary write still gets it.
                cap.set_turn_control_only(
                    is_mesh_control_frame(&transmission.frame().bytes)
                        && transmission
                            .follower_frame()
                            .is_none_or(|follower| is_mesh_control_frame(&follower.bytes)),
                );
                // A standby RRLS's own control (observe refresh, discovery,
                // settings/pairing, position) waits, bounded, for quiet air;
                // relayed data keeps the RRLS pacing.
                // The station's own mesh frames (pairing, settings, position) keep
                // the any-air rule for opening a turn (port of 8192bb0).
                cap.set_turn_mesh_own(
                    is_station_own_mesh_frame(&transmission.frame().bytes)
                        || transmission
                            .follower_frame()
                            .is_some_and(|follower| is_station_own_mesh_frame(&follower.bytes)),
                );
                cap.set_turn_sense(
                    is_station_own_mesh_frame(&transmission.frame().bytes)
                        || transmission
                            .follower_frame()
                            .is_some_and(|follower| is_station_own_mesh_frame(&follower.bytes)),
                    capacity_wall,
                    capacity_clock,
                );
            }
            let control_only = is_mesh_control_frame(&transmission.frame().bytes)
                && transmission
                    .follower_frame()
                    .is_none_or(|follower| is_mesh_control_frame(&follower.bytes));
            let stale_gap = control_only
                && !control_may_bypass
                && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                    cap.turn_gated()
                        && !cap.turn_gap_fresh(
                            capacity_wall,
                            capacity_clock,
                            MESH_CONTROL_GAP_WINDOW_MS,
                        )
                });
            let readback = transmission
                .frame()
                .bytes
                .get(4..transmission.frame().bytes.len().saturating_sub(4))
                .is_some_and(abort_readback_query)
                && transmission.follower_frame().is_none();
            let refused = stale_gap
                || write_state.radio_capacity.as_ref().is_some_and(|cap| {
                    if readback {
                        return !cap.ready_for(capacity_wall, capacity_clock, true);
                    }
                    if let Some((id, receipt)) = transmission.single_control_contract() {
                        if receipt {
                            return !cap.ready_for_receipt(
                                capacity_wall,
                                capacity_clock,
                                id,
                                transmission.frame().bytes.len() + RAW_UART_FRAME_HEADER_SIZE,
                            );
                        }
                        let bytes = &transmission.frame().bytes;
                        let canonical = bytes
                            .get(4..bytes.len().saturating_sub(4))
                            .and_then(|body| radio_batch_control_contract(254, body))
                            == Some((id, false));
                        return if canonical {
                            !cap.ready_for_command(
                                capacity_wall,
                                capacity_clock,
                                id,
                                bytes.len() + RAW_UART_FRAME_HEADER_SIZE,
                                true,
                            )
                        } else {
                            !cap.ready_for_existing_command(
                                capacity_wall,
                                capacity_clock,
                                id,
                                bytes.len() + RAW_UART_FRAME_HEADER_SIZE,
                                true,
                            )
                        };
                    }
                    !cap.ready_for(
                        capacity_wall,
                        capacity_clock,
                        transmission.closes_packet_batch() || owed_settings,
                    )
                });
            if refused {
                if let Some(cap) = write_state.radio_capacity.as_mut() {
                    cap.set_turn_bypass(false);
                }
                shared
                    .lock()
                    .unwrap()
                    .finish_bounded_transmission(transmission, false);
                break;
            }
            let frame_count = 1 + usize::from(transmission.follower_frame().is_some());
            let result = (|| -> TelemetryResult<()> {
                let build = |frame: &crate::rrls::Outgoing| {
                    if frame.command {
                        build_raw_uart_command_frame(&frame.bytes)
                    } else {
                        build_raw_uart_frame(&frame.bytes)
                    }
                };
                let mut framed = build(transmission.frame())
                    .map_err(|_| TelemetryError::HandlerError("RRLS frame too large"))?;
                let mut lengths = [framed.len(), 0];
                let contracts = transmission.batch_contracts();
                if let Some(follower) = transmission.follower_frame() {
                    if contracts.is_none() {
                        return Err(TelemetryError::HandlerError("invalid RRLS control pair"));
                    }
                    let second = build(follower)
                        .map_err(|_| TelemetryError::HandlerError("RRLS frame too large"))?;
                    lengths[1] = second.len();
                    if framed.len() + second.len() > RADIO_COMMAND_BATCH_MAX_BYTES {
                        return Err(TelemetryError::HandlerError("RRLS control pair too large"));
                    }
                    framed.extend_from_slice(&second);
                }
                let mut accepted = 0;
                #[cfg(target_os = "linux")]
                let io_result = write_radio_counted(
                    self.recovery.is_some(),
                    &framed,
                    &mut accepted,
                    |wire, accepted| {
                        write_all_fd_with_poll_counted(
                            self.inner.as_raw_fd(),
                            wire,
                            UART_TX_POLL_TIMEOUT,
                            accepted,
                        )
                        .and_then(|_| {
                            drain_fd_with_timeout(
                                self.inner.as_raw_fd(),
                                uart_wire_timeout(wire.len(), self.baud_rate),
                            )
                        })
                    },
                );
                #[cfg(not(target_os = "linux"))]
                let io_result = write_radio_counted(
                    self.recovery.is_some(),
                    &framed,
                    &mut accepted,
                    |wire, accepted| {
                        write_all_std_counted(&mut self.inner, wire, accepted)
                            .and_then(|_| self.inner.flush())
                    },
                );
                shared
                    .lock()
                    .unwrap()
                    .note_settings_physical_prefix(&transmission, accepted);
                #[cfg(target_os = "linux")]
                if let Some(now) = virtual_wire_now
                    && accepted > 0
                {
                    write_state.wire.committed(now, accepted, self.baud_rate);
                }
                #[cfg(target_os = "linux")]
                let virtual_stop_us = virtual_wire_now.map(|_| write_state.wire.stop_us());
                if io_result.is_ok() {
                    #[cfg(target_os = "linux")]
                    let end = virtual_stop_us;
                    #[cfg(not(target_os = "linux"))]
                    let end = None;
                    crate::telemetry_task::note_frame_written(
                        self.side_id,
                        crate::rrls::sdk_payload_of(&transmission.frame().bytes),
                        end,
                        lengths[1],
                        self.baud_rate,
                    );
                    if let Some(follower) = transmission.follower_frame() {
                        crate::telemetry_task::note_frame_written(
                            self.side_id,
                            crate::rrls::sdk_payload_of(&follower.bytes),
                            end,
                            0,
                            self.baud_rate,
                        );
                    }
                    #[cfg(target_os = "linux")]
                    let model_stop = virtual_stop_us;
                    #[cfg(not(target_os = "linux"))]
                    let model_stop = None;
                    shared
                        .lock()
                        .unwrap()
                        .note_settings_counted_drain(&transmission, model_stop);
                }
                if accepted > 0 {
                    write_state.mesh_control_held = None;
                }
                if accepted > 0
                    && let Some(capacity) = &mut write_state.radio_capacity
                {
                    let mut joined_packet = false;
                    if lengths[1] > 0 {
                        capacity.committed_command_batch(
                            capacity_wall,
                            capacity_clock,
                            lengths,
                            accepted,
                        );
                    } else if let Some((id, receipt)) = transmission.single_control_contract() {
                        if receipt {
                            joined_packet = capacity.committed_receipt(
                                capacity_wall,
                                capacity_clock,
                                id,
                                framed.len(),
                                accepted,
                                io_result.is_ok(),
                            );
                        } else {
                            joined_packet = capacity.committed_command(
                                capacity_wall,
                                capacity_clock,
                                (id, framed.len()),
                                true,
                                accepted,
                                io_result.is_ok(),
                            );
                        }
                    } else {
                        capacity.committed(capacity_wall, capacity_clock, accepted);
                    }
                    capacity.drained(Instant::now());
                    #[cfg(target_os = "linux")]
                    if let Some(stop_us) = virtual_stop_us {
                        capacity.drained_virtual(stop_us);
                    }
                    let mut promoted = false;
                    let mut receipt_promoted = false;
                    let contract = transmission.boundary_contract();
                    if io_result.is_ok() && transmission.closes_packet_batch() && !joined_packet {
                        if let Some(contracts) = contracts {
                            (promoted, receipt_promoted) = capacity.close_control_batch(
                                capacity_wall,
                                capacity_clock,
                                contracts,
                            );
                        } else {
                            promoted = capacity.close_packet_batch_for_contract(
                                capacity_wall,
                                capacity_clock,
                                contract,
                            );
                            receipt_promoted =
                                promoted && contract.is_some_and(|(_, receipt)| receipt);
                        }
                    }
                    if promoted {
                        if let Some((id, receipt)) = transmission.single_control_contract() {
                            if receipt {
                                capacity.allow_single_receipt_tail(id, framed.len());
                            } else {
                                capacity.allow_single_command_tail(id, framed.len());
                            }
                        } else if let Some([(first, false), (second, false)]) = contracts {
                            capacity.allow_command_batch_tail([first, second], framed.len());
                        }
                    }
                    capacity.certify_completed_ordinary_owner(
                        framed.len(),
                        io_result.is_ok()
                            && transmission.completed_ordinary_owner_bytes() == framed.len(),
                    );
                    if io_result.is_ok() {
                        capacity.note_successful_ordinary_service(
                            transmission.successful_ordinary_service_bytes(),
                        );
                    }
                    if receipt_promoted {
                        shared
                            .lock()
                            .unwrap()
                            .note_receipt_packet_boundary(capacity.packet_idle_service_bytes());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(contracts) = contracts {
                            for contract in contracts {
                                trace_virtual_uart_admission(
                                    "mesh-pair",
                                    self.side_id,
                                    Some(contract),
                                    virtual_wire_now,
                                    capacity_clock,
                                    virtual_stop_us,
                                    capacity.next_packet_virtual_ms(),
                                    #[cfg(test)]
                                    (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                                    promoted,
                                    framed.len(),
                                    accepted,
                                    io_result.is_ok(),
                                );
                            }
                        } else {
                            trace_virtual_uart_admission(
                                "mesh",
                                self.side_id,
                                contract,
                                virtual_wire_now,
                                capacity_clock,
                                virtual_stop_us,
                                capacity.next_packet_virtual_ms(),
                                #[cfg(test)]
                                (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                                promoted,
                                framed.len(),
                                accepted,
                                io_result.is_ok(),
                            );
                        }
                    }
                }
                io_result?;
                Ok(())
            })();
            if let Some(cap) = write_state.radio_capacity.as_mut() {
                cap.set_turn_bypass(false);
            }
            let ordinary_bytes = if result.is_ok() {
                transmission.ordinary_background_service_bytes()
            } else {
                0
            };
            if result.is_ok() {
                progress.physical_completed = true;
                if ordinary_bytes > 0 {
                    let overhead = rfd_profile::active()
                        .map_or(0, |p| p.transport.frame_overhead_bytes as usize);
                    progress.ordinary_charge = progress
                        .ordinary_charge
                        .saturating_add(ordinary_bytes.saturating_add(overhead));
                }
            }
            shared
                .lock()
                .unwrap()
                .finish_bounded_transmission(transmission, result.is_ok());
            result?;
            serviced_frames += frame_count;
        }
        Ok(progress)
    }

    fn try_take_framed_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        if self.rx_buf.len() < 2 {
            return Ok(None);
        }

        let frame_len = u16::from_le_bytes([self.rx_buf[0], self.rx_buf[1]]) as usize;
        if frame_len == 0 || frame_len > MAX_PACKET_SIZE {
            self.rx_buf.clear();
            return Err(TelemetryError::HandlerError(
                "invalid frame length from comms",
            ));
        }

        let total_len = 2 + frame_len;
        if self.rx_buf.len() < total_len {
            return Ok(None);
        }

        let payload = self.rx_buf[2..total_len].to_vec();
        self.rx_buf.drain(..total_len);
        Ok(Some(payload))
    }

    fn try_take_raw_uart_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        if self.recovery.is_some() {
            self.drain_recovery_frames()?;
        } else {
            let _ = drain_raw_uart_buffered_frames(
                &mut self.rx_buf,
                &mut self.raw_uart_frame_wait,
                &mut self.raw_uart_data_frames,
                &mut self.raw_uart_data_trailing,
                &mut self.radio_window_updates,
                &self.protocol,
            )?;
        }
        let frame = self.raw_uart_data_frames.pop_front();
        self.last_take_trailing = if frame.is_some() {
            self.raw_uart_data_trailing.pop_front().unwrap_or(0)
        } else {
            0
        };
        Ok(frame)
    }

    fn try_take_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        match self.protocol {
            SerialProtocol::PacketFramed => self.try_take_framed_packet(),
            SerialProtocol::RawUart => self.try_take_raw_uart_packet(),
        }
    }

    fn process_buffered_payloads_with_budget(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        max_packets: usize,
    ) -> TelemetryResult<bool> {
        let mut processed_any = false;
        let mut remaining = max_packets.max(1);

        while remaining > 0 {
            let Some(payload) = self.try_take_packet()? else {
                break;
            };
            processed_any = true;
            remaining -= 1;
            // Transport fragments and compact references are not standalone
            // canonical packets. The owning router validates/reassembles them.
            maybe_log_raw_uart_decoded(&payload, &self.protocol);
            self.invalidate_retry_on_metadata(&payload);
            packet_sink(payload);
        }

        Ok(processed_any)
    }

    fn process_buffered_packets(
        &mut self,
        router: &Router,
        side_id: RouterSideId,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<bool> {
        let mut processed_any = false;

        while let Some(payload) = self.try_take_packet()? {
            processed_any = true;
            // The serial envelope has already validated framing, length, and CRC.
            // Do not require its payload to be a complete canonical SEDSNet packet:
            // sides configured with `with_small_packet_transport` carry fragments
            // here, and the router owns their validation and reassembly.  Rejecting
            // fragments here prevents discovery from ever crossing the radio link.
            self.invalidate_retry_on_metadata(&payload);
            // The read instant is when the last buffered byte arrived; this
            // frame's last byte arrived its trailing bytes earlier (a burst
            // read at once would otherwise stamp every frame at its end).
            let rx_ns = self.last_rx_read.map(|stamp| {
                frame_rx_ns(
                    crate::telemetry_task::router_rx_ns(router, stamp),
                    self.last_take_trailing,
                    self.baud_rate,
                )
            });
            queue_uart_router_payload_at(
                router,
                side_id,
                &payload,
                &self.protocol,
                packet_tap,
                rx_ns,
            )?;
        }
        Ok(processed_any)
    }
}

/// Receive instant of a frame whose last byte was followed by
/// `trailing_bytes` more before the read at `read_ns` (8N1: 10 bit times each).
fn frame_rx_ns(read_ns: u64, trailing_bytes: usize, baud: u32) -> u64 {
    if baud == 0 {
        return read_ns;
    }
    let after = (trailing_bytes as u64).saturating_mul(10_000_000_000) / u64::from(baud);
    read_ns.saturating_sub(after)
}

fn queue_uart_router_payload(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    protocol: &SerialProtocol,
    packet_tap: &mut dyn FnMut(&Packet),
) -> TelemetryResult<()> {
    queue_uart_router_payload_at(router, side_id, payload, protocol, packet_tap, None)
}

/// As `queue_uart_router_payload`, with the instant the bytes were read
/// (router clock ns): the receive stamp of a time sync exchange.
fn queue_uart_router_payload_at(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    protocol: &SerialProtocol,
    packet_tap: &mut dyn FnMut(&Packet),
    rx_ns: Option<u64>,
) -> TelemetryResult<()> {
    if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()
        && let Ok(packet) = serialize::unpack_packet(payload)
        && packet.data_type() == sedsnet::config::DataType::ReliableAck
    {
        log::info!(
            "full-bay ACK transport RX side={side_id} sim={:?} source_ms={} owners={:?} receipt={:02x?}",
            crate::simulation_clock_ms(),
            packet.timestamp(),
            serialize::peek_envelope(payload).map(|envelope| envelope.target_senders),
            packet.payload()
        );
    }
    maybe_log_raw_uart_decoded(payload, protocol);
    maybe_log_raw_uart_router_queue_before(payload, protocol);
    tap_non_groundstation_gps_payload(payload, packet_tap);
    // A busy or full ingress queue keeps the frame for the next pass.
    ingress_hold::queue(router, side_id, payload, rx_ns)?;
    maybe_log_raw_uart_router_queue_after(payload, protocol);
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn queue_i2c_router_payload(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    packet_tap: &mut dyn FnMut(&Packet),
) -> TelemetryResult<bool> {
    let Some((header, data)) = parse_link_frame(payload) else {
        return Ok(false);
    };
    if header != (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1) || data.is_empty() {
        return Ok(false);
    }
    queue_uart_router_payload(router, side_id, data, &SerialProtocol::RawUart, packet_tap)?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn linux_baud_rate_constant(baud: u32) -> Option<libc::speed_t> {
    match baud {
        9600 => Some(libc::B9600),
        19_200 => Some(libc::B19200),
        38_400 => Some(libc::B38400),
        57_600 => Some(libc::B57600),
        115_200 => Some(libc::B115200),
        230_400 => Some(libc::B230400),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn configure_linux_raw_serial(
    fd: RawFd,
    baud: u32,
    hardware_flow_control: bool,
) -> std::io::Result<()> {
    let baud = linux_baud_rate_constant(baud).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsupported baud rate for raw serial mode: {baud}"),
        )
    })?;

    // Match the Python test script exactly: raw mode, local receiver enabled,
    // nonblocking reads, and no termios-side inter-byte timers.
    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }

        tty.c_iflag = 0;
        tty.c_oflag = 0;
        tty.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CSIZE | libc::CRTSCTS);
        tty.c_cflag |= libc::CS8 | libc::CREAD | libc::CLOCAL;
        if hardware_flow_control {
            tty.c_cflag |= libc::CRTSCTS;
        }
        tty.c_lflag = 0;
        tty.c_cc[libc::VMIN] = 0;
        tty.c_cc[libc::VTIME] = 0;

        if libc::cfsetispeed(&mut tty, baud) != 0 || libc::cfsetospeed(&mut tty, baud) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::tcsetattr(fd, libc::TCSANOW, &tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }

        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    Ok(())
}

// Test-only syscall pressure: bytes still go through the real PTY. Limit the
// accepted prefix deterministically instead of racing the kernel's tty worker.
#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static SCALAR_UART_WRITE_BUDGET: std::cell::Cell<Option<(RawFd, usize)>> = const { std::cell::Cell::new(None) };
    // Deterministic test observation after a REAL accepted syscall prefix.
    // Single use, thread local and bounded; no production scheduling hook.
    static SCALAR_UART_AFTER_WRITE_PAUSE: std::cell::RefCell<Option<(std::sync::mpsc::SyncSender<usize>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_os = "linux")]
fn write_once_fd(fd: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    #[cfg(test)]
    let bytes = {
        let limit = SCALAR_UART_WRITE_BUDGET.with(|slot| {
            slot.get()
                .filter(|(target, _)| *target == fd || *target == -1)
                .map(|(_, remaining)| remaining)
        });
        match limit {
            Some(0) => return Err(std::io::ErrorKind::WouldBlock.into()),
            Some(remaining) => &bytes[..bytes.len().min(remaining)],
            None => bytes,
        }
    };
    let written = unsafe { libc::write(fd, bytes.as_ptr() as *const _, bytes.len()) };
    if written < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(err);
    }
    #[cfg(test)]
    if let Some((accepted, resume)) =
        SCALAR_UART_AFTER_WRITE_PAUSE.with(|slot| slot.borrow_mut().take())
    {
        accepted
            .send(written as usize)
            .map_err(std::io::Error::other)?;
        resume
            .recv_timeout(Duration::from_secs(2))
            .map_err(std::io::Error::other)?;
    }
    #[cfg(test)]
    SCALAR_UART_WRITE_BUDGET.with(|slot| {
        if let Some((target, remaining)) = slot
            .get()
            .filter(|(target, _)| *target == fd || *target == -1)
        {
            slot.set(Some((target, remaining.saturating_sub(written as usize))));
        }
    });
    Ok(written as usize)
}

#[cfg(test)]
#[path = "comms/portable_write_tests.rs"]
mod portable_write_tests;

/// Count accepted std::Write bytes even when a later write/flush fails.
/// Keep flush at the call site, matching the original write_all/flush order.
#[cfg(any(not(target_os = "linux"), test))]
fn write_all_std_counted<W: Write + ?Sized>(
    writer: &mut W,
    mut bytes: &[u8],
    accepted: &mut usize,
) -> std::io::Result<()> {
    *accepted = 0;
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                *accepted += n;
                bytes = &bytes[n..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_all_fd_with_poll(fd: RawFd, bytes: &[u8], timeout: Duration) -> std::io::Result<()> {
    write_all_fd_with_poll_counted(fd, bytes, timeout, &mut 0)
}
#[cfg(target_os = "linux")]
fn write_all_fd_with_poll_counted(
    fd: RawFd,
    bytes: &[u8],
    timeout: Duration,
    accepted: &mut usize,
) -> std::io::Result<()> {
    *accepted = 0;
    let mut deadline = Instant::now() + timeout;
    let mut written_total = 0usize;

    while written_total < bytes.len() {
        match write_once_fd(fd, &bytes[written_total..]) {
            Ok(0) => {}
            Ok(n) => {
                written_total += n;
                *accepted = written_total;
                // A started frame is finished: on EAGAIN wait for the UART
                // to drain and resume. Abandoning it would leave a prefix on
                // the wire and the retry would send the whole frame again.
                // Bounded by the rest of the frame's wire time plus margin.
                let rest = (bytes.len() - written_total) as u64;
                deadline = Instant::now()
                    + timeout.max(UART_PARTIAL_WRITE_RESUME + Duration::from_micros(rest * 100));
                continue;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err),
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "short raw UART tx write: wrote {written_total} of {} bytes",
                    bytes.len()
                ),
            ));
        }

        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().clamp(0, i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!(
                        "short raw UART tx write: wrote {written_total} of {} bytes",
                        bytes.len()
                    ),
                ));
            }
            break;
        }
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn drain_fd_with_timeout(fd: RawFd, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if unsafe { libc::tcdrain(fd) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if simulated_serial_pty() && err.raw_os_error() == Some(libc::EIO) {
            // Renode's PTY backend can report EIO from tcdrain after accepting
            // the complete write. A physical UART must still surface EIO.
            return Ok(());
        }
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out draining raw UART tx",
            ));
        }
    }
}

#[cfg(target_os = "linux")]
fn uart_wire_timeout(len: usize, baud_rate: u32) -> Duration {
    let baud = u64::from(baud_rate.max(1));
    let wire_ms = (len as u64 * 10 * 1_000).div_ceil(baud);
    Duration::from_millis(wire_ms.saturating_add(50).max(100))
}

#[cfg(target_os = "linux")]
fn read_once_fd_with_poll(fd: RawFd, buf: &mut [u8], timeout: Duration) -> std::io::Result<usize> {
    let timeout_ms = timeout.as_millis().clamp(0, i32::MAX as u128) as i32;
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(0);
        }

        let read_len = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if read_len < 0 {
            let err = std::io::Error::last_os_error();
            if simulated_serial_pty() && err.raw_os_error() == Some(libc::EIO) {
                // A Renode PTY briefly reports EIO while its UART backend is
                // between synchronized virtual-time quanta. Treat that as an
                // idle poll instead of tearing down the comms worker.
                return Ok(0);
            }
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(read_len as usize);
    }
}

#[cfg(target_os = "linux")]
fn simulated_serial_pty() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GS_SIMULATED_SERIAL_PTY").ok().as_deref() == Some("1"))
}

#[cfg(test)]
thread_local! {
    /// Every radio TX check refusal on this thread: (gate, an Abort's
    /// FLIGHT_STATE=15).
    static GATE_REFUSALS_FOR_TEST: std::cell::RefCell<Vec<(&'static str, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// Sim/trace only (GS_SIM_TRACE_RELIABLE): which radio TX check held a
/// frame back, at most once per check per 100 ms of simulated (or wall) time.
fn trace_radio_gate_refusal(
    gate: &'static str,
    priority: u8,
    payload: &[u8],
    detail: impl FnOnce() -> String,
) {
    #[cfg(test)]
    GATE_REFUSALS_FOR_TEST.with(|seen| {
        seen.borrow_mut()
            .push((gate, is_abort_flight_state(payload)))
    });
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()) {
        return;
    }
    const GATES: [&str; 5] = [
        "cts",
        "recovery_capacity",
        "control_capacity",
        "ordinary_capacity",
        "wire_quiet",
    ];
    static LAST: [std::sync::atomic::AtomicU64; 5] =
        [const { std::sync::atomic::AtomicU64::new(u64::MAX) }; 5];
    let Some(slot) = GATES.iter().position(|name| *name == gate) else {
        return;
    };
    let now = crate::simulation_clock_ms().unwrap_or_else(unix_now_ms);
    let last = LAST[slot].load(std::sync::atomic::Ordering::Relaxed);
    if last != u64::MAX && now.saturating_sub(last) < 100 {
        return;
    }
    LAST[slot].store(now, std::sync::atomic::Ordering::Relaxed);
    log::info!(
        "full-bay radio gate held side=rocket_comms gate={gate} sim={:?} priority={priority} len={} type={:?}{}",
        crate::simulation_clock_ms(),
        payload.len(),
        serialize::peek_frame_info_unchecked(payload).map(|info| info.envelope.ty),
        detail()
    );
}

fn is_idle_serial_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

fn raw_uart_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GS_RAW_UART_DEBUG").ok().as_deref() == Some("1"))
}

fn unix_now_ms() -> u64 {
    match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as u64,
        Err(_) => 0,
    }
}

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
fn radio_test_wire_with(framed: &[u8], mut admit: impl FnMut(&[u8]) -> bool) -> Option<Vec<u8>> {
    let mut kept = Vec::with_capacity(framed.len());
    let mut at = 0;
    while at < framed.len() {
        let Some(header) = framed.get(at..at + RAW_UART_FRAME_HEADER_SIZE) else {
            break;
        };
        let sync = matches!(
            (header[0], header[1]),
            (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
                | (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        );
        let end = at
            + RAW_UART_FRAME_HEADER_SIZE
            + usize::from(u16::from_le_bytes([header[2], header[3]]));
        if !sync || end > framed.len() {
            break;
        }
        if admit(&framed[at + RAW_UART_FRAME_HEADER_SIZE..end]) {
            kept.extend_from_slice(&framed[at..end]);
        }
        at = end;
    }
    (kept.len() != framed.len()).then_some(kept)
}
/// Writes `framed` to the radio with `write`, minus what the radio test
/// rejects. A rejected frame is lost on the air: on success every byte of
/// `framed` counts as accepted, so pacing, packet contracts and SDK delivery
/// see a frame that was sent and never arrived.
fn write_radio_counted(
    recovery: bool,
    framed: &[u8],
    accepted: &mut usize,
    write: impl FnOnce(&[u8], &mut usize) -> std::io::Result<()>,
) -> std::io::Result<()> {
    write_radio_kept(radio_test_wire(recovery, framed), framed, accepted, write)
}
fn write_radio_kept(
    kept: Option<Vec<u8>>,
    framed: &[u8],
    accepted: &mut usize,
    write: impl FnOnce(&[u8], &mut usize) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Some(kept) = kept else {
        return write(framed, accepted);
    };
    let mut sent = 0;
    let result = if kept.is_empty() {
        Ok(())
    } else {
        write(&kept, &mut sent)
    };
    *accepted = if result.is_ok() {
        framed.len()
    } else {
        sent.min(framed.len())
    };
    result
}

fn build_raw_uart_frame(payload: &[u8]) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    build_link_frame(RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1, payload)
}

fn build_raw_uart_command_frame(payload: &[u8]) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    build_link_frame(RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1, payload)
}

fn build_link_frame(
    sync_0: u8,
    sync_1: u8,
    payload: &[u8],
) -> Result<Vec<u8>, Box<dyn Error + Send + Sync>> {
    let len = payload.len();
    if len == 0 || len > STREAM_PACKET_MAX_SIZE {
        return Err(format!("packet too large to send over framed link: {len} bytes").into());
    }

    let mut framed = Vec::with_capacity(RAW_UART_FRAME_HEADER_SIZE + len);
    framed.push(sync_0);
    framed.push(sync_1);
    framed.extend_from_slice(&(len as u16).to_le_bytes());
    framed.extend_from_slice(payload);
    Ok(framed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RawUartFrameKind {
    Data,
    Command,
    Ascii,
}

#[cfg(any(target_os = "linux", test))]
fn parse_link_frame(payload: &[u8]) -> Option<((u8, u8), &[u8])> {
    if payload.len() < RAW_UART_FRAME_HEADER_SIZE {
        return None;
    }
    let header = match (payload[0], payload[1]) {
        (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        | (RAW_UART_FRAME_SYNC_1, RAW_UART_FRAME_SYNC_0) => {
            (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        }
        (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        | (RAW_UART_COMMAND_SYNC_1, RAW_UART_COMMAND_SYNC_0) => {
            (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        }
        (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1) => {
            (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1)
        }
        _ => return None,
    };
    let len = u16::from_le_bytes([payload[2], payload[3]]) as usize;
    if payload.len() < RAW_UART_FRAME_HEADER_SIZE + len {
        return None;
    }
    Some((
        header,
        &payload[RAW_UART_FRAME_HEADER_SIZE..RAW_UART_FRAME_HEADER_SIZE + len],
    ))
}

fn parse_radio_window_update(payload: &[u8]) -> Option<RadioWindowUpdate> {
    if payload.len() < 7
        || payload[0] != RADIO_SCHED_MAGIC_0
        || payload[1] != RADIO_SCHED_MAGIC_1
        || payload[2] != RADIO_SCHED_VERSION
    {
        return None;
    }
    let kind = match payload[3] {
        0 => RadioWindowKind::DownlinkOpen,
        1 => RadioWindowKind::UplinkOpen,
        _ => return None,
    };
    Some(RadioWindowUpdate {
        kind,
        seq: payload[4],
        credit: payload[5].max(1) as usize,
        turnaround_ms: if payload.len() >= 9 {
            u16::from_le_bytes([payload[7], payload[8]]) as u64
        } else {
            0
        },
        received_at: std::time::Instant::now(),
    })
}

fn drain_raw_uart_buffered_frames(
    rx_buf: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    raw_uart_data_frames: &mut VecDeque<Vec<u8>>,
    raw_uart_data_trailing: &mut VecDeque<usize>,
    radio_window_updates: &mut VecDeque<RadioWindowUpdate>,
    protocol: &SerialProtocol,
) -> TelemetryResult<bool> {
    let mut processed_any = false;
    loop {
        let Some((frame_kind, payload)) = take_raw_uart_framed_payload_with_clock(
            rx_buf,
            wait,
            Instant::now(),
            crate::simulation_clock_ms(),
        )?
        else {
            return Ok(processed_any);
        };
        processed_any = true;
        match frame_kind {
            RawUartFrameKind::Data => {
                note_heard_frame(&payload);
                raw_uart_data_frames.push_back(payload);
                raw_uart_data_trailing.push_back(rx_buf.len());
            }
            RawUartFrameKind::Command => {
                note_heard_frame(&payload);
                if let Some(update) = parse_radio_window_update(&payload) {
                    maybe_log_raw_uart_command_frame(
                        "accepted radio window command frame",
                        &payload,
                        Some(update),
                        protocol,
                    );
                    radio_window_updates.push_back(update);
                } else {
                    maybe_log_raw_uart_command_frame(
                        "rejected raw UART command frame",
                        &payload,
                        None,
                        protocol,
                    );
                }
            }
            RawUartFrameKind::Ascii => {}
        }
    }
}

fn take_raw_uart_framed_payload_with_clock(
    rx_buf: &mut Vec<u8>,
    wait: &mut RawUartFrameWait,
    wall: Instant,
    simulated_ms: Option<u64>,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    if wait.failed_prefix != 0 {
        bound_raw_uart_buffer(rx_buf, &mut wait.failed_prefix);
        if let Some(offset) = raw_uart_recovery_anchor(rx_buf, wait.failed_prefix) {
            discard_raw_uart_prefix(rx_buf, offset, &mut wait.failed_prefix);
            wait.failed_prefix = 0;
            wait.started = None;
        } else if wait.failed_prefix != 0 {
            // Never resynchronize on an apparent sync inside the rejected
            // span: its bytes are payload of a frame that failed its CRC, and
            // a false header there would surface garbage or swallow the next
            // real frame. Wait for a header after the span.
            return Ok(None);
        }
    }
    loop {
        let result = match take_raw_uart_framed_payload_recovering(rx_buf, &mut wait.failed_prefix)
        {
            Ok(result) => result,
            Err(error) => {
                wait.started = None;
                return Err(error);
            }
        };
        if result.is_some() || rx_buf.len() < RAW_UART_FRAME_HEADER_SIZE {
            wait.started = None;
            return Ok(result);
        }
        let frame_len = u16::from_le_bytes([rx_buf[2], rx_buf[3]]) as usize;
        // The parser may have discarded an empty/invalid header. Continue
        // resynchronizing now instead of waiting for another serial read.
        if raw_uart_sync_kind(rx_buf[0], rx_buf[1]).is_none()
            || frame_len == 0
            || frame_len > STREAM_PACKET_MAX_SIZE
            || rx_buf.len() >= RAW_UART_FRAME_HEADER_SIZE + frame_len
        {
            wait.started = None;
            continue;
        }
        let header = rx_buf[..RAW_UART_FRAME_HEADER_SIZE].try_into().unwrap();
        let restart = wait.started.as_ref().is_none_or(|started| {
            started.header != header
                || matches!((simulated_ms, started.simulated_ms),
                (Some(now), Some(before)) if now < before)
        });
        if restart {
            wait.started = Some(RawUartPartialStart {
                header,
                wall,
                simulated_ms,
            });
            return Ok(None);
        }
        let started = wait.started.as_ref().unwrap();
        let elapsed = match (simulated_ms, started.simulated_ms) {
            (Some(now), Some(before)) => Duration::from_millis(now.saturating_sub(before)),
            _ => wall.saturating_duration_since(started.wall),
        };
        if elapsed < wait.timeout {
            return Ok(None);
        }
        maybe_log_raw_uart_parse_issue("expired incomplete raw UART frame", rx_buf);
        // Preserve an intact following frame, including its sync. Never scan
        // inside a valid, unexpired payload for an apparent nested frame.
        discard_raw_uart_prefix(rx_buf, 1, &mut wait.failed_prefix);
        wait.started = None;
    }
}

#[cfg(test)]
fn take_raw_uart_framed_payload(
    rx_buf: &mut Vec<u8>,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    take_raw_uart_framed_payload_recovering(rx_buf, &mut 0)
}

fn discard_raw_uart_prefix(rx_buf: &mut Vec<u8>, count: usize, failed_prefix: &mut usize) {
    rx_buf.drain(..count);
    *failed_prefix = failed_prefix.saturating_sub(count);
}

fn bound_raw_uart_buffer(rx_buf: &mut Vec<u8>, failed_prefix: &mut usize) {
    if rx_buf.len() > RAW_UART_MAX_FRAME_BYTES {
        let drop_len = rx_buf.len() - RAW_UART_MAX_FRAME_BYTES;
        maybe_log_raw_uart_parse_issue(
            "dropping oversized raw UART buffer",
            &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
        );
        discard_raw_uart_prefix(rx_buf, drop_len, failed_prefix);
    }
}

// When the modem last output air from another station (the AV bay's turn):
// virtual ms in simulation, wall ms since AIR_RX_BASE otherwise; 0 = never.
// One direct radio link per station process.
static AIR_RX_VIRTUAL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AIR_RX_WALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AIR_RX_BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
pub(crate) fn note_air_rx_now() {
    AIR_BURSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_any(abort_state_now_ms());
    let base = *AIR_RX_BASE.get_or_init(Instant::now);
    let wall = Instant::now().saturating_duration_since(base).as_millis() as u64 + 1;
    AIR_RX_WALL_MS.store(wall, std::sync::atomic::Ordering::Release);
    AIR_RX_VIRTUAL_MS.store(
        crate::simulation_clock_ms().map_or(0, |ms| ms + 1),
        std::sync::atomic::Ordering::Release,
    );
}
// The heard air that last carried an AV-bay frame: the AIR_RX stamp when the
// frame decoded (port of second-gap-health 1ab9ce2 / 185b3b9). The turn gate
// and the ABORT gap copies (AirBursts) both use this stamp.
static AIR_AV_BAY_WALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AIR_AV_BAY_VIRTUAL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Classifies a heard frame. The station's writes travel in the RR envelope as
/// AV-bay data or commands (kinds 5, 6): station. Other RR kinds (relays to the
/// station, mesh control) are not classified. A plain SDK frame is classified
/// by its SEDSnet source address: the station ("GS"), the RRLS (neither), or an
/// AV-bay board. A plain frame whose header does not decode (compact reference,
/// fragment) is AV-bay air: only the AV bay writes plain frames on the air, and
/// in the cons-b fullnet 60% of RF's bursts carried only those.
fn heard_frame_source(payload: &[u8]) -> Option<rfd_capacity::HeardSource> {
    if let Some(kind) = crate::rrls::kind_of(payload) {
        return matches!(kind, 5 | 6).then_some(rfd_capacity::HeardSource::Station);
    }
    let Ok(info) = serialize::peek_frame_info_unchecked(payload) else {
        return Some(rfd_capacity::HeardSource::AvBay);
    };
    let source = info.envelope.source_address;
    if source == sedsnet::packet::sender_address_u32("GS") {
        Some(rfd_capacity::HeardSource::Station)
    } else if source == sedsnet::packet::sender_address_u32("RRLS") {
        None
    } else {
        Some(rfd_capacity::HeardSource::AvBay)
    }
}
fn note_heard_frame(payload: &[u8]) {
    use std::sync::atomic::Ordering;
    if heard_frame_source(payload) != Some(rfd_capacity::HeardSource::AvBay) {
        return;
    }
    let (wall, virtual_ms) = (
        AIR_RX_WALL_MS.load(Ordering::Acquire),
        AIR_RX_VIRTUAL_MS.load(Ordering::Acquire),
    );
    if wall == 0 {
        return;
    }
    AIR_AV_BAY_WALL_MS.store(wall, Ordering::Release);
    AIR_AV_BAY_VIRTUAL_MS.store(virtual_ms, Ordering::Release);
    AIR_BURSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .note_av_bay();
}
fn last_av_bay_air() -> Option<(Instant, Option<u64>)> {
    use std::sync::atomic::Ordering;
    let wall = AIR_AV_BAY_WALL_MS.load(Ordering::Acquire);
    let base = *AIR_RX_BASE.get()?;
    (wall != 0).then(|| {
        let virtual_ms = AIR_AV_BAY_VIRTUAL_MS.load(Ordering::Acquire);
        (
            base + Duration::from_millis(wall - 1),
            (virtual_ms != 0).then(|| virtual_ms - 1),
        )
    })
}
fn last_air_rx() -> Option<(Instant, Option<u64>)> {
    let wall = AIR_RX_WALL_MS.load(std::sync::atomic::Ordering::Acquire);
    let base = *AIR_RX_BASE.get()?;
    (wall != 0).then(|| {
        let virtual_ms = AIR_RX_VIRTUAL_MS.load(std::sync::atomic::Ordering::Acquire);
        (
            base + Duration::from_millis(wall - 1),
            (virtual_ms != 0).then(|| virtual_ms - 1),
        )
    })
}
/// RR mesh control the station sends at priority 255: HEALTH, READY and the
/// budget/RF-profile control frames (BASE/REVOKE/ACK and paid budget frames).
/// The RR marker gives the mesh kind (rrls.rs HEALTH 0, READY 7, BUDGET_CONTROL 13,
/// RF_PROFILE_CONTROL 14). They take the station's turn gap after the AV
/// bay's air like ordinary frames, held at most MESH_CONTROL_TURN_HOLD_MS.
/// Sent out of turn, the 500 ms HEALTH met RF's burst on air: in the confirm6
/// fullnet 19 of the 34 RF bursts the station lost overlapped a 21-byte
/// HEALTH, two of them the Abort's reply with every AV-bay Abort status
/// (FC shown at 990 and 964 ms instead of about 210 ms).
fn is_mesh_control_frame(bytes: &[u8]) -> bool {
    matches!(crate::rrls::kind_of(bytes), Some(0 | 7 | 13 | 14))
}
/// A station's own RR mesh frames other than mesh control: POSITION 8,
/// SETTINGS 10 (pairing included), HOST_CONTROL 11 (the RRLS's observe
/// refresh and discovery queries) and the primary's STATION_STATE 16. Relayed
/// DOWN/UP data and commands are not.
fn is_station_own_mesh_frame(bytes: &[u8]) -> bool {
    matches!(crate::rrls::kind_of(bytes), Some(8 | 10 | 11 | 16))
}
/// Longest a write of RR mesh control alone waits for the station's turn gap
/// before it goes anyway. RF's turns open a gap every 200 ms, so this only
/// bounds a turn that never comes; the 2 s HEALTH leases (rrls.rs LEASE_MS,
/// budget_negotiation LEASE_MS) then see HEALTH at most 500 + 250 ms apart.
/// With RF silent past TURN_FREE_RUN_SILENCE_MS, or while relaying through
/// the RRLS, the gate is open and nothing is held.
pub(crate) const MESH_CONTROL_TURN_HOLD_MS: u64 = 250;
/// Mesh control takes only a young gap: at most this long after the AV bay's
/// air was last heard. RF's next turn starts 200 ms after its last one began
/// and is heard only once its air packet arrives, so later in an unused gap
/// HEALTH met RF's next burst on air (confirm7b: 15 of 45 lost RF bursts).
pub(crate) const MESH_CONTROL_GAP_WINDOW_MS: u64 = 60;
/// A mesh write is never held for a turn when it carries an SDK ABORT
/// (wrapped as AV-bay or uplink data) and every other frame in it is RR mesh
/// control. A write of mesh control alone takes the turn gap unless
/// `control_may_bypass` (it has waited MESH_CONTROL_TURN_HOLD_MS).
fn mesh_write_bypasses_turn(
    first: &[u8],
    follower: Option<&[u8]>,
    control_may_bypass: bool,
) -> bool {
    let abort = |bytes: &[u8]| {
        matches!(crate::rrls::kind_of(bytes), Some(2 | 5))
            && crate::rrls::payload_unchecked(bytes).is_some_and(is_abort_frame)
    };
    let bypass = |bytes: &[u8]| is_mesh_control_frame(bytes) || abort(bytes);
    bypass(first)
        && follower.is_none_or(bypass)
        && (control_may_bypass || abort(first) || follower.is_some_and(abort))
}
impl UartWriteState {
    /// Whether a write of mesh control alone may now skip the turn gap: it has
    /// waited MESH_CONTROL_TURN_HOLD_MS. Starts the wait on first asking.
    fn mesh_control_may_bypass(
        &mut self,
        first: &[u8],
        follower: Option<&[u8]>,
        wall: Instant,
        clock: Option<u64>,
    ) -> bool {
        if !(is_mesh_control_frame(first) && follower.is_none_or(is_mesh_control_frame)) {
            return false;
        }
        let since = *self.mesh_control_held.get_or_insert((wall, clock));
        let waited = match (since.1, clock) {
            (Some(then), Some(now)) => now.saturating_sub(then),
            _ => wall.saturating_duration_since(since.0).as_millis() as u64,
        };
        waited >= MESH_CONTROL_TURN_HOLD_MS
    }
}
/// An SDK FLIGHT_STATE frame carrying Aborted (15): the Abort's flight-state
/// write. RF latches the Abort from it, so like ABORT it is never held for an
/// air turn.
pub(crate) fn is_abort_flight_state(payload: &[u8]) -> bool {
    serialize::peek_frame_info_unchecked(payload)
        .is_ok_and(|info| info.envelope.ty == crate::telemetry_schema::data_type("FLIGHT_STATE"))
        && serialize::unpack_packet(payload).is_ok_and(|packet| packet.payload() == [15])
}
/// Extra copies of an Abort's FLIGHT_STATE=15 write, ahead of the reliable
/// resend schedule (400 ms): under loss each lost copy otherwise cost RF a
/// whole retry interval (range fullnet: RF first heard it 1.7 s after the
/// press). The write itself bypasses the air turn, as ABORT does; the copies,
/// due 110 and 220 ms after it, take the station's next gap after RF's air.
/// Sent blind they would land inside RF's burst about half the time (RF holds
/// the air for up to about 108 ms of each 200 ms turn), where RF cannot hear
/// them and the station cannot hear RF; in the gap the first copy reaches RF
/// within 110 + 138 ms whatever the write's phase. They stop once RF, FC and
/// PB all show the Abort; there is no further repetition.
pub(crate) const ABORT_STATE_COPY_OFFSETS_MS: [u64; 2] = [110, 220];
#[derive(Default)]
pub(crate) struct AbortStateBurst {
    copies: Vec<(u64, Vec<u8>)>,
    last: Option<u64>,
    /// The last FLIGHT_STATE=15 frame written (packet ID, bytes): what an
    /// ABORT gap copy carries while the station's own write is owed.
    frame: Option<(u64, Vec<u8>)>,
}
impl AbortStateBurst {
    /// A FLIGHT_STATE=15 write went out: schedule its copies (once per packet).
    pub(crate) fn note_written(&mut self, now_ms: u64, payload: &[u8]) -> bool {
        if !is_abort_flight_state(payload) {
            return false;
        }
        let Ok(packet) = serialize::unpack_packet(payload) else {
            return false;
        };
        let id = packet.packet_id();
        self.frame = Some((id, payload.to_vec()));
        if self.last == Some(id) {
            return false;
        }
        self.last = Some(id);
        self.copies = ABORT_STATE_COPY_OFFSETS_MS
            .iter()
            .map(|at| (now_ms + at, payload.to_vec()))
            .collect();
        AV_BAY_ABORT_SHOWN.store(0, std::sync::atomic::Ordering::Release);
        true
    }
    /// The next copy that is due, unless the AV bay already shows the Abort.
    pub(crate) fn take_due(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if AV_BAY_ABORT_SHOWN.load(std::sync::atomic::Ordering::Acquire) & 0b111 == 0b111 {
            self.copies.clear();
            return None;
        }
        let index = self.copies.iter().position(|(at, _)| *at <= now_ms)?;
        Some(self.copies.remove(index).1)
    }
}
static ABORT_STATE_BURST: std::sync::Mutex<Option<AbortStateBurst>> = std::sync::Mutex::new(None);
/// The station's own Aborted FLIGHT_STATE write (its packet ID, from
/// own_network_variable) while it is owed: pending in the SDK, or an AV-bay
/// board does not read Aborted yet. Every ABORT gap copy carries it in the
/// same write (R2-range: RF and PB, which take an Abort only from
/// FLIGHT_STATE, waited 3.3 s for it while ABORT copies kept going).
static ABORT_GAP_FLIGHT_STATE: std::sync::Mutex<Option<u64>> = std::sync::Mutex::new(None);
/// Set by the operator Abort re-send while the station's Aborted FLIGHT_STATE
/// is owed; None when every AV-bay board reads Aborted, or on Reset.
pub(crate) fn set_abort_gap_flight_state(own_write: Option<u64>) {
    *ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = own_write;
}
#[cfg(test)]
pub(crate) fn abort_gap_flight_state_for_test() -> Option<u64> {
    *ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// The FLIGHT_STATE=15 frame an ABORT gap copy carries now, if any: the last
/// one written, only when it is the station's owed own write.
fn abort_gap_flight_state_frame() -> Option<Vec<u8>> {
    let owed = (*ABORT_GAP_FLIGHT_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner))?;
    ABORT_STATE_BURST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|burst| burst.frame.as_ref())
        .filter(|(id, _)| *id == owed)
        .map(|(_, bytes)| bytes.clone())
}
/// Set while the radio writer sends one of those copies (one station radio
/// writer per process).
static SENDING_ABORT_STATE_COPY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// RF, FC and PB (board_abort BOARDS 0..2) that show the Abort since the last
/// FLIGHT_STATE=15 write.
static AV_BAY_ABORT_SHOWN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
pub(crate) fn note_board_abort_shown(index: usize) {
    if index < 8 {
        AV_BAY_ABORT_SHOWN.fetch_or(1 << index, std::sync::atomic::Ordering::AcqRel);
    }
}
fn abort_state_now_ms() -> u64 {
    crate::simulation_clock_ms().unwrap_or_else(unix_now_ms)
}
/// How one write of an Abort-critical frame (ABORT, the Abort's
/// FLIGHT_STATE=15) is admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AbortWrite {
    /// Bypass the air turn.
    Now,
    /// Take the station's gap: the turn gate is open for it now.
    InGap,
    /// Refuse for now (the writer retries on its next pass).
    Hold,
}
/// After an operator Abort, the station's AV-bay readback queries
/// (board_recovery/abort_confirm.rs poll_av_bay) are Abort-critical: a
/// BOARD_RECOVERY_REQUEST then takes the turn gap with the critical airtime
/// loan instead of the command lane's control-capacity hold. In the T30
/// fullnet that hold kept them back while the AV-bay boards' own Abort status
/// pushes had all been lost, and FC was shown Aborted 11.7 s late. They still
/// wait for the gap, and the ABORT gap copies go first (service_transmit).
static ABORT_READBACK_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(crate) fn set_abort_readback_active(active: bool) {
    ABORT_READBACK_ACTIVE.store(active, std::sync::atomic::Ordering::Release);
}
pub(crate) fn abort_readback_active() -> bool {
    ABORT_READBACK_ACTIVE.load(std::sync::atomic::Ordering::Acquire)
}
/// An SDK BOARD_RECOVERY_REQUEST while the Abort readback runs.
fn abort_readback_query(sdk_payload: &[u8]) -> bool {
    abort_readback_active()
        && serialize::peek_frame_info_unchecked(sdk_payload).is_ok_and(|info| {
            info.envelope.ty == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
        })
}
/// When the station last heard any air, and air that carried an AV-bay frame
/// (station clock ms; the latter is the same stamp the turn gate uses).
#[derive(Default)]
pub(crate) struct AirBursts {
    last_any: Option<u64>,
    last_av: Option<u64>,
}
impl AirBursts {
    pub(crate) fn note_any(&mut self, now_ms: u64) {
        self.last_any = Some(now_ms);
    }
    /// The frame just decoded was the AV bay's: it ended with the last heard air.
    pub(crate) fn note_av_bay(&mut self) {
        self.last_av = self.last_any;
    }
    /// The station's young gap after an AV-bay burst it heard: quiet air for the
    /// gate's quiet time (`quiet_ms`, 3 x S6 = 30 ms on the shipped profile; any
    /// heard air counts), and the AV bay's air heard at most
    /// MESH_CONTROL_GAP_WINDOW_MS ago.
    pub(crate) fn young_heard_gap(&self, now_ms: u64, quiet_ms: u64) -> bool {
        let (Some(any), Some(av)) = (self.last_any, self.last_av) else {
            return false;
        };
        now_ms.saturating_sub(any) >= quiet_ms
            && now_ms.saturating_sub(av) <= MESH_CONTROL_GAP_WINDOW_MS
    }
}
static AIR_BURSTS: std::sync::Mutex<AirBursts> = std::sync::Mutex::new(AirBursts {
    last_any: None,
    last_av: None,
});
/// An Abort's ABORT goes again in every young gap after an RF burst the
/// station heard, until every ABORT owner has acknowledged it or this window
/// ends (the SDK's own 4.8 s reliable window). FC latches only on ABORT; with
/// copies only on the SDK's 400 ms timer, each waiting for a heard gap, the
/// 30% loss R30 fullnet sent them 0.5-1.1 s apart and FC showed the Abort at
/// 2709 ms after four copies were lost. Gaps are never predicted: RF opens a
/// turn when traffic arrives, so a predicted gap met RF's air in 13-15% of
/// windows on the range traces.
pub(crate) const ABORT_GAP_COPY_WINDOW_MS: u64 = 4_800;
/// One copy per heard gap (RF's turns are 200 ms apart).
pub(crate) const ABORT_GAP_COPY_MIN_SPACING_MS: u64 = 150;
#[derive(Default)]
pub(crate) struct AbortGapCopies {
    current: Option<(u64, Vec<u8>, u64)>,
    last_copy: Option<u64>,
}
impl AbortGapCopies {
    /// The first write of an ABORT packet: copies of it follow.
    pub(crate) fn note_written(&mut self, id: u64, payload: &[u8], now_ms: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|(held, _, _)| *held == id)
        {
            return;
        }
        self.current = Some((id, payload.to_vec(), now_ms));
        self.last_copy = Some(now_ms);
    }
    /// The copy to write now, if one is due: in a young heard gap not yet
    /// used by a copy.
    pub(crate) fn take_due(&mut self, now_ms: u64, heard_gap: bool) -> Option<Vec<u8>> {
        let (_, bytes, first) = self.current.as_ref()?;
        if now_ms.saturating_sub(*first) >= ABORT_GAP_COPY_WINDOW_MS {
            self.current = None;
            return None;
        }
        if !heard_gap
            || self
                .last_copy
                .is_some_and(|last| now_ms.saturating_sub(last) < ABORT_GAP_COPY_MIN_SPACING_MS)
        {
            return None;
        }
        self.last_copy = Some(now_ms);
        Some(bytes.clone())
    }
    /// The SDK no longer holds the packet: every owner acknowledged it.
    pub(crate) fn retire_unless(&mut self, still_pending: impl Fn(u64) -> bool) {
        if self
            .current
            .as_ref()
            .is_some_and(|(id, _, _)| !still_pending(*id))
        {
            self.current = None;
        }
    }
    /// The SDK's own re-send of `id` waits while a copy left in this turn.
    fn copied_recently(&self, id: u64, now_ms: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(held, _, _)| *held == id)
            && self
                .last_copy
                .is_some_and(|last| now_ms.saturating_sub(last) < ABORT_GAP_COPY_MIN_SPACING_MS)
    }
    fn active(&self) -> Option<u64> {
        self.current.as_ref().map(|(id, _, _)| *id)
    }
}
static ABORT_GAP_COPIES: std::sync::Mutex<Option<AbortGapCopies>> = std::sync::Mutex::new(None);
/// Set while the radio writer sends an ABORT gap copy.
static SENDING_ABORT_GAP_COPY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// The station router's view: drop the copies once the ABORT is no longer
/// pending (all owners acknowledged, or the SDK gave up). Cheap when idle.
pub(crate) fn retire_abort_gap_copies(router: &sedsnet::router::Router) {
    let mut guard = ABORT_GAP_COPIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(copies) = guard.as_mut() else { return };
    let Some(id) = copies.active() else { return };
    let pending = router
        .export_reliable_pending_stats()
        .iter()
        .any(|row| row.packet_id == id);
    copies.retire_unless(|_| pending);
}
/// A re-send taking the station's gap starts a random 0..=this many ms into
/// it, so successive re-sends never sit at one phase of RF's turn. The gap
/// is about 62 ms and the write must end before RF's next burst.
pub(crate) const ABORT_RESEND_GAP_JITTER_MS: u64 = 20;
/// With no turns (RF silent or gone, or relaying), a re-send leaves on the
/// SDK's 400 ms timer plus a random 0..=this many ms.
pub(crate) const ABORT_RESEND_FREE_JITTER_MS: u64 = 40;
/// The first write of an Abort-critical packet goes at once, out of turn: it
/// is never held. Its re-sends (the SDK's 400 ms retries, the same packet)
/// went out of turn too, so a press that landed in RF's burst put every copy
/// in RF's burst (400 ms is two turns): range4 lost all 6 copies of one
/// Abort, and the FC status those copies hit 4 times. A re-send now takes
/// the station's gap after RF's air, at a random offset into it; with no
/// turns it leaves after a small random delay instead, so it never waits on
/// a turn that does not exist.
#[derive(Default)]
pub(crate) struct AbortCopies {
    written: VecDeque<u64>,
    /// The re-send now waiting and when it may leave.
    hold: Option<(u64, u64)>,
}
impl AbortCopies {
    /// `turns`: the station is taking turns with RF now. `gap_open`: the turn
    /// gate would admit an ordinary write now. `draw(n)`: random in 0..n.
    pub(crate) fn decide(
        &mut self,
        id: u64,
        now_ms: u64,
        turns: bool,
        gap_open: bool,
        draw: impl FnOnce(u64) -> u64,
    ) -> AbortWrite {
        if !self.written.contains(&id) {
            return AbortWrite::Now;
        }
        if turns && !gap_open {
            // Jitter afresh in the next gap.
            self.hold = None;
            return AbortWrite::Hold;
        }
        let limit = if turns {
            ABORT_RESEND_GAP_JITTER_MS
        } else {
            ABORT_RESEND_FREE_JITTER_MS
        };
        let until = match self.hold {
            Some((held, at)) if held == id => at,
            _ => {
                let at = now_ms + draw(limit + 1).min(limit);
                self.hold = Some((id, at));
                at
            }
        };
        if now_ms < until {
            AbortWrite::Hold
        } else if turns {
            AbortWrite::InGap
        } else {
            AbortWrite::Now
        }
    }
    pub(crate) fn note_written(&mut self, id: u64) {
        if !self.written.contains(&id) {
            self.written.push_back(id);
            if self.written.len() > 32 {
                self.written.pop_front();
            }
        }
        if self.hold.is_some_and(|(held, _)| held == id) {
            self.hold = None;
        }
    }
}
static ABORT_COPIES: std::sync::Mutex<Option<AbortCopies>> = std::sync::Mutex::new(None);
/// Random in 0..n for the re-send jitter.
fn abort_jitter_draw(n: u64) -> u64 {
    static STATE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut x = STATE.load(std::sync::atomic::Ordering::Relaxed);
    if x == 0 {
        x = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0x9e37_79b9, |d| d.as_nanos() as u64)
            | 1;
    }
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    STATE.store(x, std::sync::atomic::Ordering::Relaxed);
    x % n.max(1)
}
/// The SDK packet an Abort-critical write carries (ABORT, or the Abort's
/// FLIGHT_STATE=15 other than a scheduled early copy), if this is one.
fn abort_critical_id(payload: &[u8]) -> Option<u64> {
    if SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let critical = is_abort_frame(payload)
        || (is_abort_flight_state(payload)
            && !SENDING_ABORT_STATE_COPY.load(std::sync::atomic::Ordering::Acquire));
    critical
        .then(|| {
            serialize::unpack_packet(payload)
                .ok()
                .map(|packet| packet.packet_id())
        })
        .flatten()
}
impl UartWriteState {
    /// A new Abort on this link: an Abort-critical write whose packet this
    /// link has not yet written. It is never held by a pacing model (the
    /// modem packet gap, the air-share debt or the control loans of earlier
    /// writes, all on clocks a host stall inflates); only bytes still on the
    /// wire (and CTS) make it wait. Its own air is still charged, so the
    /// frames after it pay for it. Re-sends on this link keep their pacing
    /// and AbortCopies policy.
    fn new_abort_write(&self, payload: &[u8]) -> bool {
        abort_critical_id(payload).is_some_and(|id| !self.abort_written.contains(&id))
    }
    fn note_abort_critical_written(&mut self, payload: &[u8]) {
        let Some(id) = abort_critical_id(payload) else {
            return;
        };
        if !self.abort_written.contains(&id) {
            self.abort_written.push_back(id);
            if self.abort_written.len() > 32 {
                self.abort_written.pop_front();
            }
        }
    }
}
impl UartComms {
    /// No ABORT gap copies on an RRLS link or while the primary relays.
    fn relay_link_state(&self, state: &UartWriteState) -> bool {
        state.relay_link || crate::rrls::primary_relaying()
    }
}
impl UartWriteState {
    /// Brings the turn gate up to date for `payload` and decides whether it
    /// bypasses the turn: Some(bypass), or None while an Abort-critical
    /// re-send is held (AbortCopies).
    fn sync_turn_for(&mut self, payload: &[u8]) -> Option<bool> {
        self.sync_turn(false, true);
        if SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire) {
            // Sent only in a young heard gap: never held for a turn.
            self.sync_turn(true, true);
            return Some(true);
        }
        let Some(id) = abort_critical_id(payload) else {
            return Some(false);
        };
        // This link's first write of the packet goes at once. AbortCopies and
        // the gap copies are process-wide: another link that already carried
        // the same Abort must not turn this link's first copy into a re-send.
        if self.new_abort_write(payload) {
            self.sync_turn(true, true);
            return Some(true);
        }
        if ABORT_GAP_COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|copies| copies.copied_recently(id, abort_state_now_ms()))
        {
            return None;
        }
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        let (turns, gap_open) = self
            .radio_capacity
            .as_ref()
            .filter(|cap| cap.turn_gated())
            .map_or((false, true), |cap| {
                (
                    cap.turn_taking_now(wall, clock),
                    cap.turn_gap_open(wall, clock),
                )
            });
        let decision = ABORT_COPIES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Default::default)
            .decide(id, abort_state_now_ms(), turns, gap_open, abort_jitter_draw);
        match decision {
            AbortWrite::Now => {
                self.sync_turn(true, true);
                Some(true)
            }
            AbortWrite::InGap => Some(false),
            AbortWrite::Hold => None,
        }
    }
}
/// A command pair is never held for a turn when it carries an ABORT.
fn command_pair_bypasses_turn(frames: &[(u8, &[u8])]) -> bool {
    frames.iter().any(|(_, payload)| is_abort_frame(payload))
}
/// An SDK ABORT frame (manual or automatic), whatever its framing.
fn is_abort_frame(payload: &[u8]) -> bool {
    is_sdk_abort_frame(payload)
}

/// The SDK type of a frame a router put on a side: canonical, side-transport
/// full or compact, or a chunk. One peeker learns the header templates and
/// chunk transfers from the frames it is shown (sedsnet::side_peek).
pub(crate) fn sdk_frame_type(payload: &[u8]) -> Option<sedsnet::config::DataType> {
    static PEEKER: std::sync::Mutex<Option<sedsnet::side_peek::SideFramePeeker>> =
        std::sync::Mutex::new(None);
    PEEKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_or_insert_with(|| sedsnet::side_peek::SideFramePeeker::new(true))
        .peek(payload)
        .map(|info| info.ty)
}

/// An SDK ABORT, whatever its framing: an ABORT wrapped as a side-transport
/// frame must never lose its priority if the framing changes.
pub(crate) fn is_sdk_abort_frame(payload: &[u8]) -> bool {
    sdk_frame_type(payload) == Some(crate::telemetry_schema::data_type("ABORT"))
}

fn raw_uart_requires_inner_crc(kind: RawUartFrameKind, body: &[u8]) -> bool {
    // Native SDK packets have no SDT magic. Recognize their envelope without
    // trusting it, then require integrity before consuming the UART length.
    // Unrecognized opaque payloads retain the legacy framing contract.
    (kind == RawUartFrameKind::Data
        && (sedsnet::side_peek::is_side_transport_frame(body)
            || serialize::peek_frame_info_unchecked(body).is_ok()))
        || (matches!(kind, RawUartFrameKind::Data | RawUartFrameKind::Command)
            && crate::rrls::is_envelope(body))
}
fn raw_uart_inner_crc_valid(body: &[u8]) -> bool {
    if crate::rrls::is_envelope(body) {
        return crate::rrls::envelope_valid(body);
    }
    body.len() >= 8
        && crc32fast::hash(&body[..body.len() - 4])
            == u32::from_le_bytes(body[body.len() - 4..].try_into().unwrap())
}

#[cfg(test)]
mod native_uart_integrity_tests {
    use super::*;
    use std::sync::Arc;

    fn native_heartbeat(timestamp: u64) -> Vec<u8> {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            timestamp,
            Arc::from([]),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&packet).to_vec();
        assert!(!sedsnet::side_peek::is_side_transport_frame(&bytes));
        assert_eq!(
            serialize::unpack_packet(&bytes).unwrap().timestamp(),
            timestamp
        );
        bytes
    }

    #[test]
    fn native_crc_rejection_preserves_following_frame_inside_damaged_uart_length() {
        let first = native_heartbeat(41);
        let following = native_heartbeat(42);
        let following_frame = build_raw_uart_frame(&following).unwrap();
        let mut stream = build_raw_uart_frame(&first).unwrap();
        // The corrupt outer length incorrectly claims both packets as one.
        let damaged_length = u16::try_from(first.len() + following_frame.len()).unwrap();
        stream[2..4].copy_from_slice(&damaged_length.to_le_bytes());
        stream.extend_from_slice(&following_frame);
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        assert!(
            matches!(
                take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0)),
                Err(TelemetryError::Unpack(_))
            ),
            "corrupt native length must be rejected before consuming the next frame"
        );
        let (kind, recovered) =
            take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0))
                .unwrap()
                .expect("following CRC-valid frame must recover without a timeout");
        assert!(matches!(kind, RawUartFrameKind::Data));
        assert_eq!(recovered, following);
        assert_eq!(
            serialize::unpack_packet(&recovered).unwrap().timestamp(),
            42
        );
        assert!(stream.is_empty());
    }

    /// One corrupted RR relay frame whose payload happens to contain a
    /// UART sync and short length. Before the fix the parser resynchronized
    /// inside the rejected span: it delivered the fake inner bytes as a frame
    /// (or rejected them again as another CRC mismatch) instead of skipping to
    /// the next real frame.
    #[test]
    fn rejected_rr_span_is_never_reparsed_for_a_false_sync() {
        let mut body = crate::rrls::encode(5, &[9, 9, 0xA5, 0x5A, 0x04, 0x00, 1, 2, 3, 4, 9, 9]);
        let n = body.len() - 4;
        for (b, damage) in body[n..].iter_mut().zip(0xDEAD_BEEFu32.to_le_bytes()) {
            *b ^= damage; // damaged CRC
        }
        let mut stream = build_raw_uart_frame(&body).unwrap();
        let following = native_heartbeat(43);
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        assert!(matches!(
            take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(0)),
            Err(TelemetryError::Unpack("raw UART RR crc32 mismatch"))
        ));
        // Nothing beyond the rejected span has arrived yet.
        for ms in 1..4 {
            let got =
                take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(ms));
            assert!(
                matches!(got, Ok(None)),
                "false inner frame surfaced: {got:?}"
            );
        }
        stream.extend_from_slice(&build_raw_uart_frame(&following).unwrap());
        let (_, recovered) =
            take_raw_uart_framed_payload_with_clock(&mut stream, &mut wait, now, Some(5))
                .unwrap()
                .expect("the next real frame is taken");
        assert_eq!(recovered, following);
        assert!(stream.is_empty());
    }

    #[test]
    fn valid_native_payload_can_contain_an_entire_other_uart_frame() {
        let nested = build_raw_uart_frame(&native_heartbeat(44)).unwrap();
        let mut payload = vec![0u8; 24 * 4];
        assert!(24 + nested.len() <= payload.len());
        payload[24..24 + nested.len()].copy_from_slice(&nested);
        let packet = Packet::new(
            crate::telemetry_schema::data_type("BOARD_HEALTH"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            45,
            Arc::from(payload),
        )
        .unwrap();
        let wire = serialize::pack_packet(&packet).to_vec();
        assert_eq!(serialize::unpack_packet(&wire).unwrap().timestamp(), 45);
        let framed = build_raw_uart_frame(&wire).unwrap();
        let nested_at = framed
            .windows(nested.len())
            .position(|bytes| bytes == nested)
            .unwrap();
        let split = nested_at + nested.len();
        assert!(split < framed.len());
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        let mut received = framed[..split].to_vec();
        assert!(
            take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(100),)
                .unwrap()
                .is_none()
        );
        assert_eq!(received, framed[..split]);
        received.extend_from_slice(&framed[split..]);
        let (_, actual) =
            take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(101))
                .unwrap()
                .unwrap();
        assert_eq!(actual, wire);
        assert!(received.is_empty());
    }

    #[test]
    fn native_crc_corruption_does_not_lose_the_next_independent_packet() {
        let mut corrupt = native_heartbeat(46);
        let crc = corrupt.len() - 1;
        corrupt[crc] ^= 1;
        let next = native_heartbeat(47);
        let mut received = build_raw_uart_frame(&corrupt).unwrap();
        received.extend_from_slice(&build_raw_uart_frame(&next).unwrap());
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        assert!(matches!(
            take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(0),),
            Err(TelemetryError::Unpack("raw UART native crc32 mismatch"))
        ));
        let (_, actual) =
            take_raw_uart_framed_payload_with_clock(&mut received, &mut wait, now, Some(0))
                .unwrap()
                .unwrap();
        assert_eq!(actual, next);
        assert!(received.is_empty());
    }

    #[test]
    fn partial_native_producer_interleaving_rejects_corruption_and_recovers_each_retry() {
        // Model an asynchronous radio burst boundary inside one UART frame,
        // then another producer's complete frame. This is deliberate byte
        // corruption, not a claim about the proprietary modem's MAC behavior.
        crate::telemetry_schema::initialize().unwrap();
        let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
        let packet = |sender, stamp| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type("HEARTBEAT"),
                    &[endpoint],
                    sender,
                    stamp,
                    Arc::from([]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let a = packet("RF", 51);
        let b = packet("RRLS", 52);
        let c = packet("GS", 53);
        let a_frame = build_raw_uart_frame(&a).unwrap();
        let b_frame = build_raw_uart_frame(&b).unwrap();
        let c_frame = build_raw_uart_frame(&c).unwrap();
        let split = RAW_UART_FRAME_HEADER_SIZE + a.len() / 2;
        let stream = [
            &a_frame[..split],
            &b_frame,
            &a_frame[split..],
            &c_frame,
            &a_frame,
            &b_frame,
        ]
        .concat();
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = received.clone();
        let receiver = Router::new(sedsnet::router::RouterConfig::new([
            sedsnet::router::EndpointHandler::new_packet_handler(endpoint, move |p| {
                sink.lock().unwrap().push(p.timestamp());
                Ok(())
            }),
        ]));
        let side = receiver.add_side_packed("shared UART", |_| Ok(()));
        let now = Instant::now();
        let mut buffer = Vec::new();
        let mut wait = RawUartFrameWait::default();
        let mut rejected = 0;
        for chunk in stream.chunks(7) {
            buffer.extend_from_slice(chunk);
            loop {
                match take_raw_uart_framed_payload_with_clock(&mut buffer, &mut wait, now, Some(0))
                {
                    Ok(Some((RawUartFrameKind::Data, bytes))) => {
                        match receiver.rx_packed_from_side(&bytes, side) {
                            Ok(()) => {}
                            // Interleaving may damage the native header itself
                            // beyond recognition by the outer UART classifier.
                            // The actual SDK must still reject those bytes.
                            Err(TelemetryError::Unpack("crc32 mismatch")) => rejected += 1,
                            Err(error) => panic!("unexpected SDK rejection: {error:?}"),
                        }
                    }
                    Ok(Some(_)) => panic!("unexpected command frame"),
                    Ok(None) => break,
                    Err(_) => rejected += 1,
                }
            }
        }
        assert!(rejected >= 1, "interleaved first frame must be rejected");
        assert!(buffer.is_empty());
        let mut delivered = received.lock().unwrap().clone();
        // Depending on the wire header length, B may survive the damaged
        // span immediately or arrive on its retry. These independent senders
        // have no cross-producer ordering contract, but none may be lost or
        // delivered twice.
        delivered.sort_unstable();
        assert_eq!(
            delivered,
            [51, 52, 53],
            "each original producer must arrive exactly once without a timeout"
        );
    }
}

// Only known-rejected bytes permit lookahead. A complete CRC-valid SDK/RR frame
// can restore framing inside that span. The first candidate outside the span
// is handled normally, even when incomplete: never inspect its payload for a
// nested frame. Unexpired ordinary frames never enter this recovery path.
fn raw_uart_recovery_anchor(rx_buf: &[u8], failed_prefix: usize) -> Option<usize> {
    let mut crc_budget = RAW_UART_RECOVERY_CRC_BUDGET_BYTES;
    let scan_len = rx_buf.len().min(RAW_UART_MAX_FRAME_BYTES);
    for offset in 0..scan_len.saturating_sub(RAW_UART_FRAME_HEADER_SIZE - 1) {
        let Some(kind) = raw_uart_sync_kind(rx_buf[offset], rx_buf[offset + 1]) else {
            continue;
        };
        let len = u16::from_le_bytes([rx_buf[offset + 2], rx_buf[offset + 3]]) as usize;
        if len == 0 || len > STREAM_PACKET_MAX_SIZE {
            continue;
        }
        if offset >= failed_prefix {
            return Some(offset);
        }
        let end = offset + RAW_UART_FRAME_HEADER_SIZE + len;
        if !matches!(kind, RawUartFrameKind::Data | RawUartFrameKind::Command)
            || len < 8
            || end > rx_buf.len()
            || len > crc_budget
        {
            continue;
        }
        crc_budget -= len;
        let body = &rx_buf[offset + RAW_UART_FRAME_HEADER_SIZE..end];
        if raw_uart_requires_inner_crc(kind, body) && raw_uart_inner_crc_valid(body) {
            return Some(offset);
        }
    }
    None
}

fn take_raw_uart_framed_payload_recovering(
    rx_buf: &mut Vec<u8>,
    failed_prefix: &mut usize,
) -> TelemetryResult<Option<(RawUartFrameKind, Vec<u8>)>> {
    bound_raw_uart_buffer(rx_buf, failed_prefix);

    let sync_pos = rx_buf
        .windows(2)
        .position(|pair| raw_uart_sync_kind(pair[0], pair[1]).is_some());
    match sync_pos {
        Some(0) => {}
        Some(pos) => {
            maybe_log_raw_uart_parse_issue(
                "dropping bytes before raw UART frame sync",
                &rx_buf[..pos.min(RAW_UART_DEBUG_PREVIEW_BYTES)],
            );
            discard_raw_uart_prefix(rx_buf, pos, failed_prefix);
        }
        None => {
            if !rx_buf.is_empty() {
                maybe_log_raw_uart_parse_issue(
                    "raw UART waiting for frame sync",
                    &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
                );
                let keep = usize::from(rx_buf.last().copied().is_some_and(is_raw_uart_sync_byte));
                let drop_len = rx_buf.len().saturating_sub(keep);
                if drop_len > 0 {
                    discard_raw_uart_prefix(rx_buf, drop_len, failed_prefix);
                }
            }
            return Ok(None);
        }
    }

    if rx_buf.len() < RAW_UART_FRAME_HEADER_SIZE {
        return Ok(None);
    }

    let frame_len = u16::from_le_bytes([rx_buf[2], rx_buf[3]]) as usize;
    if frame_len == 0 {
        maybe_log_raw_uart_parse_issue(
            "ignoring empty raw UART frame",
            &rx_buf[..RAW_UART_FRAME_HEADER_SIZE],
        );
        discard_raw_uart_prefix(rx_buf, RAW_UART_FRAME_HEADER_SIZE, failed_prefix);
        return Ok(None);
    }

    if frame_len > STREAM_PACKET_MAX_SIZE {
        maybe_log_raw_uart_parse_issue(
            &format!("invalid raw UART frame length: {frame_len}"),
            &rx_buf[..rx_buf.len().min(RAW_UART_DEBUG_PREVIEW_BYTES)],
        );
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        return Ok(None);
    }

    let total_len = RAW_UART_FRAME_HEADER_SIZE + frame_len;
    if rx_buf.len() < total_len {
        return Ok(None);
    }

    let Some(frame_kind) = raw_uart_sync_kind(rx_buf[0], rx_buf[1]) else {
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        return Ok(None);
    };
    let body = &rx_buf[RAW_UART_FRAME_HEADER_SIZE..total_len];
    if raw_uart_requires_inner_crc(frame_kind, body) && !raw_uart_inner_crc_valid(body) {
        // A damaged length may include the next frame's sync. Reject the
        // checksum before consuming that frame, preserving bytes for resync.
        let error = if sedsnet::side_peek::is_side_transport_frame(body) {
            "raw UART SDT crc32 mismatch"
        } else if crate::rrls::is_envelope(body) {
            "raw UART RR crc32 mismatch"
        } else {
            "raw UART native crc32 mismatch"
        };
        discard_raw_uart_prefix(rx_buf, 1, failed_prefix);
        *failed_prefix = total_len - 1;
        link_quality::crc_failure();
        return Err(TelemetryError::Unpack(error));
    }
    let payload = body.to_vec();
    discard_raw_uart_prefix(rx_buf, total_len, failed_prefix);
    *failed_prefix = 0;
    link_quality::good_frame();
    Ok(Some((frame_kind, payload)))
}

fn raw_uart_sync_kind(first: u8, second: u8) -> Option<RawUartFrameKind> {
    match (first, second) {
        (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
        | (RAW_UART_FRAME_SYNC_1, RAW_UART_FRAME_SYNC_0) => Some(RawUartFrameKind::Data),
        (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        | (RAW_UART_COMMAND_SYNC_1, RAW_UART_COMMAND_SYNC_0) => Some(RawUartFrameKind::Command),
        (RAW_UART_ASCII_SYNC_0, RAW_UART_ASCII_SYNC_1) => Some(RawUartFrameKind::Ascii),
        _ => None,
    }
}

fn is_raw_uart_sync_byte(byte: u8) -> bool {
    matches!(
        byte,
        RAW_UART_FRAME_SYNC_0
            | RAW_UART_FRAME_SYNC_1
            | RAW_UART_COMMAND_SYNC_0
            | RAW_UART_COMMAND_SYNC_1
            | RAW_UART_ASCII_SYNC_0
    )
}

fn maybe_log_raw_uart_rx(bytes: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart rx {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_tx(bytes: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart tx {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_read_outcome(
    context: &str,
    buffered_len: usize,
    read_len: Option<usize>,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 200 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    match read_len {
        Some(n) => eprintln!("{context}: n={n} buffered={buffered_len}"),
        None => eprintln!("{context}: buffered={buffered_len}"),
    }
}

fn maybe_log_raw_uart_read_error(
    err: &std::io::Error,
    buffered_len: usize,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!("raw_uart read error: {err}; buffered={buffered_len}");
}

fn maybe_log_raw_uart_parse_issue(context: &str, bytes: &[u8]) {
    if !raw_uart_debug_enabled() {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 500 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "{context}; buffered {} bytes: {}",
        bytes.len(),
        hex_preview(bytes, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_buffer_state(rx_buf: &[u8], context: &str, protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now_ms = unix_now_ms();
    let last = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now_ms.saturating_sub(last) < 1_000 {
        return;
    }
    LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "raw_uart {context}: buffered={} preview={}",
        rx_buf.len(),
        hex_preview(rx_buf, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_decoded(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart decoded {} bytes: {}",
        payload.len(),
        hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_command_frame(
    context: &str,
    payload: &[u8],
    update: Option<RadioWindowUpdate>,
    protocol: &SerialProtocol,
) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    match update {
        Some(update) => eprintln!(
            "{context}: kind={:?} seq={} credit={} payload={}",
            update.kind,
            update.seq,
            update.credit,
            hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
        ),
        None => eprintln!(
            "{context}: payload={}",
            hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
        ),
    }
}

fn maybe_log_raw_uart_router_queue_before(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!(
        "raw_uart queueing {} bytes to router: {}",
        payload.len(),
        hex_preview(payload, RAW_UART_DEBUG_PREVIEW_BYTES)
    );
}

fn maybe_log_raw_uart_router_queue_after(payload: &[u8], protocol: &SerialProtocol) {
    if !raw_uart_debug_enabled() || !matches!(protocol, SerialProtocol::RawUart) {
        return;
    }
    eprintln!("raw_uart router accepted {} bytes", payload.len());
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
struct I2cMailboxSlot {
    kind: u8,
    flags: u8,
    transfer_id: u16,
    offset: u32,
    total_len: u32,
    data: Vec<u8>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct I2cRxAssembly {
    kind: u8,
    transfer_id: u16,
    total_len: usize,
    next_offset: usize,
    payload: Vec<u8>,
    last_activity_at: Instant,
}

#[cfg(target_os = "linux")]
impl I2cRxAssembly {
    fn new(slot: &I2cMailboxSlot) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if slot.flags & I2C_FLAG_START == 0 {
            return Err(std::io::Error::other("i2c transfer must start with START flag").into());
        }
        if slot.offset != 0 {
            return Err(std::io::Error::other("i2c transfer start must have offset 0").into());
        }
        let total_len = slot.total_len as usize;
        if total_len > STREAM_PACKET_MAX_SIZE {
            return Err(std::io::Error::other("i2c transfer exceeds max packet size").into());
        }
        if total_len < slot.data.len() {
            return Err(
                std::io::Error::other("i2c transfer total length smaller than first slot").into(),
            );
        }
        let mut payload = Vec::with_capacity(total_len);
        payload.extend_from_slice(&slot.data);
        Ok(Self {
            kind: slot.kind,
            transfer_id: slot.transfer_id,
            total_len,
            next_offset: slot.data.len(),
            payload,
            last_activity_at: Instant::now(),
        })
    }

    fn push(
        &mut self,
        slot: &I2cMailboxSlot,
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        self.push_at(slot, Instant::now())
    }

    fn push_at(
        &mut self,
        slot: &I2cMailboxSlot,
        now: Instant,
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        if slot.kind != self.kind {
            return Err(std::io::Error::other("i2c transfer kind changed mid-stream").into());
        }
        if slot.transfer_id != self.transfer_id {
            return Err(std::io::Error::other("i2c transfer id changed mid-stream").into());
        }
        if slot.offset as usize != self.next_offset {
            return Err(std::io::Error::other(format!(
                "i2c transfer offset mismatch: expected {} got {}",
                self.next_offset, slot.offset
            ))
            .into());
        }
        if self.payload.len() + slot.data.len() > self.total_len {
            return Err(
                std::io::Error::other("i2c transfer exceeded declared total length").into(),
            );
        }
        if slot.offset != 0 {
            self.payload.extend_from_slice(&slot.data);
            self.next_offset += slot.data.len();
        }
        self.last_activity_at = now;
        if slot.flags & I2C_FLAG_END != 0 {
            if self.payload.len() != self.total_len {
                return Err(std::io::Error::other(format!(
                    "i2c transfer ended early: expected {} bytes got {}",
                    self.total_len,
                    self.payload.len()
                ))
                .into());
            }
            return Ok(Some(std::mem::take(&mut self.payload)));
        }
        Ok(None)
    }

    fn inactive_at(&self, now: Instant) -> bool {
        now.duration_since(self.last_activity_at) >= I2C_PARTIAL_PACKET_TIMEOUT
    }
}

#[cfg(target_os = "linux")]
fn encode_i2c_slot(
    kind: u8,
    flags: u8,
    transfer_id: u16,
    offset: u32,
    total_len: u32,
    data: &[u8],
) -> [u8; I2C_SLOT_SIZE] {
    let mut raw = [0u8; I2C_SLOT_SIZE];
    let data_len = data.len().min(I2C_SLOT_PAYLOAD_SIZE);
    raw[0] = I2C_SLOT_MAGIC_0;
    raw[1] = I2C_SLOT_MAGIC_1;
    raw[2] = I2C_SLOT_VERSION;
    raw[3] = kind;
    raw[4] = flags;
    raw[5] = 0;
    raw[6..10].copy_from_slice(&offset.to_le_bytes());
    raw[10..14].copy_from_slice(&total_len.to_le_bytes());
    raw[14..16].copy_from_slice(&(data_len as u16).to_le_bytes());
    raw[16..18].copy_from_slice(&transfer_id.to_le_bytes());
    raw[I2C_SLOT_HEADER_SIZE..I2C_SLOT_HEADER_SIZE + data_len].copy_from_slice(&data[..data_len]);
    raw
}

#[cfg(target_os = "linux")]
fn decode_i2c_slot(
    raw: &[u8; I2C_SLOT_SIZE],
) -> Result<Option<I2cMailboxSlot>, Box<dyn Error + Send + Sync>> {
    let all_zero = raw.iter().all(|byte| *byte == 0x00);
    let all_ff = raw.iter().all(|byte| *byte == 0xFF);
    if all_zero || all_ff {
        return Ok(None);
    }
    if raw[0] != I2C_SLOT_MAGIC_0 || raw[1] != I2C_SLOT_MAGIC_1 {
        return Err(std::io::Error::other(format!(
            "invalid i2c slot magic: {:02x} {:02x}",
            raw[0], raw[1]
        ))
        .into());
    }
    if raw[2] != I2C_SLOT_VERSION {
        return Err(
            std::io::Error::other(format!("unsupported i2c slot version: {}", raw[2])).into(),
        );
    }
    let kind = raw[3];
    if kind == I2C_KIND_IDLE {
        return Ok(None);
    }
    let flags = raw[4];
    let offset = u32::from_le_bytes(raw[6..10].try_into().unwrap());
    let total_len = u32::from_le_bytes(raw[10..14].try_into().unwrap());
    let data_len = u16::from_le_bytes(raw[14..16].try_into().unwrap()) as usize;
    let transfer_id = u16::from_le_bytes(raw[16..18].try_into().unwrap());
    if data_len > I2C_SLOT_PAYLOAD_SIZE {
        return Err(
            std::io::Error::other(format!("invalid i2c slot payload length: {data_len}")).into(),
        );
    }
    let data = raw[I2C_SLOT_HEADER_SIZE..I2C_SLOT_HEADER_SIZE + data_len].to_vec();
    Ok(Some(I2cMailboxSlot {
        kind,
        flags,
        transfer_id,
        offset,
        total_len,
        data,
    }))
}

fn hex_preview(bytes: &[u8], limit: usize) -> String {
    let preview = bytes
        .iter()
        .take(limit)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bytes.len() > limit {
        format!("{preview} ...")
    } else {
        preview
    }
}

fn start_write_leases(leases: &[sedsnet::router::PackedWriteLease]) -> std::io::Result<()> {
    let leases: Vec<_> = leases.iter().collect();
    match sedsnet::router::PackedWriteLease::try_start_batch(&leases) {
        Ok(sedsnet::router::WriteStart::Ready) => Ok(()),
        Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
        Err(error) => Err(std::io::Error::other(error.to_string())),
    }
}
fn report_write_leases_drained(leases: &[sedsnet::router::PackedWriteLease]) {
    for lease in leases {
        if let Err(error) = lease.report_drained() {
            log::warn!("radio write progress unavailable: {error}");
        }
    }
}
impl UartComms {
    fn send_command_batch_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.poll_hardware_flow_control()? {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (frames, leases);
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
        }
        #[cfg(target_os = "linux")]
        {
            if !(2..=3).contains(&frames.len())
                || !matches!(self.protocol, SerialProtocol::RawUart)
                || frames
                    .iter()
                    .any(|(priority, payload)| !is_radio_batch_command(*priority, payload))
            {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
            }
            let mut contracts = [0u64; 3];
            for (index, (priority, payload)) in frames.iter().enumerate() {
                contracts[index] = radio_packet_boundary_contract(*priority, payload)
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?
                    .0;
            }
            let mut lengths = [0; 3];
            if self.recovery.is_some() {
                self.enable_radio_capacity_control();
            }
            let mut bytes = Vec::with_capacity(RADIO_COMMAND_BATCH_MAX_BYTES);
            // One routing snapshot keeps both original wrappers in the same mode.
            let shared = self.recovery.clone();
            let mesh = shared.as_ref().map(|shared| shared.lock().unwrap());
            let route_now = mesh.as_ref().map_or(0, |mesh| mesh.now());
            for (index, (_, payload)) in frames.iter().enumerate() {
                let routed = if let Some(mesh) = mesh.as_ref() {
                    Some(
                        mesh.local_tx(false, payload, route_now)
                            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Unsupported))?,
                    )
                } else {
                    None
                };
                let body = routed.as_ref().map_or(*payload, |frame| &frame.bytes[..]);
                let framed = if routed.as_ref().is_some_and(|frame| frame.command) {
                    build_raw_uart_command_frame(body)?
                } else {
                    build_raw_uart_frame(body)?
                };
                if bytes.len() + framed.len() > RADIO_COMMAND_BATCH_MAX_BYTES {
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
                }
                lengths[index] = framed.len();
                bytes.extend_from_slice(&framed);
            }
            drop(mesh);
            let mut state = self.write_lock.lock().unwrap();
            // An operator command pair waits for the station's turn, unless it
            // carries an ABORT, which is never held.
            state.sync_turn(command_pair_bypasses_turn(frames), true);
            let wall = Instant::now();
            let clock = crate::simulation_clock_ms();
            if !self.refresh_recovery_capacity(&mut state, wall, clock) {
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                )
                .into());
            }
            let virtual_now = if simulated_serial_pty() { clock } else { None };
            // A new Abort in the pair waits only for bytes still on the wire.
            let new_abort = frames
                .iter()
                .any(|(_, payload)| state.new_abort_write(payload));
            if virtual_now.is_some_and(|now| !state.wire.ready(now))
                || (!new_abort
                    && state.radio_capacity.as_ref().is_some_and(|cap| {
                        !cap.ready_for_command_batch(
                            wall,
                            clock,
                            &contracts[..frames.len()],
                            bytes.len(),
                        )
                    }))
            {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
            }
            start_write_leases(leases)?;
            let mut accepted = 0;
            let result = write_radio_counted(
                self.recovery.is_some(),
                &bytes,
                &mut accepted,
                |wire, accepted| {
                    write_all_fd_with_poll_counted(
                        self.inner.as_raw_fd(),
                        wire,
                        UART_TX_POLL_TIMEOUT,
                        accepted,
                    )
                    .and_then(|_| {
                        drain_fd_with_timeout(
                            self.inner.as_raw_fd(),
                            uart_wire_timeout(wire.len(), self.baud_rate),
                        )
                    })
                },
            );
            // Even a failed partial write consumed physical capacity. Retain
            // all logical packets for same-ID retry, but never forgive bytes
            // already accepted by the UART or spend their close contracts.
            if accepted > 0 {
                if let Some(now) = virtual_now {
                    state.wire.committed(now, accepted, self.baud_rate);
                }
                let stop = virtual_now.map(|_| state.wire.stop_us());
                if let Some(capacity) = state.radio_capacity.as_mut() {
                    if frames.len() == 2 {
                        capacity.committed_canonical_command_batch(
                            wall,
                            clock,
                            [lengths[0], lengths[1]],
                            [contracts[0], contracts[1]],
                            accepted,
                        );
                    } else {
                        capacity.committed_canonical_command_batch(
                            wall, clock, lengths, contracts, accepted,
                        );
                    }
                    capacity.drained(Instant::now());
                    if let Some(stop) = stop {
                        capacity.drained_virtual(stop);
                    }
                    let promoted = if result.is_ok() {
                        if frames.len() == 2 {
                            capacity.close_command_batch(wall, clock, [contracts[0], contracts[1]])
                        } else {
                            capacity.close_command_batch(wall, clock, contracts)
                        }
                    } else {
                        false
                    };
                    if promoted && frames.len() == 2 {
                        capacity
                            .allow_command_batch_tail([contracts[0], contracts[1]], bytes.len());
                    }
                    for &contract in &contracts[..frames.len()] {
                        trace_virtual_uart_admission(
                            "batch",
                            self.side_id,
                            Some((contract, false)),
                            virtual_now,
                            clock,
                            stop,
                            capacity.next_packet_virtual_ms(),
                            #[cfg(test)]
                            (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                            promoted,
                            bytes.len(),
                            accepted,
                            result.is_ok(),
                        );
                    }
                }
            }
            if result.is_ok() {
                report_write_leases_drained(leases);
                for (_, payload) in frames {
                    state.note_abort_critical_written(payload);
                }
            }
            result.map_err(Into::into)
        }
    }
    fn send_data_with_priority_tracked(
        &mut self,
        payload: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        self.send_sdk_write_tracked(payload, payload, priority, leases)
    }
    /// Several SDK frames of one pacing class (`radio_bundle_class`) as one
    /// compact bundle: one RR envelope and one UART frame for all of them.
    /// The write is admitted and paced as its first frame.
    fn send_bundle_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        let records: Vec<&[u8]> = frames.iter().map(|(_, frame)| *frame).collect();
        let bundle = sedsnet::wire_bundle::pack_bundle(&records).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
        })?;
        self.send_sdk_write_tracked(frames[0].1, &bundle, frames[0].0, leases)
    }
    /// `payload` is the SDK frame that classifies the write; `sdk_wire` is
    /// what goes on the wire (the same frame, or a bundle that starts with it).
    fn send_sdk_write_tracked(
        &mut self,
        payload: &[u8],
        sdk_wire: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        self.send_sdk_write_with_follower_tracked(payload, sdk_wire, None, priority, leases)
    }
    /// An Abort's ABORT and its FLIGHT_STATE=15 in one UART write: two RR
    /// frames, admitted and paced as the ABORT (never held for a turn or at
    /// control capacity), so FLIGHT_STATE=15 never waits for the station's
    /// next gap (T30 fullnet: 343 ms behind the ABORT).
    fn send_abort_pair_tracked(
        &mut self,
        abort: &[u8],
        flight_state: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        if !is_abort_frame(abort) || !is_abort_flight_state(flight_state) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
        }
        self.send_sdk_write_with_follower_tracked(
            abort,
            abort,
            Some(flight_state),
            priority,
            leases,
        )
    }
    fn send_sdk_write_with_follower_tracked(
        &mut self,
        payload: &[u8],
        sdk_wire: &[u8],
        follower: Option<&[u8]>,
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        if follower.is_some() && !matches!(self.protocol, SerialProtocol::RawUart) {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
        }
        if !self.poll_hardware_flow_control()? {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        // An Abort's FLIGHT_STATE=15 is paced as its ABORT: no command
        // contract, loan or control-capacity hold.
        let abort_state = is_abort_flight_state(payload);
        let close_batch = !abort_state && closes_radio_packet_batch(priority, payload);
        let ordinary_owner = is_completed_sdk_ordinary_owner(priority, payload);
        let contract = if close_batch {
            radio_packet_boundary_contract(priority, payload)
        } else {
            None
        };
        // Only canonical, CRC-valid unsequenced commands may use the remaining
        // slot. Receipts, ordered packets and opaque SDT retain regular pacing.
        let command_id = matches!(self.protocol, SerialProtocol::RawUart)
            .then(|| is_radio_batch_command(priority, payload).then_some(contract))
            .flatten()
            .flatten()
            .map(|(id, _)| id);
        let canonical_receipt = (!abort_state)
            .then(|| radio_batch_control_contract(priority, payload))
            .flatten()
            .and_then(|(id, receipt)| receipt.then_some(id));
        if self.recovery.is_some() {
            self.enable_radio_capacity_control();
        }
        if !self.transmit_ready_for(priority, payload) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated UART wire is still transmitting",
            )
            .into());
        }
        // Judged on the SDK frame: below it is wrapped in the RR envelope. An
        // early copy of the Abort's FLIGHT_STATE (AbortStateBurst) takes the
        // station's gap instead.
        let sdk_payload = payload;
        let routed = if let Some(shared) = &self.recovery {
            let mesh = shared.lock().unwrap();
            let Some(frame) = mesh.local_tx(false, sdk_wire, mesh.now()) else {
                return Ok(0);
            };
            Some(frame)
        } else {
            None
        };
        // The follower's own RR frame, wrapped in the same routing snapshot.
        // A follower the mesh declines is dropped as it would be alone, and
        // the first frame still goes: a listening RRLS's Abort egress admits
        // the ABORT but not its FLIGHT_STATE=15, and the pair once returned
        // here without writing either while reporting both complete.
        let follower_framed = match follower {
            Some(next) => {
                let routed_next = match &self.recovery {
                    Some(shared) => {
                        let mesh = shared.lock().unwrap();
                        mesh.local_tx(false, next, mesh.now()).map(Some)
                    }
                    None => Some(None),
                };
                match routed_next {
                    None => None,
                    Some(routed_next) => {
                        let body = routed_next.as_ref().map_or(next, |frame| &frame.bytes[..]);
                        Some(if routed_next.as_ref().is_some_and(|frame| frame.command) {
                            build_raw_uart_command_frame(body)?
                        } else {
                            build_raw_uart_frame(body)?
                        })
                    }
                }
            }
            None => None,
        };
        let recovery_command = routed.as_ref().is_some_and(|frame| frame.command);
        let payload = routed.as_ref().map_or(sdk_wire, |frame| &frame.bytes[..]);
        #[cfg(target_os = "linux")]
        let mut write_state = self.write_lock.lock().unwrap();
        #[cfg(not(target_os = "linux"))]
        let mut write_state = self.write_lock.lock().unwrap();
        #[cfg(target_os = "linux")]
        let virtual_wire_now =
            if simulated_serial_pty() && matches!(self.protocol, SerialProtocol::RawUart) {
                crate::simulation_clock_ms()
            } else {
                None
            };
        #[cfg(target_os = "linux")]
        if let Some(now) = virtual_wire_now
            && !write_state.wire.ready(now)
        {
            // A second writer may have committed while this call wrapped the
            // recovery envelope. This refusal occurs before any serial bytes.
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated UART wire is still transmitting",
            )
            .into());
        }
        let capacity_wall = Instant::now();
        let capacity_clock = crate::simulation_clock_ms();
        // ABORT is never held for an air turn (judged before the RR wrapping:
        // the wrapped bytes are not an SDK frame, and the range fullnet's ABORT
        // waited 0.4-1.5 s for the turn that way).
        let Some(bypass) = write_state.sync_turn_for(sdk_payload) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "an Abort re-send waits for the station's gap",
            )
            .into());
        };
        write_state.sync_turn(
            bypass || mesh_write_bypasses_turn(payload, None, true),
            true,
        );
        if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
            return Err(TelemetryError::HandlerError(
                "recovery budget effective transport mismatch",
            )
            .into());
        }
        let new_abort = write_state.new_abort_write(sdk_payload);
        let readback = abort_readback_query(sdk_payload);
        if !new_abort
            && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                if readback {
                    return !cap.ready_for(capacity_wall, capacity_clock, true);
                }
                if let Some(id) = command_id {
                    return !cap.ready_for_command(
                        capacity_wall,
                        capacity_clock,
                        id,
                        payload.len() + RAW_UART_FRAME_HEADER_SIZE,
                        true,
                    );
                }
                if let Some(id) = canonical_receipt {
                    return !cap.ready_for_receipt(
                        capacity_wall,
                        capacity_clock,
                        id,
                        payload.len() + RAW_UART_FRAME_HEADER_SIZE,
                    );
                }
                false
            })
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "radio modem capacity is still draining",
            )
            .into());
        }
        if command_id.is_none() && canonical_receipt.is_none() && !new_abort {
            let ready = write_state.radio_capacity.as_ref().is_none_or(|cap| {
                cap.ready_for(
                    capacity_wall,
                    capacity_clock,
                    close_batch || radio_liveness_frame(priority, payload),
                ) || (!close_batch
                    && write_state.ordinary_waiting.is_some_and(|(wall, clock)| {
                        match (clock, capacity_clock) {
                            (Some(then), Some(now)) => {
                                now.saturating_sub(then) >= ORDINARY_STARVATION_MS
                            }
                            _ => {
                                capacity_wall.saturating_duration_since(wall)
                                    >= Duration::from_millis(ORDINARY_STARVATION_MS)
                            }
                        }
                    })
                    && cap.ready_for(capacity_wall, capacity_clock, true))
            });
            if !ready {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "radio modem capacity is still draining",
                )
                .into());
            }
            write_state.ordinary_waiting = None;
        }
        let len = payload.len();

        if len == 0 || len > u16::MAX as usize {
            return Err(format!("packet too large to send over comms: {len} bytes").into());
        }

        let mut accepted = 0;
        let io_result: std::io::Result<()> = match self.protocol {
            SerialProtocol::PacketFramed => {
                let len_bytes = (len as u16).to_le_bytes();
                start_write_leases(leases)?;
                self.inner.write_all(&len_bytes)?;
                self.inner.write_all(payload)?;
                self.inner.flush()?;
                Ok(())
            }
            SerialProtocol::RawUart => {
                #[cfg(target_os = "linux")]
                {
                    let mut framed = if recovery_command {
                        build_raw_uart_command_frame(payload)?
                    } else {
                        build_raw_uart_frame(payload)?
                    };
                    if let Some(next) = &follower_framed {
                        framed.extend_from_slice(next);
                    }
                    maybe_log_raw_uart_tx(&framed, &self.protocol);
                    start_write_leases(leases)?;
                    let result = write_radio_counted(
                        self.recovery.is_some(),
                        &framed,
                        &mut accepted,
                        |wire, accepted| {
                            write_all_fd_with_poll_counted(
                                self.inner.as_raw_fd(),
                                wire,
                                UART_TX_POLL_TIMEOUT,
                                accepted,
                            )
                            .and_then(|_| {
                                drain_fd_with_timeout(
                                    self.inner.as_raw_fd(),
                                    uart_wire_timeout(wire.len(), self.baud_rate),
                                )
                            })
                        },
                    );
                    if let Some(now) = virtual_wire_now
                        && accepted > 0
                    {
                        write_state.wire.committed(now, accepted, self.baud_rate);
                    }
                    result
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let mut framed = if recovery_command {
                        build_raw_uart_command_frame(payload)?
                    } else {
                        build_raw_uart_frame(payload)?
                    };
                    if let Some(next) = &follower_framed {
                        framed.extend_from_slice(next);
                    }
                    maybe_log_raw_uart_tx(&framed, &self.protocol);
                    start_write_leases(leases)?;
                    write_radio_counted(
                        self.recovery.is_some(),
                        &framed,
                        &mut accepted,
                        |wire, accepted| {
                            write_all_std_counted(&mut self.inner, wire, accepted)
                                .and_then(|_| self.inner.flush())
                        },
                    )
                }
            }
        };
        #[cfg(target_os = "linux")]
        let virtual_stop_us = virtual_wire_now.map(|_| write_state.wire.stop_us());
        #[cfg(not(target_os = "linux"))]
        let virtual_stop_us: Option<u64> = None;
        if io_result.is_ok() && accepted > 0 {
            // Transmit-complete stamp for a time sync frame (no-op for others).
            // A compact bundle ends on air as one frame: every record it
            // carries completes with it, a time sync record anywhere in it too.
            note_sdk_wire_written(
                self.side_id,
                sdk_payload,
                sdk_wire,
                virtual_stop_us,
                self.baud_rate,
            );
        }
        if matches!(self.protocol, SerialProtocol::RawUart)
            && accepted > 0
            && let Some(capacity) = &mut write_state.radio_capacity
        {
            let mut joined_command_batch = false;
            if let Some(id) = command_id {
                joined_command_batch = capacity.committed_command(
                    capacity_wall,
                    capacity_clock,
                    (id, len + RAW_UART_FRAME_HEADER_SIZE),
                    true,
                    accepted,
                    io_result.is_ok(),
                );
            } else if let Some(id) = canonical_receipt {
                joined_command_batch = capacity.committed_receipt(
                    capacity_wall,
                    capacity_clock,
                    id,
                    len + RAW_UART_FRAME_HEADER_SIZE,
                    accepted,
                    io_result.is_ok(),
                );
            } else {
                capacity.committed(capacity_wall, capacity_clock, accepted);
            }
            capacity.drained(Instant::now());
            #[cfg(target_os = "linux")]
            if let Some(stop_us) = virtual_stop_us {
                capacity.drained_virtual(stop_us);
            }
            // Only complete writes and platform drains/flushes fund a close.
            // Accepted prefixes still consume debt on a failed logical frame.
            capacity.certify_completed_ordinary_owner(
                len + RAW_UART_FRAME_HEADER_SIZE,
                io_result.is_ok() && ordinary_owner,
            );
            if io_result.is_ok() && priority < 254 && !close_batch {
                capacity.note_successful_ordinary_service(len + RAW_UART_FRAME_HEADER_SIZE);
            }
            let mut promoted = false;
            if io_result.is_ok() && close_batch {
                let close_batch = !joined_command_batch;
                if close_batch {
                    promoted = capacity.close_packet_batch_for_contract(
                        capacity_wall,
                        capacity_clock,
                        contract,
                    );
                }
                if promoted && let Some(id) = command_id {
                    capacity.allow_single_command_tail(id, len + RAW_UART_FRAME_HEADER_SIZE);
                }
                if promoted && let Some(id) = canonical_receipt {
                    capacity.allow_single_receipt_tail(id, len + RAW_UART_FRAME_HEADER_SIZE);
                }
                if promoted
                    && contract.is_some_and(|(_, receipt)| receipt)
                    && let Some(mesh) = &self.recovery
                {
                    mesh.lock()
                        .unwrap()
                        .note_receipt_packet_boundary(capacity.packet_idle_service_bytes());
                }
            }
            #[cfg(target_os = "linux")]
            trace_virtual_uart_admission(
                "sdk",
                self.side_id,
                contract,
                virtual_wire_now,
                capacity_clock,
                virtual_stop_us,
                capacity.next_packet_virtual_ms(),
                #[cfg(test)]
                (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                promoted,
                len + RAW_UART_FRAME_HEADER_SIZE,
                accepted,
                io_result.is_ok(),
            );
        }
        if io_result.is_ok() && matches!(self.protocol, SerialProtocol::RawUart) {
            report_write_leases_drained(leases);
            for written in
                core::iter::once(sdk_payload).chain(follower.filter(|_| follower_framed.is_some()))
            {
                write_state.note_abort_critical_written(written);
            }
            if self.recovery.is_some() {
                for written in core::iter::once(sdk_payload)
                    .chain(follower.filter(|_| follower_framed.is_some()))
                {
                    // An Abort's FLIGHT_STATE=15 write: schedule its early copies.
                    ABORT_STATE_BURST
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_or_insert_with(Default::default)
                        .note_written(abort_state_now_ms(), written);
                    // Its later copies (re-sends) take the station's gap.
                    if let Some(id) = abort_critical_id(written) {
                        ABORT_COPIES
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_or_insert_with(Default::default)
                            .note_written(id);
                    }
                }
                if is_abort_frame(sdk_payload)
                    && !SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire)
                    && let Ok(packet) = serialize::unpack_packet(sdk_payload)
                {
                    ABORT_GAP_COPIES
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_or_insert_with(Default::default)
                        .note_written(packet.packet_id(), sdk_payload, abort_state_now_ms());
                }
            }
        }
        io_result
            .map(|()| {
                let overhead =
                    rfd_profile::active().map_or(0, |p| p.transport.frame_overhead_bytes as usize);
                if accepted > 0 {
                    accepted.saturating_add(overhead)
                } else {
                    0
                }
            })
            .map_err(Into::into)
    }
}
impl CommsDevice for UartComms {
    fn bind_retry_tracker(
        &mut self,
        tracker: sedsnet::router::RetryTracker,
    ) -> TelemetryResult<()> {
        let mut state = self.write_lock.lock().unwrap();
        if state.retry_tracker.as_ref() == Some(&tracker) {
            return Ok(());
        }
        if let Some(old) = &state.retry_tracker {
            old.invalidate_generation()?;
        }
        tracker.invalidate_generation()?;
        state.retry_tracker = Some(tracker);
        state.retry_peer_session = None;
        Ok(())
    }
    fn send_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if is_radio_bundle(frames) {
            self.send_bundle_tracked(frames, leases).map(|_| ())
        } else if frames.len() == 1 {
            self.send_data_with_priority_tracked(frames[0].1, frames[0].0, leases)
                .map(|_| ())
        } else {
            self.send_command_batch_tracked(frames, leases)
        }
    }

    fn send_tracked_counted(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<Option<usize>, Box<dyn Error + Send + Sync>> {
        if self.supports_abort_pair()
            && let [(priority, abort), (_, flight_state)] = frames
            && is_abort_frame(abort)
            && is_abort_flight_state(flight_state)
        {
            return self
                .send_abort_pair_tracked(abort, flight_state, *priority, leases)
                .map(Some);
        }
        if (frames.len() == 1 || is_radio_bundle(frames))
            && matches!(self.protocol, SerialProtocol::RawUart)
            && rfd_profile::active().is_some()
            && self
                .recovery
                .as_ref()
                .is_some_and(|mesh| mesh.lock().unwrap().role == crate::rrls::Role::Primary)
        {
            return if is_radio_bundle(frames) {
                self.send_bundle_tracked(frames, leases)
            } else {
                self.send_data_with_priority_tracked(frames[0].1, frames[0].0, leases)
            }
            .map(Some);
        }
        self.send_tracked(frames, leases)?;
        Ok(None)
    }
    fn supports_abort_pair(&self) -> bool {
        matches!(self.protocol, SerialProtocol::RawUart)
    }
    fn ordinary_background_state(&self) -> Option<OrdinaryLaneState> {
        if !matches!(self.protocol, SerialProtocol::RawUart) || rfd_profile::active().is_none() {
            return None;
        }
        let mesh = self.recovery.as_ref()?.lock().unwrap();
        (mesh.role == crate::rrls::Role::Primary).then(|| mesh.ordinary_background_state())
    }

    fn service_transmit(&mut self) -> TelemetryResult<()> {
        if !self.poll_hardware_flow_control()? {
            return Ok(());
        }
        if self.recovery.is_some() {
            // An Abort's ABORT copy goes first in this heard gap, ahead of
            // HEALTH and the FLIGHT_STATE copies.
            // Only while taking turns with RF: with no turn gate or while
            // relaying through the RRLS the SDK's own re-sends (AbortCopies)
            // are the only copies; with RF silent no gap is ever young.
            let quiet = {
                let state = self.write_lock.lock().unwrap();
                state
                    .radio_capacity
                    .as_ref()
                    .filter(|cap| cap.turn_gated() && !self.relay_link_state(&state))
                    .map(|cap| cap.turn_quiet_ms())
            };
            let now = abort_state_now_ms();
            let heard_gap = quiet.is_some_and(|quiet| {
                AIR_BURSTS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .young_heard_gap(now, quiet)
            });
            let due = ABORT_GAP_COPIES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
                .and_then(|copies| copies.take_due(now, heard_gap));
            if let Some(copy) = due {
                SENDING_ABORT_GAP_COPY.store(true, std::sync::atomic::Ordering::Release);
                // The station's owed Aborted FLIGHT_STATE rides in the same
                // write, right behind the ABORT copy.
                let refused = match abort_gap_flight_state_frame() {
                    Some(state) => self
                        .send_abort_pair_tracked(&copy, &state, 255, &[])
                        .is_err(),
                    None => self.send_data_with_priority(&copy, 255).is_err(),
                };
                SENDING_ABORT_GAP_COPY.store(false, std::sync::atomic::Ordering::Release);
                if refused
                    && let Some(copies) = ABORT_GAP_COPIES
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_mut()
                {
                    // Refused (UART busy): this turn's gap may still take it.
                    copies.last_copy = None;
                }
            }
        }
        if self.recovery.is_some() {
            let due = ABORT_STATE_BURST
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
                .and_then(|burst| burst.take_due(abort_state_now_ms()));
            let refused = due.as_ref().is_some_and(|copy| {
                SENDING_ABORT_STATE_COPY.store(true, std::sync::atomic::Ordering::Release);
                let refused = self.send_data_with_priority(copy, 255).is_err();
                SENDING_ABORT_STATE_COPY.store(false, std::sync::atomic::Ordering::Release);
                refused
            });
            if refused && let Some(copy) = due {
                // Refused (UART busy): retry on the next service.
                ABORT_STATE_BURST
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_or_insert_with(Default::default)
                    .copies
                    .insert(0, (0, copy));
            }
        }
        let Some(shared) = &self.recovery else {
            return Ok(());
        };
        let (minimum_priority, peer_session) = {
            let mut mesh = shared.lock().unwrap();
            let now = mesh.now();
            mesh.tick(now);
            // The primary's HEALTH is protected ahead of SDK traffic. Lower
            // priority voice/settings keep their existing RX-side service.
            // RRLS has no local SDK output: its mesh owns the entire egress.
            (
                if mesh.role == crate::rrls::Role::Primary {
                    255
                } else {
                    0
                },
                mesh.operating_mode_session(now),
            )
        };
        self.observe_retry_peer_session(peer_session);
        self.flush_recovery_output(minimum_priority)
    }
    fn service_owed_settings_turn(&mut self) -> TelemetryResult<bool> {
        if matches!(self.protocol, SerialProtocol::RawUart)
            && self
                .recovery
                .as_ref()
                .is_some_and(|mesh| mesh.lock().unwrap().role == crate::rrls::Role::Primary)
        {
            return Ok(self
                .flush_recovery_selection_counted(0, RecoveryEgressSelection::OwedSettings)?
                .physical_completed);
        }
        Ok(false)
    }
    fn service_background_mode(&mut self) -> TelemetryResult<()> {
        if matches!(self.protocol, SerialProtocol::RawUart)
            && self
                .recovery
                .as_ref()
                .is_some_and(|mesh| mesh.lock().unwrap().role == crate::rrls::Role::Primary)
        {
            self.flush_recovery_selection(0, RecoveryEgressSelection::ModeReplyOnly)?;
        }
        Ok(())
    }
    fn service_background_transmit(&mut self) -> TelemetryResult<()> {
        // One common selection reserves at most one owner. A validated mode
        // reply can win that selection but never precedes a second write
        // authorized by the same stale SDK-critical decision.
        if matches!(self.protocol, SerialProtocol::RawUart)
            && self
                .recovery
                .as_ref()
                .is_some_and(|mesh| mesh.lock().unwrap().role == crate::rrls::Role::Primary)
        {
            self.flush_recovery_selection(0, RecoveryEgressSelection::PrimaryBackground)?;
        }
        Ok(())
    }
    fn service_background_transmit_counted(
        &mut self,
        allow_ordinary: bool,
    ) -> TelemetryResult<Option<BackgroundProgress>> {
        if matches!(self.protocol, SerialProtocol::RawUart)
            && rfd_profile::active().is_some()
            && self
                .recovery
                .as_ref()
                .is_some_and(|mesh| mesh.lock().unwrap().role == crate::rrls::Role::Primary)
        {
            let selection = if allow_ordinary {
                RecoveryEgressSelection::PrimaryBackground
            } else {
                RecoveryEgressSelection::PrimaryBackgroundControls
            };
            return self
                .flush_recovery_selection_counted(0, selection)
                .map(Some);
        }
        self.service_background_transmit()?;
        Ok(None)
    }

    fn recovery_budget_configured(&self) -> bool {
        self.recovery
            .as_ref()
            .is_some_and(|mesh| mesh.lock().unwrap().budget_expected_profile().is_some())
    }
    fn service_paid_budget_transmit_counted(
        &mut self,
    ) -> TelemetryResult<Option<BackgroundProgress>> {
        if !matches!(self.protocol, SerialProtocol::RawUart) || rfd_profile::active().is_none() {
            return Ok(None);
        }
        let Some(shared) = self.recovery.as_ref() else {
            return Ok(None);
        };
        {
            let mut mesh = shared.lock().unwrap();
            if mesh.role != crate::rrls::Role::Primary {
                return Ok(None);
            }
            let now = mesh.now();
            if !mesh.queued_budget_owner(now) {
                return Ok(None);
            }
        }
        self.flush_recovery_selection_counted(0, RecoveryEgressSelection::PaidBudgetOnly)
            .map(Some)
    }

    fn enable_radio_capacity_control(&mut self) {
        if matches!(self.protocol, SerialProtocol::RawUart) {
            // Air turns are the station's. An RRLS (its process, or its mesh
            // role on this link) keeps its own pacing while it relays, and
            // takes the station's turns while it has taken over the AV bay.
            let relay_link = crate::rrls::is_rrls()
                || self.recovery.as_ref().is_some_and(|shared| {
                    shared.lock().unwrap().role != crate::rrls::Role::Primary
                });
            let mut state = self.write_lock.lock().unwrap();
            state.relay_link = relay_link;
            state
                .radio_capacity
                .get_or_insert_with(|| {
                    let mut capacity = rfd_profile::capacity(self.baud_rate);
                    // GS_RADIO_TURN_TAKING=0 keeps the untimed writer (the
                    // profile still declares the cadence in its tuple).
                    if std::env::var("GS_RADIO_TURN_TAKING").map_or(true, |v| v != "0") {
                        capacity.enable_turn_gate();
                    }
                    let (burst_ms, gap_ms) = capacity.packetization();
                    let (usable_air_bps, share_percent) = capacity.airtime_config();
                    log::info!("RFD UART pacing: baud={} usable_air_bps={usable_air_bps} initial_share_percent={share_percent} packet_burst_ms={burst_ms} packet_gap_ms={gap_ms} hardware_flow_control={}", self.baud_rate, self.hardware_flow_control);
                    capacity
                });
        }
    }
    fn command_batch_frame_len(&self, priority: u8, payload: &[u8]) -> Option<usize> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (priority, payload);
            return None;
        }
        #[cfg(target_os = "linux")]
        {
            if !matches!(self.protocol, SerialProtocol::RawUart)
                || !is_radio_batch_command(priority, payload)
            {
                return None;
            }
            let recovery_bytes = if let Some(shared) = &self.recovery {
                let mesh = shared.lock().unwrap();
                mesh.local_tx(false, payload, mesh.now())?.bytes.len()
            } else {
                payload.len()
            };
            Some(recovery_bytes + RAW_UART_FRAME_HEADER_SIZE)
        }
    }
    fn bundle_frame_len(
        &self,
        priority: u8,
        payload: &[u8],
        first: Option<(u8, &[u8])>,
    ) -> Option<usize> {
        if !matches!(self.protocol, SerialProtocol::RawUart) {
            return None;
        }
        let class = radio_bundle_class(priority, payload)?;
        if let Some((first_priority, first_payload)) = first
            && radio_bundle_class(first_priority, first_payload) != Some(class)
        {
            return None;
        }
        Some(payload.len())
    }
    fn send_command_batch(
        &mut self,
        frames: &[(u8, &[u8])],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.send_command_batch_tracked(frames, &[])
    }
    fn transmit_ready(&self) -> bool {
        self.transmit_ready_for(0, &[])
    }
    fn transmit_ready_for(&self, priority: u8, payload: &[u8]) -> bool {
        // Advisory worker precheck uses the fully wrapped wire cost. The
        // writer rechecks the actual routed bytes under this same lock below.
        // An Abort's FLIGHT_STATE=15 is admitted as its ABORT is: never held
        // at control capacity (its loans and replay rules are for commands).
        let control = if matches!(self.protocol, SerialProtocol::RawUart)
            && !is_abort_flight_state(payload)
        {
            radio_batch_control_contract(priority, payload).and_then(|(id, receipt)| {
                let bytes = if let Some(shared) = &self.recovery {
                    let mesh = shared.lock().unwrap();
                    mesh.local_tx(false, payload, mesh.now())?.bytes.len()
                } else {
                    payload.len()
                };
                Some((id, receipt, bytes + RAW_UART_FRAME_HEADER_SIZE))
            })
        } else {
            None
        };
        let mut state = self.write_lock.lock().unwrap();
        if self.hardware_flow_control && !state.cts_ready {
            trace_radio_gate_refusal("cts", priority, payload, String::new);
            return false;
        }
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        let Some(bypass) = state.sync_turn_for(payload) else {
            trace_radio_gate_refusal("abort_resend_gap", priority, payload, String::new);
            return false;
        };
        if bypass || mesh_write_bypasses_turn(payload, None, true) {
            state.sync_turn(true, true);
        }
        if !self.refresh_recovery_capacity(&mut state, wall, clock) {
            trace_radio_gate_refusal("recovery_capacity", priority, payload, String::new);
            return false;
        }
        let new_abort = state.new_abort_write(payload);
        let readback = abort_readback_query(payload);
        if !new_abort
            && state.radio_capacity.as_ref().is_some_and(|cap| {
                if readback {
                    return !cap.ready_for(wall, clock, true);
                }
                if let Some((id, receipt, len)) = control {
                    return if receipt {
                        !cap.ready_for_receipt(wall, clock, id, len)
                    } else {
                        !cap.ready_for_command(wall, clock, id, len, true)
                    };
                }
                false
            })
        {
            trace_radio_gate_refusal("control_capacity", priority, payload, || {
                state
                    .radio_capacity
                    .as_ref()
                    .map_or_else(String::new, |cap| cap.hold_detail(wall, clock))
            });
            return false;
        }
        if !new_abort
            && control.is_none()
            && !state.ordinary_ready(
                wall,
                clock,
                (control.is_none()
                    && !is_abort_flight_state(payload)
                    && closes_radio_packet_batch(priority, payload))
                    || radio_liveness_frame(priority, payload),
            )
        {
            trace_radio_gate_refusal("ordinary_capacity", priority, payload, || {
                state
                    .radio_capacity
                    .as_ref()
                    .map_or_else(String::new, |cap| cap.hold_detail(wall, clock))
            });
            return false;
        }
        #[cfg(target_os = "linux")]
        if simulated_serial_pty()
            && matches!(self.protocol, SerialProtocol::RawUart)
            && let Some(now) = crate::simulation_clock_ms()
        {
            let ready = state.wire.ready(now);
            if !ready {
                trace_radio_gate_refusal("wire_quiet", priority, payload, String::new);
            }
            return ready;
        }
        true
    }

    fn try_clone_tx(&self) -> std::io::Result<Option<Box<dyn CommsDevice>>> {
        #[cfg(target_os = "linux")]
        let inner = self
            .inner
            .try_clone_native()
            .map_err(std::io::Error::other)?;
        #[cfg(not(target_os = "linux"))]
        let inner = self.inner.try_clone().map_err(std::io::Error::other)?;
        Ok(Some(Box::new(Self {
            inner,
            side_id: self.side_id,
            rx_buf: Vec::new(),
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: self.protocol.clone(),
            recovery: self.recovery.clone(),
            write_lock: self.write_lock.clone(),
            heard_air: self.heard_air.clone(),
            baud_rate: self.baud_rate,
            hardware_flow_control: self.hardware_flow_control,
            slow_start_deadline: None,
            last_rx_read: None,
        })))
    }

    /// Blocking receive of one Packet
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        if self.rx_buf.len() < 2
            && let Err(err) = self.fill_rx_buf()
        {
            return Err(err.into());
        }
        if self.process_buffered_packets(router, side_id, packet_tap)? {
            return Ok(());
        }

        if let Err(err) = self.fill_rx_buf() {
            return Err(err.into());
        }

        if self.process_buffered_packets(router, side_id, packet_tap)? {
            return Ok(());
        }

        maybe_log_raw_uart_buffer_state(&self.rx_buf, "waiting for complete frame", &self.protocol);

        Ok(())
    }

    /// Blocking send of serialized bytes.
    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.send_data_with_priority(payload, 0)
    }
    fn send_data_with_priority(
        &mut self,
        payload: &[u8],
        priority: u8,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.send_data_with_priority_tracked(payload, priority, &[])
            .map(|_| ())
    }

    fn send_radio_scheduler_status(
        &mut self,
        seq: u8,
        has_more: bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !matches!(self.protocol, SerialProtocol::RawUart) {
            return Err("radio scheduler status requires raw_uart protocol".into());
        }

        let flags = RADIO_SCHED_FLAG_YIELD
            | if has_more {
                RADIO_SCHED_FLAG_HAS_MORE
            } else {
                0
            };
        let payload = [
            RADIO_SCHED_MAGIC_0,
            RADIO_SCHED_MAGIC_1,
            RADIO_SCHED_VERSION,
            1,
            seq,
            0,
            flags,
        ];
        let routed;
        let payload = if let Some(shared) = &self.recovery {
            let mesh = shared.lock().unwrap();
            let Some(frame) = mesh.local_tx(true, &payload, mesh.now()) else {
                return Ok(());
            };
            routed = frame;
            &routed.bytes[..]
        } else {
            &payload[..]
        };
        let framed = build_raw_uart_command_frame(payload)?;
        let _guard = self.write_lock.lock().unwrap();
        maybe_log_raw_uart_tx(&framed, &self.protocol);
        // Radio test mode: a rejected reply is lost on the air.
        let kept = radio_test_wire(self.recovery.is_some(), &framed);
        let framed = kept.unwrap_or(framed);
        if framed.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            write_all_fd_with_poll(self.inner.as_raw_fd(), &framed, UART_TX_POLL_TIMEOUT)?;
            drain_fd_with_timeout(
                self.inner.as_raw_fd(),
                uart_wire_timeout(framed.len(), self.baud_rate),
            )?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.inner.write_all(&framed)?;
            self.inner.flush()?;
        }
        Ok(())
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }

    fn recv_serialized_packets(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
    ) -> TelemetryResult<()> {
        self.recv_serialized_packets_with_timeout(packet_sink, UART_NORMAL_TIMEOUT)
    }

    fn recv_serialized_packets_with_timeout(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        timeout: Duration,
    ) -> TelemetryResult<()> {
        self.recv_serialized_packets_with_budget(packet_sink, timeout, usize::MAX)
    }

    fn recv_serialized_packets_with_budget(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        timeout: Duration,
        max_packets: usize,
    ) -> TelemetryResult<()> {
        if self.rx_buf.len() < 2
            && let Err(err) = self.fill_rx_buf_with_timeout(timeout)
        {
            return Err(err.into());
        }
        let _ = self.process_buffered_payloads_with_budget(packet_sink, max_packets)?;
        if !self.rx_buf.is_empty() {
            if let Err(err) = self.fill_rx_buf_with_timeout(timeout) {
                return Err(err.into());
            }
            let _ = self.process_buffered_payloads_with_budget(packet_sink, max_packets)?;
        }
        maybe_log_raw_uart_buffer_state(&self.rx_buf, "waiting for complete frame", &self.protocol);
        Ok(())
    }

    fn take_radio_window_update(&mut self) -> Option<RadioWindowUpdate> {
        self.radio_window_updates.pop_front()
    }
}

// ======================================================================
// I2C Comms Implementation
// ======================================================================

// This Linux backend speaks the Pico slot-based I2C protocol directly:
// one self-describing 32-byte slot per transfer, not the legacy fake 258-byte
// framing model used by older host experiments.

pub struct I2cComms {
    rx_budget_exhausted: bool,
    #[cfg(target_os = "linux")]
    protocol_version: u8,
    #[cfg(target_os = "linux")]
    v2_ready: bool,
    #[cfg(target_os = "linux")]
    inner: Option<File>,
    /// Simulation-only transaction endpoint. This preserves the production
    /// I2C slot framing while the simulator models the Pico-Fi I2C-to-UART
    /// bridge on the other end of the socket.
    #[cfg(target_os = "linux")]
    simulated: Option<UnixStream>,
    side_id: Option<RouterSideId>,
    #[cfg(target_os = "linux")]
    addr: u16,
    #[cfg(target_os = "linux")]
    chunk_delay: Duration,
    #[cfg(target_os = "linux")]
    initial_wait: Duration,
    #[cfg(target_os = "linux")]
    tx_transfer_id: u16,
    #[cfg(target_os = "linux")]
    rx_assembly: Option<I2cRxAssembly>,
}

impl I2cComms {
    pub fn open(cfg: &I2cLinkConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            matches!(cfg.protocol_version, 1 | 2),
            "I2C protocol_version must be 1 or 2"
        );
        #[cfg(target_os = "linux")]
        {
            if let Some(socket) = std::env::var_os("GS_SIMULATED_I2C_SOCKET") {
                let simulated = UnixStream::connect(&socket).with_context(|| {
                    format!(
                        "connecting simulated Pico-Fi I2C endpoint {}",
                        socket.to_string_lossy()
                    )
                })?;
                return Ok(Self {
                    rx_budget_exhausted: false,
                    protocol_version: cfg.protocol_version,
                    v2_ready: false,
                    inner: None,
                    simulated: Some(simulated),
                    side_id: None,
                    addr: cfg.addr,
                    chunk_delay: Duration::from_millis(cfg.chunk_delay_ms),
                    initial_wait: Duration::from_millis(cfg.initial_wait_ms),
                    tx_transfer_id: 1,
                    rx_assembly: None,
                });
            }
            let path = format!("/dev/i2c-{}", cfg.bus);
            let inner = OpenOptions::new().read(true).write(true).open(&path)?;
            Ok(Self {
                rx_budget_exhausted: false,
                protocol_version: cfg.protocol_version,
                v2_ready: false,
                inner: Some(inner),
                simulated: None,
                side_id: None,
                addr: cfg.addr,
                chunk_delay: Duration::from_millis(cfg.chunk_delay_ms),
                initial_wait: Duration::from_millis(cfg.initial_wait_ms),
                tx_transfer_id: 1,
                rx_assembly: None,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("I2C comms support is only implemented on Linux")
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_v2(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.v2_ready {
            self.transfer_write(&i2c_packet::SELECT)?;
            let mut reply = [0; i2c_packet::HEADER_LEN];
            self.transfer_read(&mut reply)?;
            i2c_packet::decode(&reply).map_err(std::io::Error::other)?;
            // This peek retains any pending packet on the Pico.
            self.v2_ready = true;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn read_v2(&mut self) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        self.ensure_v2()?;
        let mut header = [0; i2c_packet::HEADER_LEN];
        self.transfer_read(&mut header)?;
        let (kind, len) = i2c_packet::decode(&header).map_err(std::io::Error::other)?;
        if kind == i2c_packet::IDLE {
            return Ok(None);
        }
        if len == 0 {
            return Err("empty non-idle I2C v2 packet".into());
        }
        let mut frame = vec![0; i2c_packet::HEADER_LEN + len];
        self.transfer_read(&mut frame)?;
        if frame[..i2c_packet::HEADER_LEN] != header {
            return Err("I2C v2 packet changed after peek".into());
        }
        let (kind, payload) = i2c_packet::packet(&frame).map_err(std::io::Error::other)?;
        if kind != i2c_packet::DATA {
            return Err("unexpected I2C v2 command/error response".into());
        }
        Ok(Some(payload.to_vec()))
    }

    #[cfg(target_os = "linux")]
    fn write_v2(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.ensure_v2()?;
        let header =
            i2c_packet::header(i2c_packet::DATA, payload.len()).map_err(std::io::Error::other)?;
        let mut frame = Vec::with_capacity(header.len() + payload.len());
        frame.extend_from_slice(&header);
        frame.extend_from_slice(payload);
        self.transfer_write(&frame)
    }

    #[cfg(target_os = "linux")]
    fn read_slot(&mut self) -> Result<Option<I2cMailboxSlot>, Box<dyn Error + Send + Sync>> {
        let mut raw = [0u8; I2C_SLOT_SIZE];
        match self.transfer_read(&mut raw) {
            Ok(()) => decode_i2c_slot(&raw),
            Err(err) if is_i2c_idle_read_error(err.as_ref()) => Ok(None),
            Err(err) => Err(err),
        }
    }

    #[cfg(target_os = "linux")]
    fn next_transfer_id(&mut self) -> u16 {
        let current = self.tx_transfer_id;
        self.tx_transfer_id = self.tx_transfer_id.wrapping_add(1).max(1);
        current
    }

    #[cfg(target_os = "linux")]
    fn write_payload(
        &mut self,
        kind: u8,
        payload: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let total_len = payload.len();
        if total_len > STREAM_PACKET_MAX_SIZE {
            return Err(format!("packet too large to send over i2c: {total_len} bytes").into());
        }
        let transfer_id = self.next_transfer_id();
        let mut offset = 0usize;

        if total_len == 0 {
            let slot = encode_i2c_slot(kind, I2C_FLAG_START | I2C_FLAG_END, transfer_id, 0, 0, &[]);
            self.transfer_write(&slot)?;
            return Ok(());
        }

        while offset < total_len {
            let end = (offset + I2C_SLOT_PAYLOAD_SIZE).min(total_len);
            let mut flags = 0u8;
            if offset == 0 {
                flags |= I2C_FLAG_START;
            }
            if end >= total_len {
                flags |= I2C_FLAG_END;
            }
            let slot = encode_i2c_slot(
                kind,
                flags,
                transfer_id,
                offset as u32,
                total_len as u32,
                &payload[offset..end],
            );
            self.transfer_write(&slot)?;
            offset = end;
            if offset < total_len {
                std::thread::sleep(self.chunk_delay);
            }
        }
        if !self.initial_wait.is_zero() {
            std::thread::sleep(self.initial_wait);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn ingest_rx_slot(&mut self, slot: I2cMailboxSlot) -> MailboxReceiveResult {
        if slot.kind == I2C_KIND_IDLE {
            return Ok(None);
        }

        if self
            .rx_assembly
            .as_ref()
            .is_some_and(|assembly| assembly.inactive_at(Instant::now()))
        {
            self.rx_assembly = None;
        }

        if slot.flags & I2C_FLAG_START != 0 {
            let assembly = I2cRxAssembly::new(&slot)?;
            if slot.flags & I2C_FLAG_END != 0 {
                return Ok(Some((slot.kind, assembly.payload)));
            }
            self.rx_assembly = Some(assembly);
            return Ok(None);
        }

        let assembly = self
            .rx_assembly
            .as_mut()
            .ok_or_else(|| std::io::Error::other("i2c slot arrived without an active transfer"))?;
        let completed = match assembly.push(&slot) {
            Ok(completed) => completed,
            Err(err) => {
                self.rx_assembly = None;
                return Err(err);
            }
        };
        if completed.is_some() {
            self.rx_assembly = None;
        }
        Ok(completed.map(|payload| (slot.kind, payload)))
    }

    #[cfg(target_os = "linux")]
    fn transfer_write(&mut self, data: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(simulated) = self.simulated.as_mut() {
            if self.protocol_version == 2 {
                simulated.write_all(b"w")?;
                simulated.write_all(&(data.len() as u16).to_le_bytes())?;
            } else {
                simulated.write_all(b"W")?;
            }
            simulated.write_all(data)?;
            simulated.flush()?;
            let mut status = [0u8; 1];
            simulated.read_exact(&mut status)?;
            if status[0] != 0 {
                return Err(std::io::Error::other("simulated Pico-Fi rejected I2C write").into());
            }
            return Ok(());
        }
        let mut msg = I2cMsg {
            addr: self.addr,
            flags: 0,
            len: data.len() as u16,
            buf: data.as_ptr() as *mut u8,
        };
        self.transfer_ioctl(&mut msg)
    }

    #[cfg(target_os = "linux")]
    fn transfer_read(&mut self, data: &mut [u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(simulated) = self.simulated.as_mut() {
            if self.protocol_version == 2 {
                simulated.write_all(b"r")?;
                simulated.write_all(&(data.len() as u16).to_le_bytes())?;
            } else {
                simulated.write_all(b"R")?;
            }
            simulated.flush()?;
            simulated.read_exact(data)?;
            return Ok(());
        }
        let mut msg = I2cMsg {
            addr: self.addr,
            flags: I2C_M_RD,
            len: data.len() as u16,
            buf: data.as_mut_ptr(),
        };
        self.transfer_ioctl(&mut msg)
    }

    #[cfg(target_os = "linux")]
    fn transfer_ioctl(&mut self, msg: &mut I2cMsg) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut ioctl_data = I2cRdwrIoctlData {
            msgs: msg as *mut _,
            nmsgs: 1,
        };

        let inner = self
            .inner
            .as_ref()
            .ok_or_else(|| std::io::Error::other("physical I2C device is not open"))?;
        let rc = unsafe { libc::ioctl(inner.as_raw_fd(), I2C_RDWR as _, &mut ioctl_data) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}

impl CommsDevice for I2cComms {
    fn receive_budget_exhausted(&self) -> bool {
        self.rx_budget_exhausted
    }
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        self.rx_budget_exhausted = false;
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            if self.protocol_version == 2 {
                for index in 0..i2c_rx_poll_burst() {
                    match self.read_v2() {
                        Ok(Some(payload)) => {
                            self.rx_budget_exhausted = index + 1 == i2c_rx_poll_burst();
                            queue_uart_router_payload(
                                router,
                                side_id,
                                &payload,
                                &SerialProtocol::RawUart,
                                packet_tap,
                            )?;
                        }
                        Ok(None) => break,
                        Err(err) => {
                            self.v2_ready = false;
                            eprintln!("I2C v2 receive failed: {err}");
                            return Err(TelemetryError::HandlerError("I2C v2 receive failed"));
                        }
                    }
                }
                return Ok(());
            }
            for index in 0..i2c_rx_poll_burst() {
                match self.read_slot() {
                    Ok(Some(slot)) => {
                        self.rx_budget_exhausted = index + 1 == i2c_rx_poll_burst();
                        let assembled = match self.ingest_rx_slot(slot) {
                            Ok(assembled) => assembled,
                            Err(err) => {
                                let _ = err;
                                continue;
                            }
                        };
                        if let Some((kind, payload)) = assembled {
                            if kind != I2C_KIND_DATA {
                                continue;
                            }
                            // Pico-Fi stages a complete DATA response frame
                            // inside the mailbox slots. Remove that I2C-side
                            // envelope before passing SEDSNet bytes to the
                            // router; the UART-side Pico uses an independent
                            // envelope on its Gateway connection.
                            // Each Pico-Fi DATA envelope contains one router-side
                            // transport unit. It may be a compact frame or a
                            // chunk, not necessarily a complete canonical
                            // SEDSNet packet. Let the router validate and
                            // reassemble it just like the raw-UART path does.
                            if !queue_i2c_router_payload(router, side_id, &payload, packet_tap)
                                .unwrap_or(false)
                            {
                                continue;
                            }
                        }
                    }
                    // An idle slot means the slave mailbox is currently empty,
                    // so release the shared comms lock instead of burning the
                    // rest of the poll burst on guaranteed-empty reads.
                    Ok(None) => break,
                    Err(err) => {
                        let _ = err;
                        continue;
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "i2c comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        #[cfg(target_os = "linux")]
        {
            if self.protocol_version == 2 {
                let result = self.write_v2(payload);
                if result.is_err() {
                    self.v2_ready = false;
                }
                return result;
            }
            let framed = build_raw_uart_frame(payload)?;
            self.write_payload(I2C_KIND_DATA, &framed)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("i2c comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}

// ======================================================================
// SPI Comms Implementation
// ======================================================================

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct SpiComms {
    inner: File,
    side_id: Option<RouterSideId>,
    speed_hz: u32,
    bits_per_word: u8,
}

impl SpiComms {
    pub fn open(cfg: &SpiLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let inner = OpenOptions::new().read(true).write(true).open(&cfg.port)?;
            let fd = inner.as_raw_fd();

            spi_ioctl_write(fd, SPI_IOC_WR_MODE, &cfg.spi_mode)
                .context("failed to set SPI mode")?;
            spi_ioctl_write(fd, SPI_IOC_WR_BITS_PER_WORD, &cfg.spi_bits_per_word)
                .context("failed to set SPI bits_per_word")?;
            spi_ioctl_write(fd, SPI_IOC_WR_MAX_SPEED_HZ, &cfg.spi_speed_hz)
                .context("failed to set SPI speed")?;

            Ok(Self {
                inner,
                side_id: None,
                speed_hz: cfg.spi_speed_hz,
                bits_per_word: cfg.spi_bits_per_word,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("SPI comms support is only implemented on Linux")
        }
    }

    #[cfg(target_os = "linux")]
    fn transfer(&mut self, tx: &[u8], rx: &mut [u8]) -> anyhow::Result<()> {
        if tx.len() != rx.len() {
            anyhow::bail!("spi transfer tx/rx length mismatch");
        }
        let transfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as u64,
            rx_buf: rx.as_mut_ptr() as u64,
            len: tx.len() as u32,
            speed_hz: self.speed_hz,
            delay_usecs: 0,
            bits_per_word: self.bits_per_word,
            cs_change: 0,
            tx_nbits: 0,
            rx_nbits: 0,
            word_delay_usecs: 0,
            pad: 0,
        };
        let req = spi_ioc_message_request(1);
        let rc = unsafe { libc::ioctl(self.inner.as_raw_fd(), req as _, &transfer) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("spi ioctl transfer failed");
        }
        Ok(())
    }
}

impl CommsDevice for SpiComms {
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            let mut tx = vec![0u8; MAX_PACKET_SIZE + RAW_UART_FRAME_HEADER_SIZE];
            let mut rx = vec![0u8; MAX_PACKET_SIZE + RAW_UART_FRAME_HEADER_SIZE];
            self.transfer(&tx, &mut rx)
                .map_err(|_| TelemetryError::HandlerError("spi transfer failed"))?;
            tx.clear();

            let Some(((RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1), payload)) =
                parse_link_frame(&rx)
            else {
                return Ok(());
            };
            if payload.is_empty() {
                return Ok(());
            }
            if !is_valid_serialized_packet_or_ack(payload) {
                return Ok(());
            }
            tap_non_groundstation_gps_payload(payload, packet_tap);
            ingress_hold::queue(router, side_id, payload, None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "spi comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if payload.is_empty() || payload.len() > MAX_PACKET_SIZE {
            return Err(
                format!("packet too large to send over spi: {} bytes", payload.len()).into(),
            );
        }

        #[cfg(target_os = "linux")]
        {
            let tx = build_raw_uart_frame(payload)?;
            let mut rx = vec![0u8; tx.len()];
            self.transfer(&tx, &mut rx)?;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("spi comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}

// ======================================================================
// CAN Comms Implementation
// ======================================================================

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct CanComms {
    inner: File,
    side_id: Option<RouterSideId>,
    tx_id: u32,
    rx_id: u32,
    rx_seq: Option<u8>,
    rx_expected_chunks: u8,
    rx_received_chunks: u8,
    rx_buf: Vec<u8>,
    tx_seq: u8,
}

impl CanComms {
    pub fn open(cfg: &CanLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let fd = open_can_socket(&cfg.port)?;
            let inner = unsafe { File::from_raw_fd(fd) };
            Ok(Self {
                inner,
                side_id: None,
                tx_id: cfg.can_tx_id,
                rx_id: cfg.can_rx_id,
                rx_seq: None,
                rx_expected_chunks: 0,
                rx_received_chunks: 0,
                rx_buf: Vec::new(),
                tx_seq: 0,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("CAN comms support is only implemented on Linux")
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn reset_rx(&mut self) {
        self.rx_seq = None;
        self.rx_expected_chunks = 0;
        self.rx_received_chunks = 0;
        self.rx_buf.clear();
    }
}

impl CommsDevice for CanComms {
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            let frame = match can_read_frame(self.inner.as_raw_fd()) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(_) => return Err(TelemetryError::HandlerError("can receive failed")),
            };

            if (frame.can_id & CAN_EFF_FLAG) != 0 || (frame.can_id & CAN_ERR_FLAG) != 0 {
                return Ok(());
            }
            if frame.can_id != self.rx_id {
                return Ok(());
            }
            if frame.can_dlc < 4 {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("invalid can fragment header"));
            }

            let seq = frame.data[0];
            let chunk_idx = frame.data[1];
            let total_chunks = frame.data[2];
            let chunk_len = frame.data[3] as usize;

            if chunk_len > 4 || 4 + chunk_len > frame.can_dlc as usize || total_chunks == 0 {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("invalid can fragment size"));
            }

            if chunk_idx == 0 {
                self.rx_seq = Some(seq);
                self.rx_expected_chunks = total_chunks;
                self.rx_received_chunks = 0;
                self.rx_buf.clear();
            }

            if self.rx_seq != Some(seq)
                || self.rx_expected_chunks != total_chunks
                || chunk_idx != self.rx_received_chunks
            {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("out-of-order can fragments"));
            }

            self.rx_buf.extend_from_slice(&frame.data[4..4 + chunk_len]);
            if self.rx_buf.len() > MAX_PACKET_SIZE {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("can packet exceeds max size"));
            }

            self.rx_received_chunks = self.rx_received_chunks.saturating_add(1);
            if self.rx_received_chunks < self.rx_expected_chunks {
                return Ok(());
            }

            let packet = std::mem::take(&mut self.rx_buf);
            self.reset_rx();
            if !is_valid_serialized_packet_or_ack(&packet) {
                return Ok(());
            }
            tap_non_groundstation_gps_payload(&packet, packet_tap);
            ingress_hold::queue(router, side_id, &packet, None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "can comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if payload.is_empty() || payload.len() > MAX_PACKET_SIZE {
            return Err(
                format!("packet too large to send over can: {} bytes", payload.len()).into(),
            );
        }

        #[cfg(target_os = "linux")]
        {
            let total_chunks = payload.len().div_ceil(4) as u8;
            let seq = self.tx_seq;
            self.tx_seq = self.tx_seq.wrapping_add(1);

            for (chunk_idx, chunk) in payload.chunks(4).enumerate() {
                let mut frame = CanFrame {
                    can_id: self.tx_id,
                    can_dlc: (4 + chunk.len()) as u8,
                    ..CanFrame::default()
                };
                frame.data[0] = seq;
                frame.data[1] = chunk_idx as u8;
                frame.data[2] = total_chunks;
                frame.data[3] = chunk.len() as u8;
                frame.data[4..4 + chunk.len()].copy_from_slice(chunk);
                can_write_frame(self.inner.as_raw_fd(), &frame)?;
            }

            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("can comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}

// ======================================================================
//  Dummy Comms (fallback when hardware missing)
// ======================================================================
#[derive(Debug)]
pub struct DummyComms {
    modeled: Option<crate::testing_board_lifecycle::Link>,
    name: &'static str,
    side_id: Option<RouterSideId>,
    discovery_next_announce_ms: u64,
    timesync_next_announce_ms: u64,
    pending_rx: std::collections::VecDeque<sedsnet::packet::Packet>,
    /// A virtual board frame the station's ingress queue had no room for:
    /// offered again before the model is polled for another.
    held_wire: Option<Vec<u8>>,
    /// Mode epoch the testing state above was built under. After a mode
    /// switch the stand-in starts over as if it had been opened in the new
    /// mode (it simulates boards only in testing; elsewhere it stays silent).
    epoch: u64,
}

/// DummyComms stand-ins alive in this process. Normal mode needs every
/// configured link (its old build refused to start without them), so a switch
/// into Normal is refused while any link is a stand-in.
static DUMMY_LINKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub(crate) fn dummy_links() -> usize {
    DUMMY_LINKS.load(std::sync::atomic::Ordering::SeqCst)
}
impl Drop for DummyComms {
    fn drop(&mut self) {
        DUMMY_LINKS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The next virtual board frame to the station's ingress: a frame held back
/// earlier first, else the model's next. An ingress queue that is full or
/// contended keeps the frame for the next call (Ok: the link is
/// backpressured, not broken); it was polled from the model already, so
/// returning the error dropped it. `None`: the model had nothing.
fn offer_model_wire(
    held: &mut Option<Vec<u8>>,
    poll: impl FnOnce() -> TelemetryResult<Option<Vec<u8>>>,
    enqueue: impl FnOnce(&[u8]) -> TelemetryResult<()>,
) -> TelemetryResult<Option<TelemetryResult<()>>> {
    let wire = match held.take() {
        Some(wire) => wire,
        None => match poll()? {
            Some(wire) => wire,
            None => return Ok(None),
        },
    };
    match enqueue(&wire) {
        Err(TelemetryError::Io("shared priority queue saturated" | "rx queue busy")) => {
            *held = Some(wire);
            Ok(Some(Ok(())))
        }
        result => Ok(Some(result)),
    }
}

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

impl DummyComms {
    pub fn new(name: &'static str) -> Self {
        DUMMY_LINKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        DummyComms {
            modeled: Self::modeled_link(name),
            name,
            side_id: None,
            discovery_next_announce_ms: 0,
            timesync_next_announce_ms: 0,
            pending_rx: std::collections::VecDeque::new(),
            held_wire: None,
            epoch: crate::runtime_mode::epoch(),
        }
    }

    fn modeled_link(name: &'static str) -> Option<crate::testing_board_lifecycle::Link> {
        if crate::runtime_mode::is_testing() {
            crate::testing_board_lifecycle::Link::new(name)
        } else {
            None
        }
    }

    /// Rebuild the mode-dependent state when the station mode changed since
    /// this stand-in was opened.
    fn follow_mode(&mut self) {
        let epoch = crate::runtime_mode::epoch();
        if self.epoch != epoch {
            self.epoch = epoch;
            self.modeled = Self::modeled_link(self.name);
            self.discovery_next_announce_ms = 0;
            self.timesync_next_announce_ms = 0;
            self.pending_rx.clear();
            self.held_wire = None;
        }
    }

    fn simulated_discovery_sender(&self) -> &'static str {
        match self.name {
            "Rocket Comms" => crate::types::Board::RFBoard.sender_id(),
            "Umbilical Comms" => crate::types::Board::GatewayBoard.sender_id(),
            _ => crate::types::Board::GroundStation.sender_id(),
        }
    }

    fn simulated_discovery_endpoints(&self) -> &'static [sedsnet::config::DataEndpoint] {
        match self.name {
            "Rocket Comms" => &[
                crate::telemetry_schema::endpoints::FLIGHT_CONTROLLER,
                crate::telemetry_schema::endpoints::FLIGHT_STATE,
                crate::telemetry_schema::endpoints::SD_CARD,
            ],
            "Umbilical Comms" => &[
                crate::telemetry_schema::endpoints::VALVE_BOARD,
                crate::telemetry_schema::endpoints::ACTUATOR_BOARD,
                crate::telemetry_schema::endpoints::ABORT,
                crate::telemetry_schema::endpoints::FLIGHT_STATE,
            ],
            _ => &[],
        }
    }

    fn simulated_timesync_sources(&self) -> &'static [&'static str] {
        match self.name {
            "Rocket Comms" => DUMMY_ROCKET_TIMESYNC_SOURCES,
            "Umbilical Comms" => DUMMY_UMBILICAL_TIMESYNC_SOURCES,
            _ => &[],
        }
    }

    fn simulated_timesync_priority(&self) -> u64 {
        match self.name {
            "Rocket Comms" => 60,
            "Umbilical Comms" => 40,
            _ => 100,
        }
    }

    fn maybe_queue_discovery(&mut self) -> TelemetryResult<()> {
        let now_ms = crate::telemetry_task::get_current_timestamp_ms();
        if now_ms < self.discovery_next_announce_ms {
            return Ok(());
        }

        let sender = self.simulated_discovery_sender();
        let endpoints = self.simulated_discovery_endpoints();
        if !endpoints.is_empty() {
            self.pending_rx
                .push_back(sedsnet::discovery::build_discovery_announce(
                    sender, now_ms, endpoints,
                )?);
        }
        let timesync_sources = self.simulated_timesync_sources();
        if !timesync_sources.is_empty() {
            self.pending_rx
                .push_back(sedsnet::discovery::build_discovery_timesync_sources(
                    sender,
                    now_ms,
                    timesync_sources,
                )?);
        }

        self.discovery_next_announce_ms =
            now_ms.saturating_add(sedsnet::discovery::DISCOVERY_SLOW_INTERVAL_MS);
        Ok(())
    }

    fn maybe_queue_timesync(&mut self) -> TelemetryResult<()> {
        if !crate::telemetry_task::timesync_enabled() {
            return Ok(());
        }

        let now_ms = crate::telemetry_task::get_current_timestamp_ms();
        if now_ms < self.timesync_next_announce_ms {
            return Ok(());
        }

        if !self.simulated_timesync_sources().is_empty() {
            self.pending_rx
                .push_back(sedsnet::timesync::build_timesync_announce_with_sender(
                    self.simulated_discovery_sender(),
                    self.simulated_timesync_priority(),
                    now_ms,
                )?);
        }

        self.timesync_next_announce_ms = now_ms.saturating_add(1_000);
        Ok(())
    }
}

impl CommsDevice for DummyComms {
    fn testing_model_link(&self) -> bool {
        crate::runtime_mode::is_testing() && self.modeled.is_some()
    }

    fn recv_packet(
        &mut self,
        _router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        self.follow_mode();
        if crate::runtime_mode::is_testing() {
            let side_id = self
                .side_id
                .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
            if let Some(model) = &mut self.modeled {
                let time = _router.network_time_ms();
                if let Some(result) = offer_model_wire(
                    &mut self.held_wire,
                    || model.poll(time),
                    |wire| _router.rx_packed_queue_from_side(wire, side_id),
                )? {
                    return result;
                }
            }
            if self.modeled.is_none() {
                self.maybe_queue_discovery()?;
            }
            self.maybe_queue_timesync()?;
            if let Some(pkt) = self.pending_rx.pop_front() {
                let ty = pkt.data_type();
                if !pkt
                    .endpoints()
                    .contains(&crate::telemetry_schema::endpoint("GROUND_STATION"))
                    && (ty == crate::telemetry_schema::data_type("GPS_DATA")
                        || ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER"))
                {
                    packet_tap(&pkt);
                }
                return _router.rx_queue_from_side(pkt, side_id);
            }
            if let Some(pkt) = get_dummy_packet()? {
                let ty = pkt.data_type();
                if !pkt
                    .endpoints()
                    .contains(&crate::telemetry_schema::endpoint("GROUND_STATION"))
                    && (ty == crate::telemetry_schema::data_type("GPS_DATA")
                        || ty == crate::telemetry_schema::data_type("GPS_SATELLITE_NUMBER"))
                {
                    packet_tap(&pkt);
                }
                return _router.rx_queue_from_side(pkt, side_id);
            }
            Ok(())
        } else {
            let _ = _router;
            let _ = packet_tap;
            // In HITL and test fire, dummy comms links are used only as disconnected-link placeholders.
            Ok(())
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.follow_mode();
        let testing = crate::runtime_mode::is_testing();
        if testing && let Some(model) = &mut self.modeled {
            model.send(payload)?;
            return Ok(());
        }
        use sedsnet::wire_format::peek_envelope;

        if testing
            && peek_envelope(payload)
                .map(|envelope| envelope.ty == crate::telemetry_schema::data_type("HEARTBEAT"))
                .unwrap_or(false)
        {
            return Ok(());
        }
        if testing
            && crate::telemetry_task::timesync_enabled()
            && let Ok(pkt) = sedsnet::wire_format::unpack_packet(payload)
            && pkt.data_type() == sedsnet::config::DataType::TimeSyncRequest
            && !self.simulated_timesync_sources().is_empty()
        {
            let req = sedsnet::timesync::decode_timesync_request(&pkt)?;
            let now_ms = crate::telemetry_task::get_current_timestamp_ms();
            let mut response_bytes = Vec::with_capacity(4 * std::mem::size_of::<u64>());
            for word in [req.seq, req.t1_ms, now_ms, now_ms] {
                response_bytes.extend_from_slice(&word.to_le_bytes());
            }
            self.pending_rx.push_back(sedsnet::packet::Packet::new(
                sedsnet::config::DataType::TimeSyncResponse,
                &[sedsnet::config::DataEndpoint::TimeSync],
                self.simulated_discovery_sender(),
                now_ms,
                response_bytes.into(),
            )?);
            return Ok(());
        }
        static LAST_LOG_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static LOG_INTERVAL_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        static LOG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

        let enabled = *LOG_ENABLED
            .get_or_init(|| std::env::var("GS_DUMMY_RADIO_LOG").ok().as_deref() != Some("0"));
        if enabled {
            let interval_ms = *LOG_INTERVAL_MS.get_or_init(|| {
                std::env::var("GS_DUMMY_RADIO_LOG_INTERVAL_MS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(60_000)
                    .clamp(1_000, 3_600_000)
            });
            let now_ms = crate::telemetry_task::get_current_timestamp_ms();
            let prev = LAST_LOG_MS.load(std::sync::atomic::Ordering::Relaxed);
            if now_ms.saturating_sub(prev) >= interval_ms {
                LAST_LOG_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
                gs_debug_println!(
                    "DummyComms: dropping {} bytes of outgoing telemetry send from {}",
                    payload.len(),
                    self.name
                );
            }
        }
        Ok(())
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}

#[cfg(target_os = "linux")]
const SPI_IOC_MAGIC: u8 = b'k';
#[cfg(target_os = "linux")]
const I2C_M_RD: u16 = 0x0001;
#[cfg(target_os = "linux")]
const I2C_RDWR: libc::c_ulong = 0x0707;
#[cfg(target_os = "linux")]
const SPI_IOC_WR_MODE: libc::c_ulong = ioc_write::<u8>(SPI_IOC_MAGIC, 1);
#[cfg(target_os = "linux")]
const SPI_IOC_WR_BITS_PER_WORD: libc::c_ulong = ioc_write::<u8>(SPI_IOC_MAGIC, 3);
#[cfg(target_os = "linux")]
const SPI_IOC_WR_MAX_SPEED_HZ: libc::c_ulong = ioc_write::<u32>(SPI_IOC_MAGIC, 4);

#[cfg(target_os = "linux")]
const IOC_NRBITS: u32 = 8;
#[cfg(target_os = "linux")]
const IOC_TYPEBITS: u32 = 8;
#[cfg(target_os = "linux")]
const IOC_SIZEBITS: u32 = 14;
#[cfg(target_os = "linux")]
const IOC_NRSHIFT: u32 = 0;
#[cfg(target_os = "linux")]
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
#[cfg(target_os = "linux")]
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
#[cfg(target_os = "linux")]
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
#[cfg(target_os = "linux")]
const IOC_WRITE: u32 = 1;

#[cfg(target_os = "linux")]
const CAN_EFF_FLAG: u32 = 0x8000_0000;
#[cfg(target_os = "linux")]
const CAN_ERR_FLAG: u32 = 0x2000_0000;
#[cfg(target_os = "linux")]
const PF_CAN_VALUE: libc::c_int = 29;
#[cfg(target_os = "linux")]
const AF_CAN_VALUE: libc::sa_family_t = 29;
#[cfg(target_os = "linux")]
const CAN_RAW_PROTOCOL: libc::c_int = 1;

#[cfg(target_os = "linux")]
#[repr(C)]
struct SpiIocTransfer {
    tx_buf: u64,
    rx_buf: u64,
    len: u32,
    speed_hz: u32,
    delay_usecs: u16,
    bits_per_word: u8,
    cs_change: u8,
    tx_nbits: u8,
    rx_nbits: u8,
    word_delay_usecs: u8,
    pad: u8,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrCan {
    can_family: libc::sa_family_t,
    can_ifindex: libc::c_int,
    addr: [u8; 8],
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

#[cfg(target_os = "linux")]
fn is_i2c_idle_read_error(err: &(dyn Error + 'static)) -> bool {
    err.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
        .is_some_and(|code| {
            code == libc::ETIMEDOUT || code == libc::EREMOTEIO || code == libc::ENXIO
        })
}

#[cfg(target_os = "linux")]
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_i2c_slot_roundtrip() {
        let raw = encode_i2c_slot(I2C_KIND_DATA, I2C_FLAG_START, 7, 0, 99, b"hello");
        let decoded = decode_i2c_slot(&raw).unwrap().unwrap();
        assert_eq!(decoded.kind, I2C_KIND_DATA);
        assert_eq!(decoded.flags, I2C_FLAG_START);
        assert_eq!(decoded.transfer_id, 7);
        assert_eq!(decoded.offset, 0);
        assert_eq!(decoded.total_len, 99);
        assert_eq!(decoded.data, b"hello");
    }

    #[test]
    fn i2c_rx_assembly_reassembles_multislot_transfer() {
        let first = decode_i2c_slot(&encode_i2c_slot(
            I2C_KIND_DATA,
            I2C_FLAG_START,
            11,
            0,
            20,
            b"abcdefghijklmn",
        ))
        .unwrap()
        .unwrap();
        let second = decode_i2c_slot(&encode_i2c_slot(
            I2C_KIND_DATA,
            I2C_FLAG_END,
            11,
            14,
            20,
            b"opqrst",
        ))
        .unwrap()
        .unwrap();

        let mut assembly = I2cRxAssembly::new(&first).unwrap();
        let payload = assembly.push(&second).unwrap().unwrap();
        assert_eq!(payload, b"abcdefghijklmnopqrst");
    }

    #[test]
    fn i2c_rx_assembly_timeout_tracks_slot_activity_not_total_duration() {
        let first = decode_i2c_slot(&encode_i2c_slot(
            I2C_KIND_DATA,
            I2C_FLAG_START,
            19,
            0,
            28,
            b"abcdefghijklmn",
        ))
        .unwrap()
        .unwrap();
        let second = decode_i2c_slot(&encode_i2c_slot(
            I2C_KIND_DATA,
            0,
            19,
            14,
            28,
            b"opqrstuvwxyz12",
        ))
        .unwrap()
        .unwrap();

        let mut assembly = I2cRxAssembly::new(&first).unwrap();
        let old_start = Instant::now() - I2C_PARTIAL_PACKET_TIMEOUT * 4;
        assembly.last_activity_at = old_start;
        let active_now = Instant::now();
        assert!(assembly.push_at(&second, active_now).unwrap().is_none());
        assert!(
            !assembly
                .inactive_at(active_now + I2C_PARTIAL_PACKET_TIMEOUT - Duration::from_millis(1))
        );
        assert!(assembly.inactive_at(active_now + I2C_PARTIAL_PACKET_TIMEOUT));
    }

    #[test]
    fn timed_out_i2c_read_is_treated_as_idle() {
        let err = std::io::Error::from_raw_os_error(libc::ETIMEDOUT);
        assert!(is_i2c_idle_read_error(&err));
    }

    #[test]
    fn pico_i2c_data_payload_uses_the_common_link_envelope() {
        let payload = b"sedsnet";
        let framed = build_raw_uart_frame(payload).unwrap();
        assert_eq!(&framed[..4], &[0xA5, 0x5A, 7, 0]);
        let (kind, decoded) = parse_link_frame(&framed).unwrap();
        assert_eq!(kind, (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1));
        assert_eq!(decoded, payload);
    }
}

#[cfg(test)]
mod raw_uart_tests {
    use super::*;
    #[cfg(target_os = "linux")]
    fn completed_legacy374_fixture(
        framing: bool,
    ) -> (UartComms, crate::rrls::Shared, serialport::TTYPort, Instant) {
        crate::telemetry_schema::initialize().unwrap();
        let fixture = include_bytes!("comms/fixtures/legacy374-settings-body.bin");
        // The captured RR v1 SETTINGS envelope's body, re-wrapped as RR v2.
        let settings_body = &fixture[4..fixture.len() - 4];
        let legacy_wire = crate::rrls::encode(10, settings_body);
        let legacy = &legacy_wire[..];
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        {
            let mut mesh = shared.lock().unwrap();
            let health = mesh.begin_transmission(0).unwrap();
            mesh.finish_transmission(health, true);
            let mut ready = 1u32.to_le_bytes().to_vec();
            ready.extend(0u32.to_le_bytes());
            mesh.incoming(true, &crate::rrls::encode(7, &ready), 0);
            if framing {
                mesh.enable_settings_framing();
                assert!(mesh.queue_operating_mode_reply(settings_body, 0));
            } else {
                assert!(mesh.queue_settings(settings_body, 0));
            }
        }
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(32_000, 15, 16));
        if framing {
            uart.service_background_transmit().unwrap();
            let mut probe = vec![0; 56];
            peer.read_exact(&mut probe).unwrap();
            assert_eq!(
                crate::rrls::decode(&probe[4..]).map(|(kind, _)| kind),
                Some(15),
                "real negotiation probe"
            );
            assert_eq!(probe[5], 0x10);
            // No OFFER is supplied. The same actual framer must select Legacy
            // after its 750 ms completed-probe timeout, not an unnegotiated send.
            std::thread::sleep(Duration::from_millis(770));
        }
        let started = Instant::now();
        uart.service_background_transmit().unwrap();
        let mut actual = vec![0; legacy.len() + 4];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, build_raw_uart_command_frame(legacy).unwrap());
        assert_eq!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ordinary_service_credit_ms(),
            0,
            "whole legacy SETTINGS cannot fund the55ms ordinary bank"
        );
        (uart, shared, peer, started)
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn legacy374_completed_mesh_owner_allows_fresh_canonical_control_without_funding_bank() {
        assert_legacy374_completed_control(false);
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn negotiated_timeout_legacy374_completed_owner_allows_fresh_canonical_control() {
        assert_legacy374_completed_control(true);
    }
    #[cfg(target_os = "linux")]
    fn assert_legacy374_completed_control(framing: bool) {
        let (mut uart, shared, mut peer, started) = completed_legacy374_fixture(framing);
        let command = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            30_000,
            vec![14].into(),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&command);
        let fixture = include_bytes!("comms/fixtures/legacy374-settings-body.bin");
        let legacy = crate::rrls::encode(10, &fixture[4..fixture.len() - 4]);
        assert!(
            !uart.transmit_ready_for(255, &legacy),
            "opaque SETTINGS is not a control beneficiary"
        );
        assert!(!uart.transmit_ready_for(255, b"\x61opaque"));
        let mut corrupt = bytes.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(
            !uart.transmit_ready_for(255, &corrupt),
            "CRC corruption cannot claim the permit"
        );
        let deadline = started + Duration::from_millis(200);
        while !uart.transmit_ready_for(255, &bytes) {
            assert!(
                Instant::now() < deadline,
                "actual completed legacy374 owner still blocks after existing quiet"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.elapsed() >= Duration::from_millis(88),
            "new permit must wait for existing stopbit+quiet, not within-burst shortcut"
        );
        assert!(
            !uart
                .write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready_for(Instant::now(), None, true),
            "fixture must still be earlier than650−155ms"
        );
        let expected = {
            let mesh = shared.lock().unwrap();
            build_raw_uart_command_frame(&mesh.local_tx(false, &bytes, mesh.now()).unwrap().bytes)
                .unwrap()
        };
        uart.send_data_with_priority(&bytes, 255).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected, "every original command byte preserved");
        assert!(
            !uart.transmit_ready_for(255, &bytes),
            "same-ID retry cannot borrow again"
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn completed_owner_keeps_all_owner_receipts_with_same_ack_for_and_distinct_nonces() {
        let (mut uart, shared, mut peer, _) = completed_legacy374_fixture(false);
        let ack_for = 0x3448f8465a7762b6u64;
        let frames = [("RF", 1u16), ("FC", 2), ("RF", 3)].map(|(sender, nonce)| {
            serialize::pack_packet(
                &Packet::new_with_nonce(
                    sedsnet::config::DataType::ReliableAck,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    sender,
                    30_000,
                    nonce,
                    std::sync::Arc::from(ack_for.to_le_bytes()),
                )
                .unwrap(),
            )
        });
        assert!(frames[0] != frames[1] && frames[0] != frames[2]);
        for bytes in frames {
            assert_eq!(
                radio_packet_boundary_contract(254, &bytes),
                Some((ack_for, true))
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while !uart.transmit_ready_for(254, &bytes) {
                assert!(
                    Instant::now() < deadline,
                    "another owner or nonce was semantically suppressed"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let expected = {
                let mesh = shared.lock().unwrap();
                build_raw_uart_command_frame(
                    &mesh.local_tx(false, &bytes, mesh.now()).unwrap().bytes,
                )
                .unwrap()
            };
            uart.send_data_with_priority(&bytes, 254).unwrap();
            let mut actual = vec![0; expected.len()];
            peer.read_exact(&mut actual).unwrap();
            assert_eq!(
                actual, expected,
                "every distinct owner/nonce receipt must reach UART unchanged"
            );
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn late_sibling_actual_uart_captured117_and_metadata_limits() {
        crate::mode_suite!(Hitl);
        const CHILD: &str = "GS_LATE_SIBLING_PTY_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::late_sibling_actual_uart_captured117_and_metadata_limits";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-late-sibling-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let set_clock = |n: u64| std::fs::write(&clock, n.to_string()).unwrap();
        let und = include_bytes!("comms/late_sibling_fixtures/und.bin").to_vec();
        let fc = include_bytes!("comms/late_sibling_fixtures/fc.bin").to_vec();
        for p in [&und, &fc] {
            assert!(is_radio_batch_command(255, p));
        }
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(30)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        {
            let mut state = uart.write_lock.lock().unwrap();
            let mut cap = rfd_capacity::Capacity::new(64000, 15, 16);
            cap.committed(Instant::now(), Some(30000), 21);
            state.wire.committed(30000, 21, 115200);
            cap.drained_virtual(state.wire.stop_us());
            state.radio_capacity = Some(cap);
        }
        // Each captured SDK frame travels in the self-checked mesh envelope
        // (one marker byte) inside the 4-byte link header: 48 + 55 UART bytes.
        let frame_len =
            |p: &[u8]| p.len() + RAW_UART_FRAME_HEADER_SIZE + crate::rrls::RR_SELF_CHECKED_OVERHEAD;
        let (und_len, fc_len) = (frame_len(&und), frame_len(&fc));
        assert_eq!(uart.command_batch_frame_len(255, &und), Some(und_len));
        assert_eq!(uart.command_batch_frame_len(255, &fc), Some(fc_len));
        set_clock(30001);
        uart.send_data_with_priority(&und, 255).unwrap();
        let mut first = vec![0; und_len];
        peer.read_exact(&mut first).unwrap();
        set_clock(30060);
        assert!(!uart.transmit_ready_for(255, &fc));
        assert!(uart.send_data_with_priority(&fc, 255).is_err());
        set_clock(30061);
        assert!(uart.transmit_ready_for(255, &fc));
        assert!(!uart.transmit_ready_for(255, &und));
        let ordered = serialize::pack_packet_with_reliable(
            &serialize::unpack_packet(&fc).unwrap(),
            serialize::ReliableHeader {
                flags: 0,
                seq: 7,
                ack: 0,
            },
        );
        assert!(!uart.transmit_ready_for(255, &ordered));
        assert!(
            uart.send_command_batch(&[(255, &und), (255, &fc)]).is_err(),
            "remainingone slot mustnotauthorizeanotherpair"
        );
        // Fully encoded routed bytes, rather than the canonical payload size,
        // determine the128B limit. Find a valid129B total in this SDKprofile.
        let oversized = (1..80)
            .find_map(|n| {
                [1u64, 128, 16384, 2097152, 268435456]
                    .into_iter()
                    .find_map(|ts| {
                        let endpoints = (0..n)
                            .map(|i| sedsnet::config::DataEndpoint(1000 + i))
                            .collect::<Vec<_>>();
                        let packet = Packet::new(
                            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                            &endpoints,
                            "GS",
                            ts,
                            std::sync::Arc::from([1u8]),
                        )
                        .ok()?;
                        let bytes = serialize::pack_packet(&packet).to_vec();
                        (uart.command_batch_frame_len(255, &bytes) == Some(129 - und_len))
                            .then_some(bytes)
                    })
            })
            .expect("valid canonical routed sibling fixture one byte over the pair limit");
        assert!(und_len + uart.command_batch_frame_len(255, &oversized).unwrap() == 129);
        assert!(!uart.transmit_ready_for(255, &oversized));
        assert!(uart.send_data_with_priority(&oversized, 255).is_err());
        let mut probe = [0];
        assert!(
            peer.read(&mut probe).is_err(),
            "refusedmetadata/pair/129Brequests mustnotwriteanyprefix"
        );
        let mut worker_tx = uart.try_clone_tx().unwrap().unwrap();
        assert!(worker_tx.transmit_ready_for(255, &fc));
        worker_tx.send_data_with_priority(&fc, 255).unwrap();
        let mut second = vec![0; fc_len];
        peer.read_exact(&mut second).unwrap();
        let expected = |p: &[u8]| {
            let mesh = uart.recovery.as_ref().unwrap().lock().unwrap();
            build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes)
                .unwrap()
        };
        assert_eq!(first, expected(&und));
        assert_eq!(second, expected(&fc));
        assert!(!uart.transmit_ready_for(255, &und));
        assert!(!uart.transmit_ready_for(255, &fc));
        // The pair's air debt: (48+16) + (55+16) bytes at 15% of 64 kbit/s.
        // (Under the 8-byte RR v1 envelope the same pair was 55+62 = 117 UART
        // bytes and cleared at 30156.)
        set_clock(30144);
        assert!(!uart.transmit_ready_for(255, &fc));
        set_clock(30145);
        assert!(uart.transmit_ready_for(255, &fc));
    }

    use std::sync::{Arc, Mutex};

    #[test]
    fn receipt_promotion_requires_a_valid_canonical_ack_despite_priority_cap() {
        crate::telemetry_schema::initialize().unwrap();
        let packet = sedsnet::packet::Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[sedsnet::config::DataEndpoint::TelemetryError],
            "RF",
            1,
            42u64.to_le_bytes().to_vec().into(),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&packet);
        assert!(is_radio_packet_receipt(254, &bytes));
        assert!(is_radio_packet_receipt(255, &bytes));
        assert!(!is_radio_packet_receipt(0, &bytes));
        let mut corrupt = bytes.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(!is_radio_packet_receipt(255, &corrupt));
        // A CRC-valid ACK whose payload is one byte short of a packet ID.
        let mut malformed = bytes.to_vec();
        malformed.truncate(malformed.len() - 4);
        malformed.pop();
        malformed.extend_from_slice(&crc32fast::hash(&malformed).to_le_bytes());
        assert!(!is_radio_packet_receipt(255, &malformed));
        assert!(!is_radio_packet_receipt(255, b"\x61\x01\x08 fake ack"));
        assert!(!is_radio_packet_receipt(
            255,
            &crate::rrls::encode(6, b" fake ack")
        ));
        let hop_ack = serialize::pack_reliable_ack(
            "RF",
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            1,
            1,
        );
        assert!(
            !is_radio_packet_receipt(255, &hop_ack),
            "the separate allowance is only for canonical ReliableAck receipts"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn virtual_uart_direct_and_mesh_close_wait_for_accumulated_stop() {
        crate::mode_suite!(Hitl);
        const CHILD: &str = "GS_ACCUMULATED_UART_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::virtual_uart_direct_and_mesh_close_wait_for_accumulated_stop";
        if std::env::var_os(CHILD).is_none() {
            let path =
                std::env::temp_dir().join(format!("gs-wire-clock-{}.txt", std::process::id()));
            std::fs::write(&path, "9080").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &path)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(path);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let packet = Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[sedsnet::config::DataEndpoint::TelemetryError],
            "RF",
            1,
            42u64.to_le_bytes().to_vec().into(),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&packet);
        for mesh_path in [false, true] {
            let (mut peer, port) = serialport::TTYPort::pair().unwrap();
            peer.set_timeout(Duration::from_secs(1)).unwrap();
            let (mut uart, _, _) = recovery_uart_fixture(port);
            uart.recovery = None;
            let expected = if mesh_path {
                let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 1);
                let mut health = 1u32.to_le_bytes().to_vec();
                health.extend_from_slice(&0u32.to_le_bytes());
                health.push(0);
                let health = crate::rrls::encode(0, &health);
                mesh.incoming(true, &health, 9080);
                mesh.incoming(false, &bytes, 9080);
                let tx = mesh.begin_transmission(9080).unwrap();
                let expected = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
                mesh.finish_transmission(tx, false);
                uart.recovery = Some(Arc::new(Mutex::new(mesh)));
                expected
            } else {
                build_raw_uart_frame(&bytes).unwrap()
            };
            let length = expected.len();
            let reader = std::thread::spawn(move || {
                let mut out = vec![0; length];
                peer.read_exact(&mut out).unwrap();
                (out, peer)
            });
            {
                let mut state = uart.write_lock.lock().unwrap();
                let mut cap = rfd_capacity::Capacity::new(64_000, 35, 16);
                state.wire.committed(9080, 75, 115_200);
                cap.committed(Instant::now(), Some(9080), 75);
                cap.drained_virtual(state.wire.stop_us());
                state.radio_capacity = Some(cap);
            }
            if mesh_path {
                uart.flush_recovery_output(0).unwrap();
            } else {
                uart.send_data_with_priority(&bytes, 254).unwrap();
            }
            let state = uart.write_lock.lock().unwrap();
            let until = state.wire.stop_us().div_ceil(1000) + 55;
            let cap = state.radio_capacity.as_ref().unwrap();
            assert!(
                !cap.ready(Instant::now(), Some(until - 1)),
                "path={mesh_path}"
            );
            assert!(cap.ready(Instant::now(), Some(until)), "path={mesh_path}");
            assert_eq!(reader.join().unwrap().0, expected);
        }
    }

    #[test]
    #[cfg(unix)]
    fn uart_receipt_promotion_survives_the_trusted_mesh_priority_cap() {
        crate::telemetry_schema::initialize().unwrap();
        let packet = sedsnet::packet::Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[sedsnet::config::DataEndpoint::TelemetryError],
            "RF",
            1,
            42u64.to_le_bytes().to_vec().into(),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&packet);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        let length = bytes.len() + 4;
        let reader = std::thread::spawn(move || {
            let mut out = vec![0; length];
            peer.read_exact(&mut out).unwrap();
            (peer, out)
        });
        let mut cap = rfd_capacity::Capacity::new(64_000, 35, 16);
        cap.close_packet_batch(Instant::now(), None);
        uart.write_lock.lock().unwrap().radio_capacity = Some(cap);
        uart.send_data_with_priority(&bytes, 254).unwrap();
        let completed = Instant::now();
        let state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        assert!(!cap.ready(completed + Duration::from_millis(40), None));
        assert!(cap.ready(completed + Duration::from_millis(80), None));
        let (_peer, actual) = reader.join().unwrap();
        assert_eq!(actual, build_raw_uart_frame(&bytes).unwrap());
    }

    #[test]
    fn packet_boundary_uses_trusted_command_priority_and_actual_schema_reliability() {
        crate::telemetry_schema::initialize().unwrap();
        let wire = |name: &str, size: usize| {
            let packet = Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "GS",
                1,
                vec![0; size].into(),
            )
            .unwrap();
            sedsnet::wire_format::pack_packet(&packet)
        };
        for (name, size) in [
            ("FLIGHT_COMMAND", 1),
            ("FLIGHT_STATE", 1),
            ("AV_BAY_UNDERGLOW", 1),
            ("FLIGHT_BUZZER", 1),
        ] {
            let packet = wire(name, size);
            assert!(
                closes_radio_packet_batch(255, &packet),
                "{name} unsequenced canonical commands retain schema delivery intent"
            );
            assert!(
                !closes_radio_packet_batch(0, &packet),
                "untrusted/default priority must not close {name}"
            );
        }
        for (name, size) in [("HEARTBEAT", 0), ("GPS_DATA", 12), ("IMU_DATA", 24)] {
            assert!(
                !closes_radio_packet_batch(255, &wire(name, size)),
                "routine {name} must keep batching"
            );
        }
        let ack = sedsnet::wire_format::pack_reliable_ack(
            "RF",
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            1,
            1,
        );
        assert!(closes_radio_packet_batch(255, &ack));
        assert!(!closes_radio_packet_batch(255, b"\x61 opaque bootstrap"));
        assert!(!closes_radio_packet_batch(
            255,
            &crate::rrls::encode(0, b" health")
        ));
    }

    #[test]
    #[cfg(unix)]
    fn successful_critical_uart_write_flushes_without_changing_ordinary_batching() {
        crate::telemetry_schema::initialize().unwrap();
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1,
            vec![0; 1].into(),
        )
        .unwrap();
        let bytes = sedsnet::wire_format::pack_packet(&packet);
        for priority in [0, 200] {
            let (mut peer, port) = serialport::TTYPort::pair().unwrap();
            peer.set_timeout(Duration::from_secs(1)).unwrap();
            let (mut uart, _, _) = recovery_uart_fixture(port);
            uart.recovery = None;
            uart.write_lock.lock().unwrap().radio_capacity =
                Some(rfd_capacity::Capacity::new(64_000, 35, 16));
            let length = bytes.len() + 4;
            let reader = std::thread::spawn(move || {
                let mut out = vec![0; length];
                peer.read_exact(&mut out).unwrap();
                (out, peer)
            });
            uart.send_data_with_priority(&bytes, priority).unwrap();
            let completed = Instant::now();
            let state = uart.write_lock.lock().unwrap();
            let cap = state.radio_capacity.as_ref().unwrap();
            assert_eq!(
                cap.ready(completed + Duration::from_millis(40), None),
                priority == 0
            );
            assert!(cap.ready(completed + Duration::from_millis(80), None));
            assert_eq!(
                cap.ordinary_service_credit_ms() > 0,
                priority == 0,
                "only completed ordinary IO funds another close, including on wall-clock UART"
            );
            assert_eq!(
                reader.join().unwrap().0,
                build_raw_uart_frame(&bytes).unwrap()
            );
        }
    }
    #[test]
    #[cfg(unix)]
    fn critical_uart_borrows_bulk_debt_once_and_preserves_exact_wire_bytes() {
        crate::telemetry_schema::initialize().unwrap();
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1,
            vec![0; 1].into(),
        )
        .unwrap();
        let bytes = sedsnet::wire_format::pack_packet(&packet);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        let base = Instant::now() - Duration::from_millis(35);
        let mut capacity = rfd_capacity::Capacity::new(64_000, 15, 16);
        capacity.committed(base, None, 204);
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        assert!(!uart.transmit_ready());
        assert!(uart.transmit_ready_for(200, &bytes));
        assert!(
            uart.transmit_ready_for(200, &bytes),
            "readiness alone cannot consume the one loan"
        );
        let expected = build_raw_uart_frame(&bytes).unwrap();
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut out = vec![0; length];
            peer.read_exact(&mut out).unwrap();
            (out, peer)
        });
        uart.send_data_with_priority(&bytes, 200).unwrap();
        assert!(
            !uart.transmit_ready_for(200, &bytes),
            "another critical frame cannot borrow before debt repayment"
        );
        let state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        let cost = ((length + 16) * 8000).div_ceil(9600) as u64;
        assert!(!cap.ready(base + Duration::from_millis(183 + cost), None));
        assert!(cap.ready(base + Duration::from_millis(184 + cost), None));
        assert_eq!(reader.join().unwrap().0, expected);
    }

    #[test]
    #[cfg(unix)]
    fn rejected_critical_uart_write_cannot_close_or_charge_a_batch() {
        crate::telemetry_schema::initialize().unwrap();
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1,
            vec![0; 1].into(),
        )
        .unwrap();
        let bytes = sedsnet::wire_format::pack_packet(&packet);
        let (peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 35, 16));
        drop(peer);
        assert!(uart.send_data_with_priority(&bytes, 200).is_err());
        assert!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready(Instant::now(), None),
            "failed IO must not create airtime or a packet boundary reservation"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn hardware_flow_control_preserves_termios_and_fails_closed_without_cts_status() {
        let (peer, port) = serialport::TTYPort::pair().unwrap();
        for hardware in [true, false] {
            configure_linux_raw_serial(port.as_raw_fd(), 115200, hardware).unwrap();
            let mut tty: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(port.as_raw_fd(), &mut tty) }, 0);
            assert_eq!(tty.c_cflag & libc::CRTSCTS != 0, hardware);
            assert_eq!(tty.c_cflag & libc::CSIZE, libc::CS8);
            assert_eq!(tty.c_iflag, 0, "raw bytes must not be translated");
        }
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        assert!(uart.poll_hardware_flow_control().unwrap());
        uart.hardware_flow_control = true;
        assert!(!uart.transmit_ready());
        let clone = uart.try_clone_tx().unwrap().unwrap();
        assert!(
            !clone.transmit_ready(),
            "clone must share the CTS admission gate"
        );
        uart.write_lock.lock().unwrap().cts_ready = true;
        assert!(uart.transmit_ready());
        // Linux PTYs have no modem-status pins. A failed status query must
        // clear stale readiness and leave every output byte unsubmitted.
        assert!(uart.poll_hardware_flow_control().is_err());
        assert!(!uart.transmit_ready());
        assert!(uart.send_data_with_priority(b"not submitted", 200).is_err());
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
    }

    #[cfg(unix)]
    pub(super) fn recovery_uart_fixture(
        port: serialport::TTYPort,
    ) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Primary, 1);
        mesh.tick(0);
        let transmission = mesh.begin_transmission(0).expect("initial health frame");
        let frame = transmission.frame();
        assert!(frame.command);
        let expected = build_raw_uart_command_frame(&frame.bytes).unwrap();
        mesh.finish_transmission(transmission, false);
        let shared = Arc::new(Mutex::new(mesh));
        let uart = UartComms {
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
            protocol: SerialProtocol::RawUart,
            recovery: Some(shared.clone()),
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 115200,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        };
        (uart, shared, expected)
    }

    #[cfg(target_os = "linux")]
    fn primary_ordinary_arbitration_fixture(
        port: serialport::TTYPort,
    ) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
        let (uart, shared, _) = recovery_uart_fixture(port);
        let expected = {
            let mut mesh = shared.lock().unwrap();
            let health = mesh.begin_transmission(0).unwrap();
            mesh.finish_transmission(health, true);
            let mut ready = 1u32.to_le_bytes().to_vec();
            ready.extend(0u32.to_le_bytes());
            mesh.incoming(true, &crate::rrls::encode(7, &ready), 0);
            assert!(mesh.queue_settings(b"TC04 opaque original owner", 0));
            let owner = mesh.begin_transmission(0).unwrap();
            let wire = build_raw_uart_command_frame(&owner.frame().bytes).unwrap();
            mesh.finish_transmission(owner, false);
            wire
        };
        (uart, shared, expected)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn primary_rx_cannot_start_zero_written_or_restored_ordinary_owner() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut rx, shared, expected) = primary_ordinary_arbitration_fixture(port);
        let mut tx = rx.try_clone_tx().unwrap().unwrap();
        let owner = shared.lock().unwrap().begin_transmission(0).unwrap();
        rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO)
            .unwrap();
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "RX cannot resume another clone's zero-written reservation"
        );
        shared.lock().unwrap().finish_transmission(owner, false);
        rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO)
            .unwrap();
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "restored ordinary owner still requires TX arbitration"
        );
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![0; length];
            peer.read_exact(&mut bytes).unwrap();
            // Keep the stable PTY peer alive through the writer's final
            // drain/ioctl; closing it immediately after read races EIO.
            (bytes, peer)
        });
        tx.service_background_transmit().unwrap();
        assert_eq!(reader.join().unwrap().0, expected);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn primary_rx_cannot_interleave_with_partial_ordinary_error_and_retains_exact_owner() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(2)).unwrap();
        let (mut rx, shared, expected) = primary_ordinary_arbitration_fixture(port);
        let mut tx = rx.try_clone_tx().unwrap().unwrap();
        let write_started = Instant::now();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
        let writer = std::thread::spawn(move || {
            struct Reset;
            impl Drop for Reset {
                fn drop(&mut self) {
                    SCALAR_UART_WRITE_BUDGET.with(|v| v.set(None));
                }
            }
            // -1 scopes the syscall limit to this test thread's single actual
            // cloned CommsDevice, whose private fd is intentionally erased.
            SCALAR_UART_WRITE_BUDGET.with(|v| v.set(Some((-1, 7))));
            SCALAR_UART_AFTER_WRITE_PAUSE
                .with(|v| *v.borrow_mut() = Some((accepted_tx, resume_rx)));
            let _reset = Reset;
            tx.service_background_transmit()
        });
        assert_eq!(accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 7);
        let mut prefix = [0; 7];
        peer.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, &expected[..7]);
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let reader = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            let result = rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO);
            done_tx.send(result.is_ok()).unwrap();
            rx
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(25)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "RX cannot insert another frame into an active counted write"
        );
        resume_tx.send(()).unwrap();
        assert!(
            writer.join().unwrap().is_err(),
            "terminal partial write is not logical completion"
        );
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        let rx = reader.join().unwrap();
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "RX does not restart the restored ordinary owner after the failed prefix"
        );
        let mut mesh = shared.lock().unwrap();
        let owner = mesh
            .begin_transmission(0)
            .expect("whole exact owner retained for conservative retry");
        assert_eq!(
            build_raw_uart_command_frame(&owner.frame().bytes).unwrap(),
            expected
        );
        mesh.finish_transmission(owner, false);
        drop(mesh);
        let state = rx.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        assert!(
            !cap.ready(write_started, crate::simulation_clock_ms()),
            "physical prefix charges its original reservation; elapsed timeout is not a debt refund"
        );
        assert_eq!(
            cap.ordinary_service_credit_ms(),
            0,
            "partial owner earns no completion credit"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn primary_common_background_selection_sends_one_owner_and_preserves_mode_progress() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (uart, shared, _) = recovery_uart_fixture(port);
        let (expected, expected_mode) = {
            let mut mesh = shared.lock().unwrap();
            let health = mesh.begin_transmission(0).unwrap();
            mesh.finish_transmission(health, true);
            assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 0));
            let mode = mesh.begin_mode_reply_transmission(0).unwrap();
            let expected_mode = build_raw_uart_command_frame(&mode.frame().bytes).unwrap();
            mesh.finish_transmission(mode, false);
            let mut cp = vec![0; 132];
            cp[..4].copy_from_slice(b"CP\x01\x00");
            assert!(
                mesh.queue_command_proxy(&cp, 0),
                "structurally admitted host metadata only; no authenticated execution"
            );
            assert!(
                mesh.begin_mode_reply_transmission(0).is_none(),
                "existing protected host-control precedence is preserved"
            );
            let owner = mesh.begin_transmission(0).unwrap();
            assert_eq!(crate::rrls::kind_of(&owner.frame().bytes), Some(11));
            let expected = build_raw_uart_command_frame(&owner.frame().bytes).unwrap();
            mesh.finish_transmission(owner, false);
            (expected, expected_mode)
        };
        let mut tx = uart.try_clone_tx().unwrap().unwrap();
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![0; length];
            peer.read_exact(&mut bytes).unwrap();
            (peer, bytes)
        });
        tx.service_background_transmit().unwrap();
        let (mut peer, bytes) = reader.join().unwrap();
        assert_eq!(bytes, expected);
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "one common SDK decision authorizes exactly one Mesh owner"
        );
        {
            let mut mesh = shared.lock().unwrap();
            let retained = mesh
                .begin_mode_reply_transmission(0)
                .expect("finite protected cohort retains the exact mode for a later funded turn");
            assert_eq!(
                build_raw_uart_command_frame(&retained.frame().bytes).unwrap(),
                expected_mode
            );
            mesh.finish_transmission(retained, false);
        }
        let length = expected_mode.len();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![0; length];
            peer.read_exact(&mut bytes).unwrap();
            // Keep the stable PTY peer alive through the writer's final
            // drain/ioctl; closing it immediately after read races EIO.
            (bytes, peer)
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while !tx.transmit_ready() {
            assert!(
                Instant::now() < deadline,
                "existing quota must repay without a larger loan"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        tx.service_background_transmit().unwrap();
        assert_eq!(reader.join().unwrap().0, expected_mode);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn background_mode_reply_uses_existing_shared_quota_without_early_loan() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(10)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        {
            let mut mesh = shared.lock().unwrap();
            let health = mesh.begin_transmission(0).unwrap();
            mesh.finish_transmission(health, true);
            assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 0));
            let owner = mesh
                .begin_mode_reply_transmission(0)
                .expect("mode is otherwise eligible");
            mesh.finish_transmission(owner, false);
        }
        uart.enable_radio_capacity_control();
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_mut()
            .unwrap()
            .committed(Instant::now(), None, u16::MAX as usize);
        let mut tx = uart.try_clone_tx().unwrap().unwrap();
        tx.service_background_transmit().unwrap();
        assert!(!tx.transmit_ready());
        let error = tx.send_data(b"SDK").unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let mut byte = [0];
        assert!(
            peer.read(&mut byte).is_err(),
            "neither mode nor SDK bypasses owed airtime"
        );
        let mut mesh = shared.lock().unwrap();
        let owner = mesh
            .begin_mode_reply_transmission(0)
            .expect("quota refusal retains exact mode owner");
        mesh.finish_transmission(owner, false);
    }
    #[test]
    #[cfg(unix)]
    fn one_physical_quota_gates_both_mesh_reservation_and_sdk_offload() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(10)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        uart.enable_radio_capacity_control();
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_mut()
            .unwrap()
            .committed(Instant::now(), None, u16::MAX as usize);
        let mut tx = uart.try_clone_tx().unwrap().unwrap();
        tx.service_transmit().unwrap();
        assert!(!tx.transmit_ready());
        let error = tx.send_data(b"SDK").unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let mut mesh = shared.lock().unwrap();
        let transmission = mesh
            .begin_transmission(0)
            .expect("quota refusal retains the mesh owner");
        mesh.finish_transmission(transmission, false);
        let mut byte = [0];
        assert!(
            peer.read(&mut byte).is_err(),
            "no mesh or SDK bytes bypass the quota"
        );
    }

    #[test]
    #[cfg(unix)]
    fn cloned_uart_tx_services_pending_health_without_any_rx_bytes() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(200)).unwrap();
        let (uart, shared, expected) = recovery_uart_fixture(port);
        assert!(uart.rx_buf.is_empty());
        let mut tx = uart.try_clone_tx().unwrap().unwrap();
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut bytes = vec![0; length];
            peer.read_exact(&mut bytes).unwrap();
            // Keep the stable PTY peer alive through the writer's final
            // drain/ioctl; closing it immediately after read races EIO.
            (bytes, peer)
        });
        tx.service_transmit().unwrap();
        assert_eq!(reader.join().unwrap().0, expected);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    }

    /// The station's air-turn gate holds ordinary frames until its turn. RR
    /// mesh control takes the turn gap too, never RF's burst ("turns": in the
    /// confirm6 fullnet an out-of-turn HEALTH cut off RF's Abort reply), and
    /// waits at most MESH_CONTROL_TURN_HOLD_MS when no gap comes ("chatty").
    /// With no AV-bay air heard ("silent") it keeps its 500 ms cadence. Every
    /// HEALTH gap stays far inside the 2 s HEALTH leases.
    #[test]
    #[cfg(target_os = "linux")]
    fn health_leaves_every_500_ms_while_the_turn_gate_holds_ordinary_frames() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_TURN_HEALTH_PTY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::health_leaves_every_500_ms_while_the_turn_gate_holds_ordinary_frames";
        let Some(variant) = std::env::var_os(CHILD) else {
            for variant in ["turns", "turns-late", "chatty", "silent"] {
                let clock = std::env::temp_dir().join(format!(
                    "gs-turn-health-{variant}-{}.clock",
                    std::process::id()
                ));
                std::fs::write(&clock, "30000").unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                    .env(CHILD, variant)
                    .env("GS_SIM_CLOCK_FILE", &clock)
                    .env("GS_SIMULATED_SERIAL_PTY", "1")
                    .env_remove("GS_RADIO_TURN_TAKING")
                    .output()
                    .unwrap();
                let _ = std::fs::remove_file(clock);
                assert!(
                    output.status.success(),
                    "{variant}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let chatty = variant == "chatty";
        let turns = variant.to_str().is_some_and(|v| v.starts_with("turns"));
        // turns-late: HEALTH falls due late in a gap the station left unused.
        let offset: u64 = if variant == "turns-late" { 120 } else { 0 };
        // RF's turn: 90 ms of air from the start of every 200 ms period.
        let in_burst = |now: u64| (now + 200 - offset) % 200 < 90;
        let phase = |at: u64| (at + 200 - offset) % 200;
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let ordinary = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "GS",
                1,
                std::sync::Arc::from([1u8]),
            )
            .unwrap(),
        )
        .to_vec();
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            // The shipped profile's air: 200 ms turns, gate as on the station.
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        assert!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .is_some_and(|cap| cap.turn_gated()),
            "the station's direct link runs with the turn gate on"
        );
        let mut writes = Vec::new();
        let mut ordinary_open = 0;
        let mut ordinary_ready = Vec::new();
        let mut buf = [0u8; 512];
        for now in (30_000u64..36_000).step_by(5) {
            std::fs::write(&clock, now.to_string()).unwrap();
            if chatty || (turns && in_burst(now)) {
                // AV-bay air every 5 ms (chatty: the 20 ms quiet gap never
                // comes). The direct path is up (RF's window advertisements),
                // so the primary is not relaying.
                note_air_rx_now();
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            if uart.transmit_ready_for(16, &ordinary) {
                ordinary_open += 1;
                ordinary_ready.push(now);
            }
            uart.service_transmit().unwrap();
            if matches!(peer.read(&mut buf), Ok(n) if n > 0) {
                writes.push(now);
                while matches!(peer.read(&mut buf), Ok(n) if n > 0) {}
            }
        }
        if chatty {
            assert_eq!(
                ordinary_open, 0,
                "ordinary frames wait for the AV bay's gap"
            );
        }
        if turns {
            // The gap opens once RF's air has been quiet for the gate's quiet
            // time; HEALTH never meets RF's air (or its last 10 ms).
            // and only while the gap is young (before RF's next turn).
            let in_air: Vec<_> = writes
                .iter()
                .filter(|at| phase(**at) < 100 || phase(**at) > 90 + MESH_CONTROL_GAP_WINDOW_MS + 5)
                .collect();
            assert!(
                in_air.is_empty(),
                "HEALTH written during RF's turn at {in_air:?}: {writes:?}"
            );
            // HEALTH does not spend the gap: the turn's own write (an Abort
            // re-send, ordinary frames) still has it once HEALTH's own air
            // packet is over, not only by joining that packet.
            let spent: Vec<_> = writes
                .iter()
                .filter(|at| {
                    !ordinary_ready
                        .iter()
                        .any(|t| *t >= *at + 40 && *t < *at - phase(**at) + 200)
                })
                .collect();
            assert!(
                spent.is_empty(),
                "HEALTH at {spent:?} took the station's gap: ordinary ready at {ordinary_ready:?}"
            );
        }
        // Silent: the 500 ms cadence. Turns: plus at most one turn period.
        // Chatty: plus at most the hold bound.
        let bound = if turns {
            520 + 200
        } else if chatty {
            520 + MESH_CONTROL_TURN_HOLD_MS
        } else {
            520
        };
        assert!(writes.len() >= 8, "HEALTH writes at {writes:?}");
        let mut previous = 30_000;
        for at in &writes {
            assert!(
                at - previous <= bound,
                "HEALTH gap {}ms at {at}: {writes:?}",
                at - previous
            );
            assert!(
                at - previous < 2_000 / 2,
                "HEALTH gap {}ms must stay well inside the 2 s leases",
                at - previous
            );
            previous = *at;
        }
        assert!(
            36_000 - previous <= bound,
            "HEALTH stopped at {previous}: {writes:?}"
        );
    }

    /// R30: with HEALTH held for the station's gap during RF's burst, an
    /// Abort's FLIGHT_STATE=15 written right after its out-of-turn ABORT
    /// left only with the held HEALTH in the next gap (+256 ms, +292 ms).
    /// Both the ABORT and its FLIGHT_STATE=15 must reach the wire at once.
    #[test]
    #[cfg(target_os = "linux")]
    fn abort_flight_state_is_not_held_behind_health_in_rf_burst() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_ABORT_STATE_BURST_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::abort_flight_state_is_not_held_behind_health_in_rf_burst";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-abort-state-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let in_burst = |now: u64| now % 200 < 90;
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let pack = |name: &str, endpoint: &str, stamp: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    stamp,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", 7, b"SEDS_MANUAL_ABORT_V1:K");
        let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 7, &[15]);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        let mut buf = [0u8; 1024];
        let mut drain = |peer: &mut serialport::TTYPort| {
            let mut n_total = 0;
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                n_total += n;
            }
            n_total
        };
        // Run turns until HEALTH is held inside RF's burst: a HEALTH is due
        // (500 ms cadence) and the gate holds it.
        let mut abort_at = None;
        for now in (30_000u64..33_000).step_by(5) {
            std::fs::write(&clock, now.to_string()).unwrap();
            if in_burst(now) {
                note_air_rx_now();
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            uart.service_transmit().unwrap();
            let wrote = drain(&mut peer) > 0;
            if in_burst(now)
                && now % 200 >= 20
                && now > 31_000
                && !wrote
                && uart.write_lock.lock().unwrap().mesh_control_held.is_some()
            {
                abort_at = Some(now);
                break;
            }
        }
        let now = abort_at.expect("a HEALTH held inside RF's burst");
        // The Abort: ABORT, then its FLIGHT_STATE=15, as the SDK hands them.
        note_air_rx_now();
        uart.send_data_with_priority(&abort, 255)
            .expect("the ABORT goes at once");
        assert!(drain(&mut peer) > 0, "ABORT on the wire");
        let mut sent = uart.send_data_with_priority(&state, 254).is_ok();
        uart.service_transmit().unwrap();
        let mut waited = 0;
        while !sent && waited < 5 {
            waited += 5;
            std::fs::write(&clock, (now + waited).to_string()).unwrap();
            note_air_rx_now();
            uart.service_transmit().unwrap();
            sent = uart.send_data_with_priority(&state, 254).is_ok();
        }
        assert!(
            sent,
            "the Abort's FLIGHT_STATE=15 waited for the gap behind HEALTH"
        );
        assert!(
            drain(&mut peer) > 0,
            "FLIGHT_STATE=15 on the wire within 5 ms"
        );
    }

    /// T30 fullnet: an Abort's FLIGHT_STATE=15 left 343 ms after its ABORT
    /// (behind a held BOARD_RECOVERY_REQUEST, then the next gap), and its
    /// copies were held at control capacity. With RF on air (the gate closed)
    /// an out-of-turn ABORT takes its FLIGHT_STATE=15 in the same write, and
    /// while the Abort is active no copy or re-send of FLIGHT_STATE=15 is held
    /// at control capacity: it is paced as the ABORT is.
    #[test]
    #[cfg(target_os = "linux")]
    fn abort_takes_its_flight_state_in_the_same_write_with_the_gate_closed() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_ABORT_PAIR_CHILD";
        const NAME: &str = "comms::raw_uart_tests::abort_takes_its_flight_state_in_the_same_write_with_the_gate_closed";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-abort-pair-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let in_burst = |now: u64| now % 200 < 90;
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let pack = |name: &str, endpoint: &str, stamp: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    stamp,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
        let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        let mut buf = [0u8; 4096];
        let mut drain = |peer: &mut serialport::TTYPort| {
            let mut out = Vec::new();
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        };
        let contains = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);
        // Turns with RF until the Abort lands inside RF's burst (gate closed).
        let mut now = 30_000u64;
        loop {
            std::fs::write(&clock, now.to_string()).unwrap();
            if in_burst(now) {
                note_air_rx_now();
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            uart.service_transmit().unwrap();
            drain(&mut peer);
            if now > 30_600 && in_burst(now) && now % 200 >= 30 {
                break;
            }
            now += 5;
        }
        assert!(
            !uart
                .write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .turn_gap_open(Instant::now(), Some(now))
        );
        assert!(uart.supports_abort_pair());
        uart.send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
            .expect("the Abort's pair goes at once, out of turn");
        let written = drain(&mut peer);
        assert!(contains(&written, &abort), "ABORT on the wire");
        assert!(
            contains(&written, &state),
            "FLIGHT_STATE=15 in the ABORT's write"
        );
        // The Abort stays active: copies and the SDK's 400 ms re-sends of
        // FLIGHT_STATE=15 are never held at control capacity.
        GATE_REFUSALS_FOR_TEST.with(|seen| seen.borrow_mut().clear());
        let start = now;
        let mut state_writes = 0;
        while now < start + 2_000 {
            now += 5;
            std::fs::write(&clock, now.to_string()).unwrap();
            if in_burst(now) {
                note_air_rx_now();
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            uart.service_transmit().unwrap();
            if (now - start) % 400 == 0 {
                let _ = uart.send_data_with_priority(&state, 255);
            }
            if contains(&drain(&mut peer), &state) {
                state_writes += 1;
            }
        }
        assert!(
            state_writes >= 2,
            "FLIGHT_STATE=15 copies and re-sends went out: {state_writes}"
        );
        let held: Vec<_> = GATE_REFUSALS_FOR_TEST.with(|seen| seen.borrow().clone());
        assert!(
            !held
                .iter()
                .any(|(gate, flight_state)| *flight_state && *gate == "control_capacity"),
            "FLIGHT_STATE=15 held at control capacity: {held:?}"
        );
    }

    /// ABORT is never held for a turn, also when the radio writer pairs it
    /// with another command (the levers fullnet: an operator ABORT sent as a
    /// command pair waited 344 ms for the station's gap).
    #[test]
    fn abort_is_never_held_on_any_writer_path() {
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    1,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:K");
        let command = pack("FLIGHT_COMMAND", "FLIGHT_CONTROLLER", &[1]);
        let other = pack("AV_BAY_UNDERGLOW", "AV_BAY_UNDERGLOW_OWNER", &[1]);
        assert!(!command_pair_bypasses_turn(&[
            (255, &command),
            (255, &other)
        ]));
        assert!(command_pair_bypasses_turn(&[
            (255, &command),
            (255, &abort)
        ]));
        assert!(command_pair_bypasses_turn(&[
            (255, &abort),
            (255, &command)
        ]));
        // The single-frame SDK writer and its precheck: the frame itself.
        assert!(is_abort_frame(&abort));
        assert!(!is_abort_frame(&command));
        // The same ABORT as a side-transport FULL frame (templated: template
        // ID first) and then as a compact frame naming that template: both
        // are ABORT for every classifier (writer turn, radio priority).
        let sdt = crate::side_frame_test_support::side_frame;
        let template_id = 0x1234_5678u32;
        let mut full = Vec::new();
        let mut id = template_id as u64;
        loop {
            let b = (id & 0x7f) as u8;
            id >>= 7;
            if id == 0 {
                full.push(b);
                break;
            }
            full.push(b | 0x80);
        }
        let compact_body = {
            let mut b = vec![0u8];
            b.extend_from_slice(&full);
            b.extend_from_slice(&[1, 2, 3]);
            b
        };
        full.extend_from_slice(&abort);
        let full = sdt(1, &full);
        let compact = sdt(2, &compact_body);
        assert!(is_abort_frame(&full), "a FULL-framed ABORT is an ABORT");
        assert!(
            is_abort_frame(&compact),
            "a compact ABORT naming its template is an ABORT"
        );
        assert!(
            crate::telemetry_task::radio_abort_frame_for_test(&full)
                && crate::telemetry_task::radio_abort_frame_for_test(&compact),
            "the radio writer's priority sees the same ABORTs"
        );
        assert!(!is_abort_frame(&sdt(1, &{
            let mut b = vec![0x55];
            b.extend_from_slice(&command);
            b
        })));
        // The mesh writer: an ABORT wrapped as AV-bay data, alone or coalesced
        // with HEALTH, goes at once; ordinary data with HEALTH waits.
        let wrap = crate::rrls::encode;
        let health = wrap(0, &[0; 9]);
        for held_long_enough in [false, true] {
            assert!(mesh_write_bypasses_turn(
                &wrap(5, &abort),
                None,
                held_long_enough
            ));
            assert!(mesh_write_bypasses_turn(
                &wrap(2, &abort),
                None,
                held_long_enough
            ));
            assert!(mesh_write_bypasses_turn(
                &health,
                Some(&wrap(5, &abort)),
                held_long_enough
            ));
            assert!(mesh_write_bypasses_turn(
                &wrap(5, &abort),
                Some(&health),
                held_long_enough
            ));
            assert!(!mesh_write_bypasses_turn(
                &wrap(5, &command),
                None,
                held_long_enough
            ));
            assert!(!mesh_write_bypasses_turn(
                &health,
                Some(&wrap(5, &other)),
                held_long_enough
            ));
        }
        // HEALTH alone takes the turn gap until it has waited the bound.
        assert!(!mesh_write_bypasses_turn(&health, None, false));
        assert!(mesh_write_bypasses_turn(&health, None, true));
    }

    /// Station-side model of one Abort: RF takes a 200 ms turn, on air at the
    /// station 30-115 ms into it; the station hears turn `k` when `heard(k)`
    /// (from 45 to 100 ms into it). Returns the ms after the first ABORT write
    /// of every copy the station sends: its heard-gap copies and the SDK's
    /// 400 ms re-sends, each waiting for a heard gap (AbortCopies).
    fn abort_copy_times(heard: impl Fn(u64) -> bool, acked_after: u64) -> (Vec<u64>, Vec<u64>) {
        let mut bursts = AirBursts::default();
        let mut copies = AbortGapCopies::default();
        let mut sdk = AbortCopies::default();
        let first = 10_000u64;
        let id = 7u64;
        let mut sent = Vec::new();
        let mut gap_copy_times = Vec::new();
        let mut next_sdk = first + 400;
        let turns: Vec<u64> = (0..40).map(|k| 9_000 + 200 * k).collect();
        sdk.note_written(id);
        copies.note_written(id, b"abort", first);
        for now in 9_000..first + 6_000 {
            for (k, start) in turns.iter().enumerate() {
                if heard(k as u64)
                    && now >= start + 45
                    && now <= start + 100
                    && (now - start) % 5 == 0
                {
                    bursts.note_any(now);
                    bursts.note_av_bay();
                }
            }
            if now < first {
                continue;
            }
            if now - first >= acked_after {
                copies.retire_unless(|_| false);
                break;
            }
            if now - first >= ABORT_GAP_COPY_WINDOW_MS {
                break;
            }
            let heard_gap = bursts.young_heard_gap(now, 30);
            if copies.take_due(now, heard_gap).is_some() {
                sent.push(now - first);
                gap_copy_times.push(now - first);
                continue;
            }
            if now >= next_sdk && !copies.copied_recently(id, now) {
                if !matches!(
                    sdk.decide(id, now, true, heard_gap, |_| 0),
                    AbortWrite::Hold
                ) {
                    sent.push(now - first);
                    sdk.note_written(id);
                    next_sdk = now + 400;
                }
            }
        }
        for at in &sent {
            let abs = first + at;
            assert!(
                !turns
                    .iter()
                    .any(|start| abs >= start + 30 && abs <= start + 115),
                "a copy at +{at} ms lands on RF's air: {sent:?}"
            );
            // A gap copy waits for the gate's quiet time (30 ms): RF's burst can be
            // two air packets with a gap over S6 between them (sim radio-sched-sim
            // gapcopies-q30). The SDK's own re-send keeps its 0-20 ms jitter.
            if gap_copy_times.contains(at) {
                assert!(
                    turns.iter().any(|start| abs >= start + 100 + 30
                        && abs <= start + 100 + MESH_CONTROL_GAP_WINDOW_MS),
                    "a gap copy at +{at} ms before 30 ms of quiet air: {sent:?}"
                );
            }
        }
        let heard_gaps = turns
            .iter()
            .enumerate()
            .filter(|(k, _)| heard(*k as u64))
            .map(|(_, s)| s - first.min(*s))
            .collect();
        (sent, heard_gaps)
    }

    /// The young gap is measured from the AV bay's air (the stamp the turn gate
    /// uses), the quiet time from any air: the RRLS's or the station's own write
    /// opens no gap for an ABORT copy and delays one by its quiet time.
    #[test]
    fn an_abort_copy_gap_opens_on_av_bay_air_and_waits_for_quiet_air() {
        let mut bursts = AirBursts::default();
        bursts.note_any(1_000);
        assert!(
            !bursts.young_heard_gap(1_040, 30),
            "air that carried no AV-bay frame: no gap"
        );
        bursts.note_any(1_100);
        bursts.note_av_bay();
        assert!(!bursts.young_heard_gap(1_120, 30), "20 ms: not yet quiet");
        assert!(
            bursts.young_heard_gap(1_130, 30),
            "30 ms of quiet after the AV bay's air"
        );
        bursts.note_any(1_135); // the RRLS writes
        assert!(
            !bursts.young_heard_gap(1_150, 30),
            "quiet time restarts on any air"
        );
        assert!(
            !bursts.young_heard_gap(1_170, 30),
            "but the gap is 70 ms old: too late for a copy"
        );
    }

    /// While the Abort readback runs, a BOARD_RECOVERY_REQUEST is Abort-critical:
    /// a re-send the command lane holds (a replayed contract waits for full
    /// airtime and the modem's quiet boundary; T30: gate=control_capacity) is
    /// admitted with the critical loan, but never outside the turn gap. Other
    /// types, and the same type outside the readback, keep the command lane.
    #[test]
    fn an_abort_readback_query_takes_the_critical_loan_but_waits_for_the_gap() {
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                    "GS",
                    1,
                    std::sync::Arc::from([0u8; 32]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let query = pack("BOARD_RECOVERY_REQUEST");
        set_abort_readback_active(false);
        assert!(
            !abort_readback_query(&query),
            "outside the Abort readback: the command lane"
        );
        set_abort_readback_active(true);
        assert!(abort_readback_query(&query));
        let other = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                "GS",
                1,
                std::sync::Arc::from([1u8]),
            )
            .unwrap(),
        )
        .to_vec();
        assert!(!abort_readback_query(&other), "only BOARD_RECOVERY_REQUEST");
        set_abort_readback_active(false);
        // The command lane's hold on a replayed contract, which the readback query skips.
        let wall = Instant::now();
        let mut cap = rfd_capacity::Capacity::new(64000, 35, 16);
        cap.committed_command_batch(wall, Some(35088), [55, 61], 116);
        assert!(cap.close_command_batch(wall, Some(35088), [11, 12]));
        cap.committed(wall, Some(35210), 47);
        cap.committed(wall, Some(35233), 59);
        cap.committed(wall, Some(35294), 150);
        cap.drained_virtual(35307021);
        assert!(
            !cap.ready_for_command(wall, Some(35344), 11, 84, true),
            "an ordinary re-send is held"
        );
        assert!(
            cap.ready_for(wall, Some(35344), true),
            "the Abort readback query goes"
        );
        // Taking turns: the gap still decides.
        let mut gated = rfd_capacity::Capacity::new(64000, 35, 16).with_turn_period(200);
        gated.enable_turn_gate();
        gated.note_air_rx((wall, Some(40_000)));
        assert!(
            !gated.ready_for(wall, Some(40_010), true),
            "RF's air was heard 10 ms ago: no gap yet"
        );
        assert!(gated.ready_for(wall, Some(40_040), true), "in the gap");
    }

    /// Heard frames are told apart by SEDSnet source: the station's open no
    /// AV-bay turn, the RRLS's are neither, and a plain frame whose header does
    /// not decode is the AV bay's (only the AV bay writes plain frames on the
    /// air; cons-b fullnet: 60% of RF's bursts carried only compact or fragment
    /// frames). Port of 1ab9ce2 / 185b3b9.
    #[test]
    fn heard_frames_are_classified_by_source() {
        crate::telemetry_schema::initialize().unwrap();
        let frame = |sender: &str| {
            serialize::pack_packet(
                &Packet::new_with_nonce(
                    sedsnet::config::DataType::ReliableAck,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    sender,
                    30_000,
                    1,
                    std::sync::Arc::from(7u64.to_le_bytes()),
                )
                .unwrap(),
            )
        };
        use rfd_capacity::HeardSource;
        assert_eq!(heard_frame_source(&frame("GS")), Some(HeardSource::Station));
        assert_eq!(heard_frame_source(&frame("RF")), Some(HeardSource::AvBay));
        assert_eq!(heard_frame_source(&frame("FC")), Some(HeardSource::AvBay));
        assert_eq!(heard_frame_source(&frame("RRLS")), None);
        let wrap = crate::rrls::encode;
        assert_eq!(
            heard_frame_source(&wrap(5, &frame("GS"))),
            Some(HeardSource::Station)
        );
        assert_eq!(
            heard_frame_source(&wrap(6, &frame("VB"))),
            Some(HeardSource::Station)
        );
        assert_eq!(heard_frame_source(&wrap(2, &frame("RF"))), None);
        assert_eq!(heard_frame_source(&wrap(11, &frame("RRLS"))), None);
        assert_eq!(
            heard_frame_source(&[0x42, 0x07, 0x99, 0x13, 0x00]),
            Some(HeardSource::AvBay)
        );
    }

    /// R30 fullnet: ABORT re-sends went 0.5-1.1 s apart under 30% loss: they
    /// waited for the SDK's 400 ms timer and then for a gap the station heard,
    /// and FC latches only on ABORT. A copy now goes in every young gap after
    /// an RF burst the station heard: at most 220 ms apart while bursts are
    /// heard, at most one per gap, never on RF's air (a gap is never
    /// predicted), until every owner acknowledged it or 4.8 s passed.
    #[test]
    fn an_abort_goes_again_in_every_heard_gap() {
        let (sent, _) = abort_copy_times(|_| true, u64::MAX);
        assert!(sent.len() >= 20, "copies at {sent:?}");
        let mut previous = 0;
        for at in &sent {
            assert!(
                at - previous <= 220,
                "copies {} ms apart at +{at}: {sent:?}",
                at - previous
            );
            previous = *at;
        }
        assert!(*sent.last().unwrap() < ABORT_GAP_COPY_WINDOW_MS, "{sent:?}");
        // Half of RF's bursts unheard: one copy per heard gap, none in between.
        let (sent, _) = abort_copy_times(|k| k % 2 == 0, u64::MAX);
        let mut per_turn = std::collections::BTreeMap::new();
        for at in &sent {
            *per_turn.entry((10_000 + at - 9_000) / 200).or_insert(0) += 1;
        }
        assert!(
            per_turn.values().all(|n| *n == 1),
            "more than one copy in a gap: {sent:?}"
        );
        assert!(
            per_turn.keys().all(|k| k % 2 == 0),
            "a copy outside a heard gap: {sent:?}"
        );
        // Every owner acknowledged it after 700 ms: no copy after that.
        let (acked, _) = abort_copy_times(|_| true, 700);
        assert!(acked.iter().all(|at| *at < 700), "{acked:?}");
    }

    /// R2-range: RF and PB (which take an Abort only from FLIGHT_STATE)
    /// waited 3.3 s for the Aborted FLIGHT_STATE while ABORT gap copies kept
    /// going. Under the turn gate, every ABORT gap copy write carries the
    /// station's owed Aborted FLIGHT_STATE, right behind the ABORT and within
    /// the turn's write share; once it is no longer owed (every AV-bay board
    /// reads Aborted, or Reset) the copies go alone.
    #[test]
    #[cfg(target_os = "linux")]
    fn every_abort_gap_copy_carries_the_owed_aborted_flight_state() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_ABORT_GAP_STATE_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::every_abort_gap_copy_carries_the_owed_aborted_flight_state";
        if std::env::var_os(CHILD).is_none() {
            let clock = std::env::temp_dir()
                .join(format!("gs-abort-gap-state-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let pack = |name: &str, endpoint: &str, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    1,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:G");
        let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
        let rf_frame = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("GPS_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                std::sync::Arc::from([0u8; 16]),
            )
            .unwrap(),
        )
        .to_vec();
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        // The Abort and its FLIGHT_STATE=15 were written at 30000.
        ABORT_GAP_COPIES
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .note_written(
                serialize::unpack_packet(&abort).unwrap().packet_id(),
                &abort,
                30_000,
            );
        ABORT_STATE_BURST
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .note_written(30_000, &aborted);
        // No early FLIGHT_STATE copies of their own here: only what rides along.
        AV_BAY_ABORT_SHOWN.store(0b111, std::sync::atomic::Ordering::Release);
        set_abort_gap_flight_state(Some(
            serialize::unpack_packet(&aborted).unwrap().packet_id(),
        ));
        let marker = b"SEDS_MANUAL_ABORT_V1:G";
        let has = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);
        let has_abort = |bytes: &[u8]| bytes.windows(marker.len()).any(|w| w == marker);
        // The turn's write share at the UART rate, less the join reserve.
        let share = 30 * 115_200 / 10 / 1_000 - rfd_capacity::TURN_JOIN_RESERVE_BYTES as usize;
        let mut buf = [0u8; 2048];
        let (mut owed_copies, mut alone_copies) = (0, 0);
        for now in (30_000u64..31_400).step_by(5) {
            if now == 30_700 {
                // Every AV-bay board reads Aborted (or Reset): no longer owed.
                set_abort_gap_flight_state(None);
            }
            std::fs::write(&clock, now.to_string()).unwrap();
            if now % 200 < 90 {
                note_air_rx_now();
                note_heard_frame(&rf_frame);
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            uart.service_transmit().unwrap();
            let mut bytes = Vec::new();
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            if !has_abort(&bytes) {
                continue;
            }
            if now < 30_700 {
                assert!(
                    has(&bytes, &aborted),
                    "an ABORT gap copy at {now} without the owed FLIGHT_STATE=15"
                );
                let a = bytes
                    .windows(marker.len())
                    .position(|w| w == marker)
                    .unwrap();
                let f = bytes
                    .windows(aborted.len())
                    .position(|w| w == &aborted[..])
                    .unwrap();
                assert!(a < f, "FLIGHT_STATE=15 rides behind the ABORT at {now}");
                assert!(
                    bytes.len() <= share,
                    "the pair ({} B) exceeds the turn write share ({share} B)",
                    bytes.len()
                );
                owed_copies += 1;
            } else {
                assert!(
                    !has(&bytes, &aborted),
                    "FLIGHT_STATE=15 rode along at {now} after it was no longer owed"
                );
                alone_copies += 1;
            }
        }
        assert!(
            owed_copies >= 2 && alone_copies >= 2,
            "copies: owed {owed_copies}, alone {alone_copies}"
        );
    }

    /// The station's write order in a heard gap, on the real writer: the
    /// ABORT copy is first, ahead of HEALTH and the FLIGHT_STATE=15 copies.
    /// With no turn gate (no turns), the writer sends no ABORT copy at all:
    /// the SDK's re-sends are the only copies.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_abort_copy_leads_the_heard_gap_and_falls_back_without_turns() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_ABORT_GAP_COPY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::the_abort_copy_leads_the_heard_gap_and_falls_back_without_turns";
        let Some(variant) = std::env::var_os(CHILD) else {
            for variant in ["turns", "no-turns"] {
                let clock = std::env::temp_dir().join(format!(
                    "gs-abort-gap-{variant}-{}.clock",
                    std::process::id()
                ));
                std::fs::write(&clock, "30000").unwrap();
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                    .env(CHILD, variant)
                    .env("GS_SIM_CLOCK_FILE", &clock)
                    .env("GS_SIMULATED_SERIAL_PTY", "1")
                    .env_remove("GS_RADIO_TURN_TAKING")
                    .output()
                    .unwrap();
                let _ = std::fs::remove_file(clock);
                assert!(
                    output.status.success(),
                    "{variant}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        let turns = variant == "turns";
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let pack = |name: &str, endpoint: &str, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    1,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:Q");
        let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
        let rf_frame = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("GPS_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                std::sync::Arc::from([0u8; 16]),
            )
            .unwrap(),
        )
        .to_vec();
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16);
            if turns {
                capacity = capacity.with_turn_period(200);
                capacity.enable_turn_gate();
            }
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        // The Abort was written at 30000: its ABORT copies and FLIGHT_STATE
        // copies are due; HEALTH falls due in the same gap.
        ABORT_GAP_COPIES
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .note_written(
                serialize::unpack_packet(&abort).unwrap().packet_id(),
                &abort,
                30_000,
            );
        ABORT_STATE_BURST
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .note_written(30_000, &aborted);
        let mut buf = [0u8; 2048];
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        for now in (30_000u64..31_000).step_by(5) {
            std::fs::write(&clock, now.to_string()).unwrap();
            // RF's turn: on air 0-90 ms of every 200 ms period, heard (frames
            // from RF, classified as AV-bay air).
            if now % 200 < 90 {
                note_air_rx_now();
                note_heard_frame(&rf_frame);
                mesh.lock()
                    .unwrap()
                    .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
            }
            uart.service_transmit().unwrap();
            let mut bytes = Vec::new();
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            if !bytes.is_empty() {
                writes.push((now, bytes));
            }
        }
        let marker = b"SEDS_MANUAL_ABORT_V1:Q";
        let has_abort = |bytes: &[u8]| bytes.windows(marker.len()).any(|w| w == marker);
        let abort_writes: Vec<u64> = writes
            .iter()
            .filter(|(_, b)| has_abort(b))
            .map(|(at, _)| *at)
            .collect();
        if !turns {
            assert!(
                abort_writes.is_empty(),
                "no turns: no ABORT gap copies, got {abort_writes:?}"
            );
            return;
        }
        assert!(abort_writes.len() >= 3, "ABORT copies at {abort_writes:?}");
        for (at, bytes) in &writes {
            if has_abort(bytes) {
                // First in its write: the ABORT starts the first frame written.
                let first_frame_end = bytes
                    .windows(2)
                    .skip(1)
                    .position(|w| w == [0xa6, 0x5b] || w == [0xa5, 0x5a])
                    .map_or(bytes.len(), |p| p + 1);
                assert!(
                    has_abort(&bytes[..first_frame_end]),
                    "the ABORT is not first at {at}: {bytes:02x?}"
                );
                // RF's air was last heard at 85 ms into the turn; the gate's quiet
                // time here (no profile) is TURN_QUIET_MS.
                assert!(
                    at % 200 >= 85 + rfd_capacity::TURN_QUIET_MS
                        && at % 200 <= 85 + MESH_CONTROL_GAP_WINDOW_MS,
                    "ABORT copy outside the young gap at {at}"
                );
            }
        }
    }

    /// range fullnet: RF first heard the Abort's FLIGHT_STATE=15 1.7 s after the
    /// press, because each lost copy cost a 400 ms resend. With the first copy
    /// lost, RF now hears an early copy before 400 ms whatever the write's
    /// phase in RF's turn; copies stop once the AV bay shows the Abort.
    #[test]
    fn rf_hears_the_abort_flight_state_before_400_ms_when_the_first_copy_is_lost() {
        // The burst's "the AV bay shows the Abort" mask is one per process,
        // and any concurrent test whose boards read back Aborted sets it,
        // which stopped every copy here. A process of its own runs it alone.
        const CHILD: &str = "GS_ABORT_STATE_HEARD_CHILD";
        const NAME: &str = "comms::raw_uart_tests::rf_hears_the_abort_flight_state_before_400_ms_when_the_first_copy_is_lost";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{text}"
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let state = |value: u8, stamp: u64| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type("FLIGHT_STATE"),
                    &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                    "GS",
                    stamp,
                    std::sync::Arc::from([value]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let aborted = state(15, 7);
        // RF's air: a burst of at most about 108 ms at the start of each 200 ms
        // turn; the station's gap opens 30 ms after it.
        let station_gap = |t: u64| t % 200 >= 138;
        for phase in 0..200u64 {
            let mut burst = AbortStateBurst::default();
            assert!(burst.note_written(phase, &aborted));
            // The write itself is lost; the next reliable resend is at +400 ms.
            // A due copy waits for the station's gap (the writer refuses it
            // until then), and RF hears it there.
            let mut pending = None;
            let mut heard = None;
            for t in phase..phase + 400 {
                if pending.is_none() {
                    pending = burst.take_due(t);
                }
                if pending.is_some() && station_gap(t) && heard.is_none() {
                    heard = Some(t - phase);
                }
            }
            assert!(heard.is_some_and(|ms| ms < 400), "phase {phase}: {heard:?}");
        }
        // Once per packet; never for other values; stops when the AV bay shows it.
        let mut burst = AbortStateBurst::default();
        assert!(!burst.note_written(0, &state(1, 8)));
        assert!(burst.note_written(0, &aborted));
        assert!(
            !burst.note_written(5, &aborted),
            "the same packet schedules once"
        );
        for board in 0..3 {
            note_board_abort_shown(board);
        }
        assert!(
            burst.take_due(500).is_none(),
            "the AV bay shows the Abort: no more copies"
        );
    }

    /// range4 fullnet: ABORT went out of turn and the SDK re-sent it every
    /// 400 ms, two of RF's 200 ms turns, so a press that landed in RF's burst
    /// put every copy in RF's burst: all 6 copies of one Abort lost, and the
    /// FC status they hit 4 times. Pressed at any phase of RF's turn with RF
    /// bursting, at least one of the first 2 re-sends now lands outside RF's
    /// air, for any jitter drawn.
    #[test]
    fn an_abort_resend_lands_outside_rf_air_at_every_press_phase() {
        // RF's air: up to about 108 ms at the start of each 200 ms turn; the
        // station's gap opens 30 ms after it. A write lasts about 10 ms.
        let rf_air = |t: u64| t % 200 < 108;
        let gap_open = |t: u64| t % 200 >= 138 && t % 200 < 170;
        for draw in [0u64, 7, 13, 20, 1_000] {
            for phase in 0..200u64 {
                let mut copies = AbortCopies::default();
                let id = 77;
                assert_eq!(
                    copies.decide(id, phase, true, gap_open(phase), |_| 0),
                    AbortWrite::Now,
                    "the first copy goes at once"
                );
                copies.note_written(id);
                let mut outside = 0;
                for resend in [phase + 400, phase + 800] {
                    let mut t = resend;
                    loop {
                        match copies.decide(id, t, true, gap_open(t), |limit| draw % limit) {
                            AbortWrite::Hold => t += 1,
                            _ => break,
                        }
                        assert!(
                            t < resend + 400,
                            "phase {phase}: a re-send waited a whole retry interval"
                        );
                    }
                    copies.note_written(id);
                    if (t..t + 10).all(|x| !rf_air(x)) {
                        outside += 1;
                    }
                }
                assert!(
                    outside >= 1,
                    "draw {draw} phase {phase}: both re-sends met RF's air"
                );
            }
        }
    }

    /// With RF silent or gone (no turns), a re-send never waits for a turn
    /// that does not exist: it leaves on the SDK's 400 ms timer plus a small
    /// jitter. A new packet's first copy always goes at once.
    #[test]
    fn with_rf_silent_an_abort_resend_leaves_at_about_400_ms() {
        for draw in [0u64, 19, 39, 1_000] {
            let mut copies = AbortCopies::default();
            assert_eq!(copies.decide(5, 0, false, true, |_| 0), AbortWrite::Now);
            copies.note_written(5);
            let mut t = 400;
            while copies.decide(5, t, false, true, |limit| draw % limit) == AbortWrite::Hold {
                t += 1;
            }
            assert!((400..=440).contains(&t), "draw {draw}: re-sent at {t}");
            copies.note_written(5);
            assert_eq!(
                copies.decide(6, t, true, false, |_| 0),
                AbortWrite::Now,
                "a new Abort goes at once, mid-turn too"
            );
        }
    }

    /// The station's SDK writer wraps every frame in the RR envelope before the
    /// turn gate. ABORT must be recognized on the SDK frame, not on the wrapped
    /// bytes, or it waits for the station's turn (range fullnet: 0.4-1.5 s).
    #[test]
    #[cfg(target_os = "linux")]
    fn an_abort_through_the_mesh_wrapped_sdk_writer_is_never_held() {
        const CHILD: &str = "GS_TURN_ABORT_WRAPPED_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::an_abort_through_the_mesh_wrapped_sdk_writer_is_never_held";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    1,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:K");
        let ordinary = pack("FLIGHT_STATE", "FLIGHT_STATE", &[1]);
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        // The AV bay is mid-turn and the direct path is up.
        let now = mesh.lock().unwrap().now();
        mesh.lock()
            .unwrap()
            .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        note_air_rx_now();
        assert!(
            uart.send_data_with_priority(&ordinary, 16).is_err(),
            "ordinary data waits for the station's gap"
        );
        note_air_rx_now();
        uart.send_data_with_priority(&abort, 255)
            .expect("ABORT goes at once");
    }

    /// A time sync frame anywhere in a station bundle gets the bundle's
    /// transmit-complete stamp, not only the bundle's first (classifying) frame.
    #[test]
    fn every_record_of_a_written_bundle_is_stamped_on_completion() {
        crate::telemetry_schema::initialize().unwrap();
        sedsnet::wire_bundle::set_node_table(&crate::types::SEDS_NODE_TABLE);
        let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    ts,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let first = pack("FLIGHT_STATE", "FLIGHT_STATE", 1, &[1]);
        let second = pack("AV_BAY_UNDERGLOW", "AV_BAY_UNDERGLOW_OWNER", 2, &[1]);
        let records: Vec<&[u8]> = vec![&first, &second];
        let bundle = sedsnet::wire_bundle::pack_bundle(&records).unwrap();
        let stamped = sdk_wire_frames(&first, &bundle);
        assert_eq!(stamped, vec![first.clone(), second.clone()]);
        // A plain frame is stamped as itself.
        assert_eq!(sdk_wire_frames(&second, &second), vec![second.clone()]);
    }

    /// A compact bundle leaves as one UART frame in one RR AV_BAY_DATA
    /// envelope (1 B once, not per SDK frame), and rebuilds every frame.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_compact_bundle_is_one_rr_envelope_and_one_uart_frame() {
        const CHILD: &str = "GS_COMPACT_BUNDLE_RR_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::a_compact_bundle_is_one_rr_envelope_and_one_uart_frame";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    ts,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let frames: Vec<Vec<u8>> = (0..3u64)
            .map(|i| pack("HEARTBEAT", "HEART_BEAT", 1_000 + i, &[]))
            .collect();
        let refs: Vec<(u8, &[u8])> = frames.iter().map(|f| (255u8, &f[..])).collect();
        assert!(is_radio_bundle(&refs));
        let abort = pack("ABORT", "ABORT", 1, b"SEDS_MANUAL_ABORT_V1:K");
        assert!(
            !is_radio_bundle(&[(255, &frames[0][..]), (255, &abort[..])]),
            "ABORT stays standalone"
        );
        assert!(
            !is_radio_bundle(&[(255, &abort[..])]),
            "a lone ABORT stays canonical"
        );
        // A lone frame becomes a one-record bundle only when that is smaller
        // (contracts with node-table targets, e.g. ACKs: SDK test
        // node_table_indices_round_trip_and_shrink_acks). A HEARTBEAT is not.
        sedsnet::wire_bundle::set_node_table(&crate::types::SEDS_NODE_TABLE);
        assert!(!single_radio_bundle_smaller(255, &frames[0]));
        assert!(!is_radio_bundle(&refs[..1]));
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _mesh, _) = recovery_uart_fixture(port);
        uart.send_tracked(&refs, &[]).expect("bundle write");
        let mut header = [0u8; 4];
        peer.read_exact(&mut header).unwrap();
        assert_eq!(
            &header[..2],
            &[RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1]
        );
        let len = u16::from_le_bytes([header[2], header[3]]) as usize;
        let mut body = vec![0; len];
        peer.read_exact(&mut body).unwrap();
        let (kind, inner) = crate::rrls::decode(&body).expect("a valid RR envelope");
        assert_eq!(kind, 5, "one AV_BAY_DATA envelope");
        assert_eq!(
            sedsnet::wire_bundle::unpack_bundle_frames(inner).unwrap(),
            frames
        );
        let legacy: usize = frames.iter().map(|f| f.len() + 1 + 4).sum();
        assert!(
            len + 4 < legacy,
            "bundle {} B vs {legacy} B as single frames",
            len + 4
        );
        let mut probe = [0u8; 1];
        peer.set_timeout(Duration::from_millis(50)).unwrap();
        assert!(peer.read_exact(&mut probe).is_err(), "nothing else written");
    }

    /// The primary's AV-bay radio is a RecoveryRadio around this UART. It
    /// used to answer the trait defaults (no Abort pair, no bundle
    /// followers), so on hardware an ABORT left without its FLIGHT_STATE=15
    /// and every bundle-class frame went alone. Through the wrapper the pair
    /// is one write and bundles are sized as the UART sizes them.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_recovery_radio_wrapper_keeps_the_abort_pair_and_bundles() {
        const CHILD: &str = "GS_WRAPPED_PAIR_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::the_recovery_radio_wrapper_keeps_the_abort_pair_and_bundles";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    ts,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
        let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
        let heartbeat = pack("HEARTBEAT", "HEART_BEAT", 1_000, &[]);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(200)).unwrap();
        let (uart, _mesh, _) = recovery_uart_fixture(port);
        let expected_bundle = uart.bundle_frame_len(255, &heartbeat, Some((255, &heartbeat)));
        assert!(expected_bundle.is_some() && uart.supports_abort_pair());
        let config = crate::comms_config::CommsLinkConfig::Serial {
            serial: crate::comms_config::SerialLinkConfig {
                hardware_flow_control: false,
                rfd_profile: None,
                port: "/wrapped-uart-for-test".into(),
                baud_rate: 115200,
                protocol: SerialProtocol::RawUart,
            },
        };
        let radio = crate::rrls_radio::RecoveryRadio::from_open(config, Box::new(uart)).unwrap();
        let mut writer = radio.try_clone_tx().unwrap().unwrap();
        assert!(radio.supports_abort_pair() && writer.supports_abort_pair());
        assert_eq!(
            writer.bundle_frame_len(255, &heartbeat, Some((255, &heartbeat))),
            expected_bundle
        );
        assert_eq!(
            writer.bundle_frame_len(255, &abort, None),
            None,
            "ABORT never bundles"
        );
        writer
            .send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
            .expect("the pair through the wrapper");
        let mut written = Vec::new();
        let mut buf = [0u8; 1024];
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            written.extend_from_slice(&buf[..n]);
        }
        let contains = |frame: &[u8]| written.windows(frame.len()).any(|w| w == frame);
        assert!(
            contains(&abort) && contains(&state),
            "ABORT and FLIGHT_STATE=15 in one write"
        );
    }

    /// A listening RRLS's Abort egress admits the ABORT but not its
    /// FLIGHT_STATE=15 (the RRLS is not the network-variable authority). Its
    /// radio is also a RecoveryRadio, so it now offers the Abort pair: the
    /// ABORT must still go, alone, as it did unpaired. (The pair returned
    /// without writing either frame while reporting both complete.)
    #[test]
    #[cfg(target_os = "linux")]
    fn a_listening_rrls_sends_its_abort_when_the_pair_follower_is_declined() {
        const CHILD: &str = "GS_RRLS_PAIR_CHILD";
        const NAME: &str = "comms::raw_uart_tests::a_listening_rrls_sends_its_abort_when_the_pair_follower_is_declined";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    ts,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
        let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(200)).unwrap();
        let (mut uart, _primary, _) = recovery_uart_fixture(port);
        let mut rrls = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        let now = rrls.now();
        rrls.open_abort_egress(now);
        assert!(
            rrls.local_tx(false, &abort, now).is_some()
                && rrls.local_tx(false, &state, now).is_none()
        );
        uart.recovery = Some(Arc::new(Mutex::new(rrls)));
        assert!(uart.supports_abort_pair());
        uart.send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
            .expect("the ABORT goes");
        let mut written = Vec::new();
        let mut buf = [0u8; 1024];
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            written.extend_from_slice(&buf[..n]);
        }
        let contains = |frame: &[u8]| written.windows(frame.len()).any(|w| w == frame);
        assert!(contains(&abort), "the ABORT is on the wire");
        assert!(
            !contains(&state),
            "FLIGHT_STATE=15 stays off a listening RRLS's air"
        );
    }

    /// Through the real writer: an Abort's first copy goes mid-turn, its
    /// re-send waits while RF holds the air, a new Abort still goes at once,
    /// and with RF silent the re-send leaves within its small jitter.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_writer_sends_an_abort_resend_in_the_gap_and_a_new_abort_at_once() {
        const CHILD: &str = "GS_TURN_ABORT_RESEND_CHILD";
        const NAME: &str = "comms::raw_uart_tests::the_writer_sends_an_abort_resend_in_the_gap_and_a_new_abort_at_once";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let abort = |stamp: u64| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type("ABORT"),
                    &[crate::telemetry_schema::endpoint("ABORT")],
                    "GS",
                    stamp,
                    std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        let now = mesh.lock().unwrap().now();
        mesh.lock()
            .unwrap()
            .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        let first = abort(1);
        note_air_rx_now();
        uart.send_data_with_priority(&first, 255)
            .expect("the first copy goes at once");
        // RF holds the air: the SDK's re-send of the same packet waits.
        for _ in 0..5 {
            note_air_rx_now();
            assert!(
                uart.send_data_with_priority(&first, 255).is_err(),
                "a re-send waits for the station's gap"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // A new Abort is never held.
        note_air_rx_now();
        uart.send_data_with_priority(&abort(2), 255)
            .expect("a new Abort goes at once");
        // RF silent past the free-run time: no turn to wait for.
        std::thread::sleep(Duration::from_millis(
            rfd_capacity::TURN_FREE_RUN_SILENCE_MS + 50,
        ));
        let start = Instant::now();
        while uart.send_data_with_priority(&first, 255).is_err() {
            assert!(
                start.elapsed() < Duration::from_millis(ABORT_RESEND_FREE_JITTER_MS + 30),
                "a re-send with RF silent waits only its jitter"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A new Abort waits only for bytes still on the wire. The modem's packet
    /// gap after an earlier write, and the air-share debt of earlier writes,
    /// are pacing models, not wire time: a host stall of 30 ms or more after
    /// the first copy put the new Abort past the turn's burst window but
    /// inside the 55 ms gap, and it was refused ("simulated UART wire is still
    /// transmitting") with the wire long quiet. Simulation clock, no sleeps.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_new_abort_waits_only_for_bytes_still_on_the_wire() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_NEW_ABORT_WIRE_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::a_new_abort_waits_only_for_bytes_still_on_the_wire";
        if std::env::var_os(CHILD).is_none() {
            let clock = std::env::temp_dir()
                .join(format!("gs-new-abort-wire-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let set_clock = |now: u64| std::fs::write(&clock, now.to_string()).unwrap();
        let abort = |stamp: u64| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type("ABORT"),
                    &[crate::telemetry_schema::endpoint("ABORT")],
                    "GS",
                    stamp,
                    std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let mut drain = move || {
            let mut buf = [0u8; 4096];
            let mut total = 0;
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        };
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        mesh.lock()
            .unwrap()
            .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", 30_000);

        // RF holds the air. The first copy goes at once.
        note_air_rx_now();
        uart.send_data_with_priority(&abort(1), 255)
            .expect("the first copy goes at once");
        assert!(drain() > 0, "the first copy is on the wire");
        // 40 ms later (a host stall): past the turn's 30 ms burst window,
        // inside the 55 ms packet gap, the wire quiet since about 30 006.
        set_clock(30_040);
        note_air_rx_now();
        uart.send_data_with_priority(&abort(2), 255)
            .expect("a new Abort is not held by the packet gap");
        assert!(drain() > 0, "the new Abort is on the wire");

        // RF silent past the free-run time: per-frame air-share pacing. An
        // earlier large write is still on the wire (about 35 ms at 115200
        // baud) and leaves air debt well past the critical loan's reach.
        {
            let mut state = uart.write_lock.lock().unwrap();
            state.wire.committed(32_000, 400, 115_200);
            let cap = state.radio_capacity.as_mut().unwrap();
            // 4 KiB of earlier air: about 0.5 s of debt at 64 kbit/s.
            cap.committed(Instant::now(), Some(32_000), 4096);
            assert!(
                !cap.ready_for(Instant::now(), Some(32_030), true),
                "the air debt holds ordinary frames"
            );
        }
        // Bytes really still on the wire hold even a new Abort.
        set_clock(32_001);
        assert!(
            uart.send_data_with_priority(&abort(3), 255).is_err(),
            "a new Abort waits for bytes still on the wire"
        );
        // The wire done (within its 10 ms lookahead), the air debt is not wire time.
        set_clock(32_030);
        uart.send_data_with_priority(&abort(3), 255)
            .expect("a new Abort is not held by air-share debt");
        assert!(drain() > 0, "the new Abort is on the wire");
    }

    /// The same new Abort on two links goes at once on each: one link's
    /// write of the packet must not make the other link's first copy a
    /// re-send (held for the gap or paced). A re-send on either link is
    /// still held while RF holds the air. Simulation clock, no sleeps.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_same_new_abort_goes_at_once_on_each_link() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_NEW_ABORT_TWO_LINKS_CHILD";
        const NAME: &str = "comms::raw_uart_tests::the_same_new_abort_goes_at_once_on_each_link";
        if std::env::var_os(CHILD).is_none() {
            let clock = std::env::temp_dir().join(format!(
                "gs-new-abort-two-links-{}.clock",
                std::process::id()
            ));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let set_clock = |now: u64| std::fs::write(&clock, now.to_string()).unwrap();
        let abort = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("ABORT")],
                "GS",
                1,
                std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
            )
            .unwrap(),
        )
        .to_vec();
        let link = || {
            let (mut peer, port) = serialport::TTYPort::pair().unwrap();
            peer.set_timeout(Duration::from_millis(1)).unwrap();
            let (mut uart, mesh, _) = recovery_uart_fixture(port);
            {
                let mut capacity =
                    rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
                capacity.enable_turn_gate();
                uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
            }
            uart.enable_radio_capacity_control();
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", 30_000);
            (uart, peer, mesh)
        };
        let drain = |peer: &mut serialport::TTYPort| {
            let mut buf = [0u8; 4096];
            let mut total = 0;
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n;
            }
            total
        };
        let (mut a, mut peer_a, _mesh_a) = link();
        let (mut b, mut peer_b, _mesh_b) = link();

        // RF holds the air throughout.
        note_air_rx_now();
        a.send_data_with_priority(&abort, 255)
            .expect("the Abort goes at once on link A");
        assert!(drain(&mut peer_a) > 0, "the Abort is on link A's wire");
        // A host stall later, RF still on air: link B's first copy of the same
        // packet is a new Abort there, not a re-send held for the gap.
        set_clock(30_040);
        note_air_rx_now();
        b.send_data_with_priority(&abort, 255)
            .expect("the same Abort goes at once on link B");
        assert!(drain(&mut peer_b) > 0, "the Abort is on link B's wire");
        // Real re-sends on either link still wait for the station's gap.
        set_clock(30_045);
        note_air_rx_now();
        assert!(
            a.send_data_with_priority(&abort, 255).is_err(),
            "a re-send on link A waits for the gap"
        );
        assert!(
            b.send_data_with_priority(&abort, 255).is_err(),
            "a re-send on link B waits for the gap"
        );
        assert_eq!(
            drain(&mut peer_a) + drain(&mut peer_b),
            0,
            "no re-send reached either wire"
        );
    }

    /// R30: an ABORT written out of turn (inside RF's burst) went alone, and
    /// its FLIGHT_STATE=15 then waited for the next gap the station heard
    /// (+256 ms, +292 ms). The Abort's FLIGHT_STATE write must leave with it
    /// or right after it, never held for a turn, at the priority the SDK
    /// hands it (managed variables are network control, 254).
    #[test]
    #[cfg(target_os = "linux")]
    fn an_out_of_turn_abort_is_followed_at_once_by_its_flight_state() {
        const CHILD: &str = "GS_TURN_ABORT_STATE_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::an_out_of_turn_abort_is_followed_at_once_by_its_flight_state";
        if std::env::var_os(CHILD).is_none() {
            for priority in ["254", "255"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                    .env(CHILD, priority)
                    .env_remove("GS_RADIO_TURN_TAKING")
                    .env_remove("GS_SIM_CLOCK_FILE")
                    .env_remove("GS_SIMULATED_SERIAL_PTY")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "priority {priority}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
        let state_priority: u8 = std::env::var(CHILD).unwrap().parse().unwrap();
        crate::telemetry_schema::initialize().unwrap();
        let pack = |name: &str, endpoint: &str, stamp: u64, payload: &[u8]| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint(endpoint)],
                    "GS",
                    stamp,
                    std::sync::Arc::from(payload),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        let now = mesh.lock().unwrap().now();
        mesh.lock()
            .unwrap()
            .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        let abort = pack("ABORT", "ABORT", 1, b"SEDS_MANUAL_ABORT_V1:K");
        let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 1, &[15]);
        // RF holds the air: an ordinary frame would wait for the gap.
        note_air_rx_now();
        uart.send_data_with_priority(&abort, 255)
            .expect("the ABORT goes at once");
        note_air_rx_now();
        let start = Instant::now();
        let mut sent = uart.send_data_with_priority(&state, state_priority).is_ok();
        while !sent && start.elapsed() < Duration::from_millis(5) {
            note_air_rx_now();
            std::thread::sleep(Duration::from_millis(1));
            sent = uart.send_data_with_priority(&state, state_priority).is_ok();
        }
        assert!(
            sent,
            "the Abort's FLIGHT_STATE=15 at priority {state_priority} waited for a turn"
        );
    }

    /// A standby RRLS's HOST_CONTROL (observe refresh, discovery) waits for
    /// 20 ms of quiet air, at most 200 ms (rrls-txgap root cause: sent blind,
    /// most met GS or RF air and were lost). Wall time: no simulation clock.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_standby_rrls_sends_host_control_in_quiet_air_within_a_bound() {
        const CHILD: &str = "GS_TURN_RRLS_HOST_CONTROL_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::a_standby_rrls_sends_host_control_in_quiet_air_within_a_bound";
        if std::env::var_os(CHILD).is_none() {
            for variant in ["chatty", "quiet"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                    .env(CHILD, variant)
                    .env_remove("GS_RADIO_TURN_TAKING")
                    .env_remove("GS_SIM_CLOCK_FILE")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{variant}: {}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        }
        let chatty = std::env::var(CHILD).unwrap() == "chatty";
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let mesh = Arc::new(Mutex::new(crate::rrls::Mesh::new(
            crate::rrls::Role::Rrls,
            1,
        )));
        let mut uart = UartComms::test_mesh_pty(port, mesh.clone());
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        crate::rrls::set_takeover_for_test(false);
        let mut payload = vec![0; 132];
        payload[..4].copy_from_slice(b"CP\x01\x00");
        {
            let mut mesh = mesh.lock().unwrap();
            let now = mesh.now();
            assert!(mesh.queue_command_proxy(&payload, now));
        }
        let start = Instant::now();
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        let sent = loop {
            // GS or RF bytes heard every 5 ms (chatty), or none after 50 ms.
            if chatty || start.elapsed() < Duration::from_millis(50) {
                note_air_rx_now();
            }
            uart.flush_recovery_output(0).unwrap();
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            if out.windows(5).any(|w| {
                w[..2] == [RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1]
                    && crate::rrls::kind_of(&w[4..]) == Some(11)
            }) {
                break start.elapsed();
            }
            assert!(
                start.elapsed() < Duration::from_millis(600),
                "HOST_CONTROL never sent"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        if chatty {
            assert!(
                sent >= Duration::from_millis(195),
                "waited only {sent:?} on busy air"
            );
            assert!(
                sent <= Duration::from_millis(300),
                "bounded wait, sent at {sent:?}"
            );
        } else {
            assert!(
                sent >= Duration::from_millis(65),
                "sent {sent:?}: before 20 ms of quiet air"
            );
            assert!(
                sent <= Duration::from_millis(150),
                "sent {sent:?}: quiet air must not wait for the bound"
            );
        }
    }

    /// An RRLS keeps its own pacing while it relays (its own frames only wait,
    /// at most 200 ms, for quiet air), but during a takeover it transmits
    /// AV-bay traffic itself and takes the station's air turns.
    #[test]
    #[cfg(target_os = "linux")]
    fn an_rrls_takes_air_turns_only_while_it_has_taken_over_the_av_bay() {
        const CHILD: &str = "GS_TURN_RRLS_TAKEOVER_CHILD";
        const NAME: &str = "comms::raw_uart_tests::an_rrls_takes_air_turns_only_while_it_has_taken_over_the_av_bay";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let packet = |name: &str| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        };
        let ordinary = packet("FLIGHT_STATE");
        let abort = packet("ABORT");
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 1);
        let mut uart = UartComms::test_mesh_pty(port, Arc::new(Mutex::new(mesh)));
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        let tuple = |uart: &UartComms| {
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .turn_flags()
        };
        // The profile tuple declares the cadence either way: relaying and
        // takeover negotiate the same budget with RF.
        let declared = tuple(&uart);
        assert_eq!(
            declared,
            crate::rrls::budget_negotiation::Profile::TURN_CADENCE
        );
        // Wall time throughout (no simulation clock in this child).
        let step = |uart: &UartComms, takeover: bool| {
            // The AV bay transmits without a gap.
            note_air_rx_now();
            crate::rrls::set_takeover_for_test(takeover);
            (
                uart.transmit_ready_for(16, &ordinary),
                uart.transmit_ready_for(16, &abort),
            )
        };
        // Relaying (standby): its own frames wait for quiet air, at most
        // 200 ms; ABORT never waits.
        let held = Instant::now();
        let waited = loop {
            let (own, abort) = step(&uart, false);
            assert!(abort, "ABORT is never held");
            if own {
                break held.elapsed();
            }
            assert!(
                held.elapsed() < Duration::from_millis(400),
                "own frame held past its bound"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            waited >= Duration::from_millis(195),
            "own frames wait for quiet air: {waited:?}"
        );
        for _ in 0..200 {
            assert_eq!(
                step(&uart, true),
                (false, true),
                "in takeover: ordinary frames wait for the gap, ABORT never"
            );
        }
        assert_eq!(tuple(&uart), declared);
        // Hand-back: relaying again; quiet air sends at once.
        assert_eq!(step(&uart, false).1, true);
        std::thread::sleep(Duration::from_millis(30));
        assert!(
            uart.transmit_ready_for(16, &ordinary),
            "20 ms of quiet air: {}",
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .hold_detail(Instant::now(), crate::simulation_clock_ms())
        );
        crate::rrls::set_takeover_for_test(false);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn late_third_command_joins_only_the_open_bounded_uart_packet() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_LATE_THIRD_PTY_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::late_third_command_joins_only_the_open_bounded_uart_packet";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-late-third-{}.clock", std::process::id()));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let packets = [
            "FLIGHT_STATE",
            "AV_BAY_UNDERGLOW",
            "FLIGHT_BUZZER",
            "FLIGHT_COMMAND",
        ]
        .map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        {
            let mut state = uart.write_lock.lock().unwrap();
            let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16);
            capacity.committed(Instant::now(), Some(30000), 21);
            state.wire.committed(30000, 21, 115200);
            capacity.drained_virtual(state.wire.stop_us());
            state.radio_capacity = Some(capacity);
        }
        std::fs::write(&clock, "30002").unwrap();
        uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1])])
            .unwrap();
        let expected = packets[..3]
            .iter()
            .flat_map(|p| {
                let mesh = uart.recovery.as_ref().unwrap().lock().unwrap();
                build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(expected.len() <= RADIO_COMMAND_BATCH_MAX_BYTES);
        assert!(
            !uart.transmit_ready_for(255, &packets[2]),
            "UART stop bit still gates a late sibling"
        );
        std::fs::write(&clock, "30018").unwrap();
        assert!(
            !uart.transmit_ready_for(255, &packets[0]),
            "a retry must not reuse a batch slot"
        );
        assert!(
            uart.transmit_ready_for(255, &packets[2]),
            "third command arrived while the same modem packet is still open"
        );
        uart.send_data_with_priority(&packets[2], 255).unwrap();
        let mut received = vec![0; expected.len()];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, expected);
        assert!(
            !uart.transmit_ready_for(255, &packets[3]),
            "no fourth command may borrow capacity"
        );
        std::fs::write(&clock, "30025").unwrap();
        assert!(
            !uart.transmit_ready_for(255, &packets[3]),
            "UART completion must not renew the third slot"
        );
        let state = uart.write_lock.lock().unwrap();
        assert!(
            !state
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready(Instant::now(), Some(30025)),
            "all original per-frame airtime debt remains owed"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn primary_late_single_command_joins_only_one_existing_uart_packet() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_PRIMARY_SINGLE_TAIL_PTY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::primary_late_single_command_joins_only_one_existing_uart_packet";
        if std::env::var_os(CHILD).is_none() {
            let clock = std::env::temp_dir().join(format!(
                "gs-primary-single-tail-{}.clock",
                std::process::id()
            ));
            std::fs::write(&clock, "35000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND", "FLIGHT_BUZZER"].map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64000, 15, 16));
        std::fs::write(&clock, "35002").unwrap();
        uart.send_data_with_priority(&packets[0], 255).unwrap();
        assert!(
            !uart.transmit_ready_for(255, &packets[1]),
            "actual UART stop bit still applies"
        );
        std::fs::write(&clock, "35008").unwrap();
        assert!(
            uart.transmit_ready_for(255, &packets[1]),
            "late producer must use the primary's still-open packet"
        );
        uart.send_data_with_priority(&packets[1], 255).unwrap();
        let expected = packets[..2]
            .iter()
            .flat_map(|p| {
                let mesh = shared.lock().unwrap();
                build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(expected.len() <= RADIO_COMMAND_BATCH_MAX_BYTES);
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        std::fs::write(&clock, "35014").unwrap();
        assert!(
            !uart.transmit_ready_for(255, &packets[2]),
            "the single continuation is consumed"
        );
        let error = uart.send_data_with_priority(&packets[2], 255).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn relay_replayed_pair_yields_idle_boundary_and_keeps_owner_receipts_ahead() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_REPLAYED_PAIR_PTY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::relay_replayed_pair_yields_idle_boundary_and_keeps_owner_receipts_ahead";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-replayed-pair-{}.clock", std::process::id()));
            std::fs::write(&clock, "35000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let wrap = crate::rrls::encode;
        let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND"].map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let ids = packets
            .each_ref()
            .map(|p| radio_packet_boundary_contract(255, p).unwrap().0);
        let receipts = ids.map(|id| {
            serialize::pack_packet(
                &Packet::new(
                    sedsnet::config::DataType::ReliableAck,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "RF",
                    1,
                    std::sync::Arc::from(id.to_le_bytes()),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        // The relay hears the AV bay; a5ab02b relays uplink only then.
        mesh.assume_av_bay_heard_for_test();
        let mut health = 1u32.to_le_bytes().to_vec();
        health.extend_from_slice(&1u32.to_le_bytes());
        health.push(0);
        mesh.incoming(true, &wrap(0, &health), 35000);
        *shared.lock().unwrap() = mesh;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64000, 35, 16));
        std::fs::write(&clock, "35088").unwrap();
        for packet in &packets {
            shared
                .lock()
                .unwrap()
                .incoming(true, &wrap(2, packet), 35088);
        }
        uart.flush_recovery_output(0).unwrap();
        let expected = packets
            .iter()
            .flat_map(|p| build_raw_uart_command_frame(&wrap(5, p)).unwrap())
            .collect::<Vec<_>>();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        {
            let mut state = uart.write_lock.lock().unwrap();
            let cap = state.radio_capacity.as_mut().unwrap();
            cap.committed(Instant::now(), Some(35210), 47);
            cap.committed(Instant::now(), Some(35233), 59);
            cap.committed(Instant::now(), Some(35294), 150);
            cap.drained_virtual(35307021);
        }
        std::fs::write(&clock, "35344").unwrap();
        for packet in &packets {
            shared
                .lock()
                .unwrap()
                .incoming(true, &wrap(2, packet), 35344);
        }
        uart.flush_recovery_output(0).unwrap();
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "an already-owned retry pair must not bypass the actual quiet boundary"
        );
        std::fs::write(&clock, "35363").unwrap();
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(5, &packets[0])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            peer.bytes_to_read().unwrap(),
            0,
            "only one replay enters this physical packet"
        );
        for (i, now) in [(0, 35381), (1, 35387)] {
            std::fs::write(&clock, now.to_string()).unwrap();
            shared.lock().unwrap().incoming(false, &receipts[i], now);
            uart.flush_recovery_output(0).unwrap();
            let expected = build_raw_uart_command_frame(&wrap(1, &receipts[i])).unwrap();
            let mut actual = vec![0; expected.len()];
            peer.read_exact(&mut actual)
                .expect("return receipt must pass the retained replay");
            assert_eq!(actual, expected);
            assert_eq!(peer.bytes_to_read().unwrap(), 0);
        }
        let mut mesh = shared.lock().unwrap();
        let retained = mesh
            .begin_transmission(35387)
            .expect("second replay must remain owned");
        assert_eq!(retained.frame().bytes, wrap(5, &packets[1]));
        mesh.finish_transmission(retained, false);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn relay_air_serialized_command_sibling_keeps_one_packet_and_retained_ownership() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_RELAY_LATE_SIBLING_PTY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::relay_air_serialized_command_sibling_keeps_one_packet_and_retained_ownership";
        if std::env::var_os(CHILD).is_none() {
            let clock =
                std::env::temp_dir().join(format!("gs-relay-late-{}.clock", std::process::id()));
            std::fs::write(&clock, "35000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let wrap = crate::rrls::encode;
        let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND", "FLIGHT_BUZZER"].map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        // The relay hears the AV bay; a5ab02b relays uplink only then.
        mesh.assume_av_bay_heard_for_test();
        let mut health = 1u32.to_le_bytes().to_vec();
        health.extend_from_slice(&1u32.to_le_bytes());
        health.push(0);
        mesh.incoming(true, &wrap(0, &health), 35000);
        assert!(mesh.active(35000));
        *shared.lock().unwrap() = mesh;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64000, 15, 16));
        for (i, now) in [(0, 35089), (1, 35095)] {
            std::fs::write(&clock, now.to_string()).unwrap();
            shared
                .lock()
                .unwrap()
                .incoming(true, &wrap(2, &packets[i]), now);
            uart.flush_recovery_output(0).unwrap();
            let expected = build_raw_uart_command_frame(&wrap(5, &packets[i])).unwrap();
            let mut actual = vec![0; expected.len()];
            peer.read_exact(&mut actual)
                .expect("second air-serialized command must join the still-open relay packet");
            assert_eq!(actual, expected);
        }
        // One late sibling consumes the only remaining slot; no fresh loan,
        // priority bypass or dropped owner is allowed for the next command.
        std::fs::write(&clock, "35101").unwrap();
        shared
            .lock()
            .unwrap()
            .incoming(true, &wrap(2, &packets[2]), 35101);
        uart.flush_recovery_output(0).unwrap();
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
        {
            let mut mesh = shared.lock().unwrap();
            let owned = mesh
                .begin_transmission(35101)
                .expect("refused third command remains owned");
            assert_eq!(owned.frame().bytes, wrap(5, &packets[2]));
            mesh.finish_transmission(owned, false);
        }
        std::fs::write(&clock, "35200").unwrap();
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(5, &packets[2])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        assert!(shared.lock().unwrap().begin_transmission(35200).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn relay_air_serialized_receipt_sibling_keeps_one_packet_and_retained_ownership() {
        if !cfg!(feature = "firmware_sim") {
            crate::mode_suite!(Hitl);
        }
        const CHILD: &str = "GS_RELAY_LATE_RECEIPT_PTY_CHILD";
        const NAME: &str = "comms::raw_uart_tests::relay_air_serialized_receipt_sibling_keeps_one_packet_and_retained_ownership";
        if std::env::var_os(CHILD).is_none() {
            let clock = std::env::temp_dir().join(format!(
                "gs-relay-late-receipt-{}.clock",
                std::process::id()
            ));
            std::fs::write(&clock, "35000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::telemetry_schema::initialize().unwrap();
        let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
        let wrap = crate::rrls::encode;
        let packets = [101u64, 102, 103].map(|id| {
            serialize::pack_packet(
                &Packet::new(
                    sedsnet::config::DataType::ReliableAck,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "RF",
                    id,
                    std::sync::Arc::from(id.to_le_bytes()),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        // The relay hears the AV bay; a5ab02b relays uplink only then.
        mesh.assume_av_bay_heard_for_test();
        let mut health = 1u32.to_le_bytes().to_vec();
        health.extend_from_slice(&1u32.to_le_bytes());
        health.push(0);
        mesh.incoming(true, &wrap(0, &health), 35000);
        assert!(mesh.active(35000));
        *shared.lock().unwrap() = mesh;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64000, 15, 16));
        for (i, now) in [(0, 35089), (1, 35095)] {
            std::fs::write(&clock, now.to_string()).unwrap();
            shared.lock().unwrap().incoming(false, &packets[i], now);
            uart.flush_recovery_output(0).unwrap();
            let expected = build_raw_uart_command_frame(&wrap(1, &packets[i])).unwrap();
            let mut actual = vec![0; expected.len()];
            peer.read_exact(&mut actual)
                .expect("second air-serialized receipt must join the still-open relay packet");
            assert_eq!(actual, expected);
        }
        // One late sibling consumes the only remaining slot; no fresh loan,
        // priority bypass or dropped owner is allowed for the next receipt.
        std::fs::write(&clock, "35101").unwrap();
        shared.lock().unwrap().incoming(false, &packets[2], 35101);
        uart.flush_recovery_output(0).unwrap();
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
        {
            let mut mesh = shared.lock().unwrap();
            let owned = mesh
                .begin_transmission(35101)
                .expect("refused third receipt remains owned");
            assert_eq!(owned.frame().bytes, wrap(1, &packets[2]));
            mesh.finish_transmission(owned, false);
        }
        std::fs::write(&clock, "35200").unwrap();
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(1, &packets[2])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(actual, expected);
        assert!(shared.lock().unwrap().begin_transmission(35200).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn three_managed_commands_share_the_existing_radio_frame_bound() {
        crate::telemetry_schema::initialize().unwrap();
        let packets = ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"].map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        let expected = packets
            .iter()
            .flat_map(|p| {
                let shared = uart.recovery.as_ref().unwrap().lock().unwrap();
                build_raw_uart_command_frame(
                    &shared.local_tx(false, p, shared.now()).unwrap().bytes,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(expected.len() <= 192);
        assert!(packets.iter().all(|p| is_radio_batch_command(255, p)));
        let mut corrupt = packets[2].clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(
            uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1]), (255, &corrupt)])
                .is_err()
        );
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
        uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1]), (255, &packets[2])])
            .unwrap();
        let mut received = vec![0; expected.len()];
        std::io::Read::read_exact(&mut peer, &mut received).unwrap();
        assert_eq!(received, expected);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn command_pair_uart_keeps_original_frames_and_blocks_additional_loan() {
        crate::telemetry_schema::initialize().unwrap();
        let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND"].map(|name| {
            serialize::pack_packet(
                &Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "GS",
                    1,
                    std::sync::Arc::from([1u8]),
                )
                .unwrap(),
            )
            .to_vec()
        });
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 15, 16));
        let expected = packets
            .iter()
            .flat_map(|p| {
                let shared = uart.recovery.as_ref().unwrap().lock().unwrap();
                build_raw_uart_command_frame(
                    &shared.local_tx(false, p, shared.now()).unwrap().bytes,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let packet = serialize::unpack_packet(&packets[1]).unwrap();
        for header in [
            serialize::ReliableHeader {
                flags: 0,
                seq: 7,
                ack: 0,
            },
            serialize::ReliableHeader {
                flags: serialize::RELIABLE_FLAG_UNORDERED,
                seq: 7,
                ack: 0,
            },
            serialize::ReliableHeader {
                flags: serialize::RELIABLE_FLAG_ACK_ONLY,
                seq: 0,
                ack: 7,
            },
            serialize::ReliableHeader {
                flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
                seq: 7,
                ack: 0,
            },
            serialize::ReliableHeader {
                flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
                seq: 0,
                ack: 11,
            },
        ] {
            let ineligible = serialize::pack_packet_with_reliable(&packet, header);
            assert!(!is_radio_batch_command(255, &ineligible));
            assert!(
                uart.send_command_batch(&[(255, &packets[0]), (255, &ineligible)])
                    .is_err()
            );
        }
        let mut malformed = packets[1].clone();
        let removed = malformed.len() - 5;
        malformed.remove(removed);
        let end = malformed.len() - 4;
        let crc = crc32fast::hash(&malformed[..end]);
        malformed[end..].copy_from_slice(&crc.to_le_bytes());
        assert!(serialize::peek_frame_info(&malformed).is_ok());
        assert!(serialize::unpack_packet(&malformed).is_err());
        assert!(!is_radio_batch_command(255, &malformed));
        assert!(
            uart.send_command_batch(&[(255, &packets[0]), (255, &malformed)])
                .is_err()
        );
        assert!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready(Instant::now(), None),
            "invalid payload never spends capacity or a logical boundary"
        );
        let mut probe = [0; 1];
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        assert!(
            peer.read(&mut probe).is_err(),
            "malformed second frame must be rejected before either write"
        );
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let len = expected.len();
        assert!(len <= 128);
        let reader = std::thread::spawn(move || {
            let mut actual = vec![0; len];
            peer.read_exact(&mut actual).unwrap();
            (peer, actual)
        });
        uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1])])
            .unwrap();
        let (_peer, actual) = reader.join().unwrap();
        assert_eq!(actual, expected);
        assert!(
            !uart.transmit_ready_for(255, &packets[0]),
            "combined close retains actual UART quiet"
        );
    }
    #[cfg(target_os = "linux")]
    fn mesh_receipt_pair_fixture(
        port: serialport::TTYPort,
    ) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
        crate::telemetry_schema::initialize().unwrap();
        let (uart, shared, _) = recovery_uart_fixture(port);
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        let mut health = 1u32.to_le_bytes().to_vec();
        health.extend_from_slice(&1u32.to_le_bytes());
        health.push(0);
        let health = crate::rrls::encode(0, &health);
        mesh.incoming(true, &health, 0);
        for id in [10u64, 11] {
            let bytes = serialize::pack_packet(
                &Packet::new(
                    sedsnet::config::DataType::ReliableAck,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "RF",
                    1,
                    std::sync::Arc::from(id.to_le_bytes()),
                )
                .unwrap(),
            );
            mesh.incoming(false, &bytes, 0);
        }
        let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
        assert!(tx.follower_frame().is_some());
        let mut expected = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
        expected.extend_from_slice(
            &build_raw_uart_command_frame(&tx.follower_frame().unwrap().bytes).unwrap(),
        );
        mesh.finish_bounded_transmission(tx, false);
        *shared.lock().unwrap() = mesh;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 35, 16));
        (uart, shared, expected)
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn mesh_receipt_pair_uart_writes_both_original_frames_in_one_owned_admission() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, expected) = mesh_receipt_pair_fixture(port);
        let len = expected.len();
        assert!(len <= 128);
        let reader = std::thread::spawn(move || {
            let mut actual = vec![0; len];
            peer.read_exact(&mut actual).unwrap();
            (peer, actual)
        });
        uart.flush_recovery_output(0).unwrap();
        let (_peer, actual) = reader.join().unwrap();
        assert_eq!(actual, expected);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
        assert!(
            !uart
                .write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready(Instant::now(), None)
        );
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn mesh_receipt_pair_uart_failure_restores_both_original_frames() {
        const CHILD: &str = "GS_MESH_RECEIPT_FAILURE_CHILD";
        const NAME: &str =
            "comms::raw_uart_tests::mesh_receipt_pair_uart_failure_restores_both_original_frames";
        if std::env::var_os(CHILD).is_none() {
            // TTYPort::pair's master lacks CLOEXEC. A concurrently spawned air
            // campaign can inherit it and keep this slave writable after drop.
            // Create this test's PTY only after entering its isolated process.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated closed-PTY ownership regression failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }
        let (peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, shared, expected) = mesh_receipt_pair_fixture(port);
        drop(peer);
        assert!(uart.flush_recovery_output(0).is_err());
        assert_eq!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ordinary_service_credit_ms(),
            0
        );
        let mut mesh = shared.lock().unwrap();
        let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
        let mut actual = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
        actual.extend_from_slice(
            &build_raw_uart_command_frame(&tx.follower_frame().unwrap().bytes).unwrap(),
        );
        assert_eq!(actual, expected);
        mesh.finish_bounded_transmission(tx, false);
        assert!(
            uart.write_lock
                .lock()
                .unwrap()
                .radio_capacity
                .as_ref()
                .unwrap()
                .ready(Instant::now(), None)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn counted_uart_error_reports_the_physical_prefix_without_completing_logical_packets() {
        let (sender, _peer) = UnixStream::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        let mut accepted = 0;
        let bytes = vec![0u8; 2_000_000];
        assert!(
            write_all_fd_with_poll_counted(
                sender.as_raw_fd(),
                &bytes,
                Duration::from_millis(1),
                &mut accepted
            )
            .is_err()
        );
        assert!(accepted > 0 && accepted < bytes.len());
        // Caller still owns every original byte after a failed physical write.
        assert_eq!(bytes.len(), 2_000_000);
        let wall = Instant::now();
        let mut capacity = rfd_capacity::Capacity::new(64_000, 15, 16);
        capacity.committed(wall, Some(10), accepted);
        assert_eq!(
            capacity.ordinary_service_credit_ms(),
            0,
            "partial logical IO cannot fund a close"
        );
        assert!(
            !capacity.ready(wall, Some(11)),
            "accepted partial bytes retain full airtime debt"
        );
    }

    #[test]
    #[cfg(unix)]
    fn recovery_uart_failed_write_retains_the_exact_queued_frame() {
        let (peer, port) = serialport::TTYPort::pair().unwrap();
        let (mut uart, shared, expected) = recovery_uart_fixture(port);
        drop(peer);
        assert!(
            uart.drain_recovery_frames().is_err(),
            "closed PTY must fail IO"
        );
        let mut mesh = shared.lock().unwrap();
        let transmission = mesh.begin_transmission(0).expect("failed frame retained");
        assert_eq!(
            build_raw_uart_command_frame(&transmission.frame().bytes).unwrap(),
            expected
        );
        mesh.finish_transmission(transmission, false);
    }

    #[test]
    #[cfg(unix)]
    fn recovery_uart_success_releases_only_the_written_frame() {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, expected) = recovery_uart_fixture(port);
        // A PTY driver may wait for its peer during flush; real UART TX/RX
        // proceed concurrently too. Start the reader before draining output.
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut actual = vec![0; length];
            peer.read_exact(&mut actual).unwrap();
            (peer, actual)
        });
        uart.drain_recovery_frames().unwrap();
        let (_peer, actual) = reader.join().unwrap();
        assert_eq!(actual, expected);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn completed_mesh_ordinary_uart_io_funds_only_the_written_frame() {
        crate::telemetry_schema::initialize().unwrap();
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(100)).unwrap();
        let (mut uart, shared, _) = recovery_uart_fixture(port);
        let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
        let mut health = 1u32.to_le_bytes().to_vec();
        health.extend_from_slice(&1u32.to_le_bytes());
        health.push(0);
        let health = crate::rrls::encode(0, &health);
        mesh.incoming(true, &health, 0);
        let bytes = serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("BAROMETER_DATA"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "FC",
                1,
                std::sync::Arc::from([0u8; 12]),
            )
            .unwrap(),
        );
        mesh.incoming(false, &bytes, 0);
        let tx = mesh.begin_transmission(0).unwrap();
        let expected = if tx.frame().command {
            build_raw_uart_command_frame(&tx.frame().bytes).unwrap()
        } else {
            build_raw_uart_frame(&tx.frame().bytes).unwrap()
        };
        assert!(tx.successful_ordinary_service_bytes() > 0);
        mesh.finish_transmission(tx, false);
        *shared.lock().unwrap() = mesh;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 35, 16));
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut actual = vec![0; length];
            peer.read_exact(&mut actual).unwrap();
            (peer, actual)
        });
        uart.flush_recovery_output(0).unwrap();
        let (_peer, actual) = reader.join().unwrap();
        assert_eq!(actual, expected);
        let state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        let earned = ((length + 16) * 8000).div_ceil(22_400).min(55) as u8;
        assert_eq!(cap.ordinary_service_credit_ms(), earned);
        assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn scalar_uart_short_write_must_retain_physical_prefix_debt() {
        struct ResetBudget;
        impl Drop for ResetBudget {
            fn drop(&mut self) {
                SCALAR_UART_WRITE_BUDGET.with(|slot| slot.set(None));
            }
        }
        for accepted_limit in [512usize, 1024, 2048, 3072] {
            let (mut peer, port) = serialport::TTYPort::pair().unwrap();
            configure_linux_raw_serial(port.as_raw_fd(), 115200, false).unwrap();
            peer.set_timeout(Duration::from_secs(1)).unwrap();
            let (mut uart, _, _) = recovery_uart_fixture(port);
            uart.recovery = None;
            uart.write_lock.lock().unwrap().radio_capacity =
                Some(rfd_capacity::Capacity::new(64_000, 35, 16));
            SCALAR_UART_WRITE_BUDGET.with(|slot| {
                assert!(
                    slot.replace(Some((uart.inner.as_raw_fd(), accepted_limit)))
                        .is_none()
                )
            });
            let _reset = ResetBudget;
            let payload = vec![0x77u8; 4096];
            let result = uart.send_data_with_priority(&payload, 0);
            assert!(
                result.is_err(),
                "the complete logical frame must remain retryable"
            );
            let mut physical_prefix = vec![0; accepted_limit];
            peer.read_exact(&mut physical_prefix).unwrap();
            assert_eq!(
                physical_prefix,
                build_raw_uart_frame(&payload).unwrap()[..accepted_limit]
            );
            assert!(
                accepted_limit > 0 && accepted_limit < payload.len() + RAW_UART_FRAME_HEADER_SIZE
            );
            let state = uart.write_lock.lock().unwrap();
            let cap = state.radio_capacity.as_ref().unwrap();
            let debt_ms = ((accepted_limit + 16) * 8000).div_ceil(22_400);
            assert!(
                !cap.ready(Instant::now(), None),
                "actual physical prefix stays charged after logical failure"
            );
            assert_eq!(cap.ordinary_service_credit_ms(), 0);
            if let Some(clock) = crate::simulation_clock_ms() {
                let stop = clock * 1000 + (accepted_limit as u64 * 10_000_000).div_ceil(115_200);
                assert_eq!(state.wire.stop_us(), stop);
                assert_eq!(cap.next_packet_virtual_ms(), Some(stop.div_ceil(1000) + 55));
                assert!(!cap.ready(Instant::now(), Some(clock + debt_ms as u64 - 1)));
                assert!(cap.ready(Instant::now(), Some(clock + debt_ms as u64)));
            }
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn virtual_scalar_uart_partial_preserves_accepted_stop_and_quiet() {
        crate::mode_suite!(Hitl);
        let path =
            std::env::temp_dir().join(format!("gs-scalar-prefix-clock-{}.txt", std::process::id()));
        std::fs::write(&path, "9080").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "comms::raw_uart_tests::scalar_uart_short_write_must_retain_physical_prefix_debt",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("GS_SIM_CLOCK_FILE", &path)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(path);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[test]
    fn i2c_adapter_passes_small_transport_fragments_to_router_reassembly() {
        let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
        let delivered_from_handler = delivered.clone();
        let receiver = Router::new(sedsnet::router::RouterConfig::new([
            sedsnet::router::EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                move |packet| {
                    delivered_from_handler.lock().unwrap().push(packet.clone());
                    Ok(())
                },
            ),
        ]));
        let receiver_side = receiver.add_side_packed_small_packets("pico-i2c", |_| Ok(()), 24);
        let fragments = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let fragments_from_tx = fragments.clone();
        let sender = Router::new(sedsnet::router::RouterConfig::new([]));
        sender.add_side_packed_small_packets(
            "gateway-uart",
            move |payload| {
                fragments_from_tx.lock().unwrap().push(payload.to_vec());
                Ok(())
            },
            24,
        );
        let packet = Packet::from_f32_slice(
            crate::telemetry_schema::data_type("GPS_DATA"),
            &[1.0, 2.0, 3.0],
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            123,
        )
        .unwrap();
        sender.tx(packet.clone()).unwrap();

        let fragments = fragments.lock().unwrap().clone();
        assert!(fragments.len() > 1, "test packet was not fragmented");
        for fragment in fragments {
            let framed = build_raw_uart_frame(&fragment).unwrap();
            assert!(
                queue_i2c_router_payload(&receiver, receiver_side, &framed, &mut |_| {},).unwrap()
            );
        }
        receiver.process_all_queues().unwrap();

        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].data_type(), packet.data_type());
        assert_eq!(delivered[0].payload(), packet.payload());
    }

    #[test]
    #[cfg(unix)]
    fn uart_adapter_passes_small_transport_fragments_to_router_reassembly() {
        let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
        let delivered_from_handler = delivered.clone();
        let receiver = Router::new(sedsnet::router::RouterConfig::new([
            sedsnet::router::EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                move |packet| {
                    delivered_from_handler.lock().unwrap().push(packet.clone());
                    Ok(())
                },
            ),
        ]));
        let receiver_side = receiver.add_side_packed_small_packets("radio", |_| Ok(()), 24);

        let fragments = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let fragments_from_tx = fragments.clone();
        let sender = Router::new(sedsnet::router::RouterConfig::new([]));
        sender.add_side_packed_small_packets(
            "radio",
            move |payload| {
                fragments_from_tx.lock().unwrap().push(payload.to_vec());
                Ok(())
            },
            24,
        );
        let packet = Packet::from_f32_slice(
            crate::telemetry_schema::data_type("GPS_DATA"),
            &[1.0, 2.0, 3.0],
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            123,
        )
        .unwrap();
        sender.tx(packet.clone()).unwrap();

        let fragments = fragments.lock().unwrap().clone();
        assert!(fragments.len() > 1, "test packet was not fragmented");
        assert!(
            fragments
                .iter()
                .any(|fragment| !is_valid_serialized_packet_or_ack(fragment)),
            "transport fragments unexpectedly all parsed as canonical packets"
        );
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let mut uart = UartComms {
            #[cfg(target_os = "linux")]
            inner: port,
            #[cfg(not(target_os = "linux"))]
            inner: Box::new(port),
            side_id: Some(receiver_side),
            rx_buf: Vec::new(),
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: SerialProtocol::RawUart,
            recovery: None,
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 115200,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        };
        for fragment in fragments {
            let framed = build_raw_uart_frame(&fragment).unwrap();
            uart.rx_buf.extend_from_slice(&framed[..2]);
            assert!(
                !uart
                    .process_buffered_payloads_with_budget(
                        &mut |_| panic!("partial frame delivered"),
                        8
                    )
                    .unwrap()
            );
            uart.rx_buf.extend_from_slice(&framed[2..]);
            let mut delivered_bytes = 0;
            uart.process_buffered_payloads_with_budget(
                &mut |payload| {
                    delivered_bytes += payload.len();
                    queue_uart_router_payload(
                        &receiver,
                        receiver_side,
                        &payload,
                        &SerialProtocol::RawUart,
                        &mut |_| {},
                    )
                    .unwrap();
                },
                8,
            )
            .unwrap();
            assert_eq!(delivered_bytes, fragment.len());
        }
        receiver.process_all_queues().unwrap();

        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].data_type(), packet.data_type());
        assert_eq!(delivered[0].payload(), packet.payload());
    }

    #[test]
    fn raw_uart_interleaved_radio_producers_recover_after_fragment_crc_loss() {
        let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
        let ty = crate::telemetry_schema::data_type("GPS_DATA");
        let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
        let sink = delivered.clone();
        let receiver = Router::new(sedsnet::router::RouterConfig::new([
            sedsnet::router::EndpointHandler::new_packet_handler(endpoint, move |packet| {
                sink.lock().unwrap().push(packet.clone());
                Ok(())
            }),
        ]));
        let side = receiver.add_side_packed_small_packets("shared radio", |_| Ok(()), 24);
        let mut streams = Vec::new();
        for (index, name) in ["GS", "RF", "RRLS"].iter().enumerate() {
            let output = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
            let wire = output.clone();
            let sender = Router::new(sedsnet::router::RouterConfig::new([]).with_hostname(*name));
            sender.add_side_packed_small_packets(
                "radio",
                move |bytes| {
                    wire.lock().unwrap().push(bytes.to_vec());
                    Ok(())
                },
                24,
            );
            let payload = [index as f32, 2.0, 3.0]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            sender
                .tx(Packet::new(ty, &[endpoint], name, 123, Arc::<[u8]>::from(payload)).unwrap())
                .unwrap();
            let frames = output.lock().unwrap().clone();
            assert!(frames.len() > 1);
            streams.push(frames);
        }
        let mut serial = Vec::new();
        let count = streams.iter().map(Vec::len).max().unwrap();
        // Independent producers can interleave complete transport fragments.
        // Lose one fragment to CRC corruption, then replay the original frames.
        for replay in 0..2 {
            for index in 0..count {
                for (producer, frames) in streams.iter().enumerate() {
                    if let Some(frame) = frames.get(index) {
                        let mut framed = build_raw_uart_frame(frame).unwrap();
                        if replay == 0 && producer == 1 && index == 0 {
                            *framed.last_mut().unwrap() ^= 0x40;
                        }
                        serial.extend_from_slice(&framed);
                    }
                }
            }
        }
        let mut buffered = Vec::new();
        let mut wait = RawUartFrameWait::default();
        let mut corrupt = 0;
        for bytes in serial.chunks(7) {
            buffered.extend_from_slice(bytes);
            loop {
                match take_raw_uart_framed_payload_with_clock(
                    &mut buffered,
                    &mut wait,
                    Instant::now(),
                    Some(100),
                ) {
                    Ok(Some((RawUartFrameKind::Data, payload))) => {
                        queue_uart_router_payload(
                            &receiver,
                            side,
                            &payload,
                            &SerialProtocol::RawUart,
                            &mut |_| {},
                        )
                        .unwrap();
                        receiver.process_all_queues().unwrap();
                    }
                    Ok(Some(_)) => panic!("unexpected command frame"),
                    Ok(None) => break,
                    Err(_) => corrupt += 1,
                }
            }
        }
        assert_eq!(corrupt, 1);
        assert!(buffered.is_empty());
        let received = delivered.lock().unwrap();
        assert_eq!(
            received.len(),
            3,
            "each original producer packet must arrive once after replay"
        );
        for index in 0..3 {
            assert_eq!(
                received
                    .iter()
                    .filter(|packet| packet.payload()[..4] == (index as f32).to_le_bytes())
                    .count(),
                1
            );
        }
    }

    #[test]
    fn raw_uart_maximum_frame_survives_a_read_straddling_the_next_frame() {
        let payload = vec![0x33; STREAM_PACKET_MAX_SIZE];
        let next = vec![9, 8, 7];
        let mut stream = build_raw_uart_frame(&payload).unwrap();
        stream.extend_from_slice(&build_raw_uart_frame(&next).unwrap());
        let mut buffered = Vec::new();
        let mut received = Vec::new();
        // Match the real reader: a 512-byte read can finish one frame and
        // include the start of another. A legal payload plus its UART header
        // must never be clipped by a payload-sized buffer ceiling.
        for bytes in stream.chunks(UART_READ_CHUNK_BYTES) {
            buffered.extend_from_slice(bytes);
            while let Some((kind, body)) = take_raw_uart_framed_payload(&mut buffered).unwrap() {
                assert!(matches!(kind, RawUartFrameKind::Data));
                received.push(body);
            }
        }
        assert_eq!(received.len(), 2);
        assert_eq!(received[0], payload);
        assert_eq!(received[1], next);
        assert!(buffered.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn raw_uart_recovers_a_following_frame_after_a_damaged_length_stalls() {
        let (_peer, port) = serialport::TTYPort::pair().unwrap();
        let mut uart = UartComms {
            #[cfg(target_os = "linux")]
            inner: port,
            #[cfg(not(target_os = "linux"))]
            inner: Box::new(port),
            side_id: None,
            rx_buf: vec![0xa5, 0x5a, 0xff, 0x0f],
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: SerialProtocol::RawUart,
            recovery: None,
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 115200,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        };
        let good = vec![9, 8, 7];
        uart.rx_buf
            .extend_from_slice(&build_raw_uart_frame(&good).unwrap());
        assert!(uart.try_take_raw_uart_packet().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(2_100));
        assert_eq!(uart.try_take_raw_uart_packet().unwrap(), Some(good));
        assert!(uart.rx_buf.is_empty());
    }

    #[test]
    fn raw_uart_partial_expiry_preserves_valid_splits_and_uses_virtual_time() {
        let wall = Instant::now();
        let mut wait = RawUartFrameWait::default();
        let mut bytes = vec![0xa5, 0x5a, 0xff, 0x0f];
        let good = build_raw_uart_frame(&[9, 8, 7]).unwrap();
        bytes.extend_from_slice(&good);
        assert!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, Some(100))
                .unwrap()
                .is_none()
        );
        // A slow simulator may spend many wall seconds on one virtual second.
        assert!(
            take_raw_uart_framed_payload_with_clock(
                &mut bytes,
                &mut wait,
                wall + Duration::from_secs(60),
                Some(2099)
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, Some(2100))
                .unwrap(),
            Some((RawUartFrameKind::Data, vec![9, 8, 7]))
        );
        assert!(bytes.is_empty());
        // A valid payload can contain frame-looking bytes. Do not resync into it.
        let payload = [1, 2, 0xa5, 0x5a, 1, 0, 9, 3];
        let whole = build_raw_uart_frame(&payload).unwrap();
        bytes.extend_from_slice(&whole[..whole.len() - 1]);
        assert!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, wall, None)
                .unwrap()
                .is_none()
        );
        bytes.push(*whole.last().unwrap());
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(
                &mut bytes,
                &mut wait,
                wall + Duration::from_millis(1999),
                None
            )
            .unwrap(),
            Some((RawUartFrameKind::Data, payload.to_vec()))
        );
        assert!(wait.started.is_none());
    }

    #[test]
    fn raw_uart_invalid_headers_do_not_delay_a_buffered_valid_frame() {
        let mut bytes = vec![0xa5, 0x5a, 0, 0, 0xa5, 0x5a, 0xff, 0xff];
        bytes.extend_from_slice(&build_raw_uart_frame(&[42]).unwrap());
        let mut wait = RawUartFrameWait::default();
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, Instant::now(), None)
                .unwrap(),
            Some((RawUartFrameKind::Data, vec![42]))
        );
        assert!(bytes.is_empty());
        assert!(RawUartFrameWait::for_baud(1200).timeout > Duration::from_secs(34));
    }

    #[test]
    fn raw_uart_corrupt_frame_cannot_swallow_a_valid_following_frame() {
        // Captured failure shape: a 192-byte SDT frame loses 30 bytes, then
        // its claimed length absorbs the next frame's sync and payload.
        let mut damaged = vec![0x61, b'D', b'T', 3];
        damaged.resize(162, 0x31);
        // The following data frame must itself be a valid SDK packet. The
        // historical arbitrary 0..92 fixture had no CRC and only happened to
        // pass the old SDT-only integrity check.
        let packet = Packet::new(
            crate::telemetry_schema::data_type("BOARD_HEALTH"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            99,
            Arc::from((0u8..96).collect::<Vec<_>>()),
        )
        .unwrap();
        let good = serialize::pack_packet(&packet).to_vec();
        assert_eq!(serialize::unpack_packet(&good).unwrap().payload().len(), 96);
        let mut bytes = vec![0xa5, 0x5a, 192, 0];
        bytes.extend_from_slice(&damaged);
        bytes.extend_from_slice(&build_raw_uart_frame(&good).unwrap());
        assert!(take_raw_uart_framed_payload(&mut bytes).is_err());
        assert_eq!(
            take_raw_uart_framed_payload(&mut bytes).unwrap(),
            Some((RawUartFrameKind::Data, good))
        );
        assert!(bytes.is_empty());
    }

    fn crc_recovery_valid_body(payload: &[u8]) -> Vec<u8> {
        let mut body = b"\x61".to_vec();
        body.extend_from_slice(payload);
        body.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        body
    }

    fn crc_recovery_damaged_frame() -> Vec<u8> {
        let mut body = vec![0_u8; 64];
        body[0] = 0x61;
        // Plausible 4096-byte header inside the CRC-rejected payload.
        body[16..20].copy_from_slice(&[0xa5, 0x5a, 0, 16]);
        build_raw_uart_frame(&body).unwrap()
    }

    #[test]
    fn raw_uart_crc_recovery_skips_false_partial_inside_failed_span() {
        let mut bytes = crc_recovery_damaged_frame();
        let body = crc_recovery_valid_body(b"healthy");
        bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
        let now = Instant::now();
        let mut wait = RawUartFrameWait::default();
        assert!(take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err());
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap(),
            Some((RawUartFrameKind::Data, body))
        );
        assert_eq!(wait.failed_prefix, 0);
        assert!(bytes.is_empty());
    }

    #[test]
    fn raw_uart_crc_recovery_preserves_every_following_frame_split() {
        let body = crc_recovery_valid_body(b"healthy split data");
        let good = build_raw_uart_frame(&body).unwrap();
        for split in 0..=good.len() {
            let mut bytes = crc_recovery_damaged_frame();
            bytes.extend_from_slice(&good[..split]);
            let now = Instant::now();
            let mut wait = RawUartFrameWait::default();
            assert!(
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err()
            );
            let before =
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap();
            if split < good.len() {
                assert!(before.is_none(), "split={split}");
                bytes.extend_from_slice(&good[split..]);
                assert_eq!(
                    take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None)
                        .unwrap(),
                    Some((RawUartFrameKind::Data, body.clone())),
                    "split={split}"
                );
            } else {
                assert_eq!(before, Some((RawUartFrameKind::Data, body.clone())));
            }
            assert!(bytes.is_empty(), "split={split}");
            assert_eq!(wait.failed_prefix, 0);
        }
    }

    #[test]
    fn raw_uart_crc_recovery_counts_consecutive_damaged_frames() {
        let mut bytes = crc_recovery_damaged_frame();
        bytes.extend_from_slice(&crc_recovery_damaged_frame());
        let body = crc_recovery_valid_body(b"after two errors");
        bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
        let mut wait = RawUartFrameWait::default();
        let now = Instant::now();
        for _ in 0..2 {
            assert!(
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, Some(100))
                    .is_err()
            );
        }
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, Some(100)).unwrap(),
            Some((RawUartFrameKind::Data, body))
        );
        assert!(bytes.is_empty());
        assert_eq!(wait.failed_prefix, 0);
    }

    #[test]
    fn raw_uart_recovery_resets_before_a_new_partial_payload_with_nested_valid_frame() {
        let inner = build_raw_uart_frame(&crc_recovery_valid_body(b"nested")).unwrap();
        let mut payload = b"outer-start".to_vec();
        payload.extend_from_slice(&inner);
        payload.extend_from_slice(&[42; 32]);
        let body = crc_recovery_valid_body(&payload);
        let outer = build_raw_uart_frame(&body).unwrap();
        let split = outer.len() - 7;
        for recover_first in [false, true] {
            let mut wait = RawUartFrameWait::default();
            let now = Instant::now();
            let mut bytes = if recover_first {
                crc_recovery_damaged_frame()
            } else {
                Vec::new()
            };
            bytes.extend_from_slice(&outer[..split]);
            if recover_first {
                assert!(
                    take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None)
                        .is_err()
                );
            }
            assert!(
                take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                wait.failed_prefix, 0,
                "new trusted boundary must end lookahead"
            );
            assert!(
                take_raw_uart_framed_payload_with_clock(
                    &mut bytes,
                    &mut wait,
                    now + Duration::from_millis(1_999),
                    None
                )
                .unwrap()
                .is_none()
            );
            bytes.extend_from_slice(&outer[split..]);
            assert_eq!(
                take_raw_uart_framed_payload_with_clock(
                    &mut bytes,
                    &mut wait,
                    now + Duration::from_millis(1_999),
                    None
                )
                .unwrap(),
                Some((RawUartFrameKind::Data, body.clone()))
            );
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn raw_uart_crc_recovery_keeps_normal_command_at_new_boundary() {
        let mut bytes = crc_recovery_damaged_frame();
        let command = [0x52, 0x53, 1, 1, 2, 3, 0];
        bytes.extend_from_slice(&build_raw_uart_command_frame(&command).unwrap());
        let mut wait = RawUartFrameWait::default();
        let now = Instant::now();
        assert!(take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).is_err());
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, now, None).unwrap(),
            Some((RawUartFrameKind::Command, command.to_vec()))
        );
        assert_eq!(wait.failed_prefix, 0);
    }

    #[test]
    fn raw_uart_crc_recovery_does_not_invent_crc_for_legacy_data() {
        let mut body = b"legacy data".to_vec();
        body.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        let bytes = build_raw_uart_frame(&body).unwrap();
        assert_eq!(raw_uart_recovery_anchor(&bytes, bytes.len()), None);
        // Outside rejected bytes, legacy framing retains its original semantics.
        assert_eq!(raw_uart_recovery_anchor(&bytes, 0), Some(0));
        let mut ordinary = bytes;
        assert_eq!(
            take_raw_uart_framed_payload(&mut ordinary).unwrap(),
            Some((RawUartFrameKind::Data, body))
        );
    }

    #[test]
    fn raw_uart_crc_recovery_caps_oversized_input_before_scanning() {
        let mut wait = RawUartFrameWait {
            failed_prefix: STREAM_PACKET_MAX_SIZE,
            ..RawUartFrameWait::default()
        };
        let body = crc_recovery_valid_body(b"bounded");
        let mut bytes = vec![0_u8; RAW_UART_MAX_FRAME_BYTES * 2];
        bytes.extend_from_slice(&build_raw_uart_frame(&body).unwrap());
        assert_eq!(
            take_raw_uart_framed_payload_with_clock(&mut bytes, &mut wait, Instant::now(), None)
                .unwrap(),
            Some((RawUartFrameKind::Data, body))
        );
        assert!(bytes.is_empty());
        assert_eq!(wait.failed_prefix, 0);
    }

    #[test]
    fn raw_uart_crc_recovery_bounds_lookahead_hash_work() {
        let mut bytes = vec![0_u8; RAW_UART_MAX_FRAME_BYTES];
        // Overlapping large candidate frames must not multiply CRC work by
        // their count. The last candidate is valid but beyond this pass's
        // hash budget, so ordinary timeout recovery remains the fallback.
        let payload_len = 2_048;
        let last = 80;
        for offset in (0..=last).step_by(8) {
            bytes[offset..offset + 4].copy_from_slice(&[0xa5, 0x5a, 0, 8]);
            bytes[offset + 4] = 0x61;
        }
        let body_start = last + RAW_UART_FRAME_HEADER_SIZE;
        let crc_at = body_start + payload_len - 4;
        let crc = crc32fast::hash(&bytes[body_start..crc_at]);
        bytes[crc_at..crc_at + 4].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(
            crc32fast::hash(&bytes[body_start..crc_at]),
            u32::from_le_bytes(bytes[crc_at..crc_at + 4].try_into().unwrap())
        );
        assert_eq!(
            raw_uart_recovery_anchor(&bytes[last..], STREAM_PACKET_MAX_SIZE),
            Some(0)
        );
        assert_eq!(
            raw_uart_recovery_anchor(&bytes, STREAM_PACKET_MAX_SIZE),
            None
        );
    }

    #[test]
    fn raw_uart_frame_roundtrip() {
        let payload = vec![1, 2, 3, 4, 5];
        let mut framed = build_raw_uart_frame(&payload).unwrap();
        let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
        assert_eq!(decoded, (RawUartFrameKind::Data, payload));
        assert!(framed.is_empty());
    }

    #[test]
    fn flight_command_packets_use_raw_uart_data_frame() {
        let pkt = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            123,
            Arc::from([0x0a_u8]),
        )
        .unwrap();
        let wire = serialize::pack_packet(&pkt);

        let mut framed = build_raw_uart_frame(&wire).unwrap();
        let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
        assert_eq!(decoded, (RawUartFrameKind::Data, wire.to_vec()));
    }

    #[test]
    fn raw_uart_frame_resyncs_after_garbage() {
        let payload = vec![9, 8, 7];
        let mut framed = vec![0x00, 0x11, 0x22];
        framed.extend_from_slice(&build_raw_uart_frame(&payload).unwrap());
        let decoded = take_raw_uart_framed_payload(&mut framed).unwrap().unwrap();
        assert_eq!(decoded, (RawUartFrameKind::Data, payload));
        assert!(framed.is_empty());
    }

    #[test]
    fn raw_uart_command_frame_waits_for_split_rfboard_grant() {
        let payload = [0x52, 0x53, 1, 1, 7, 5, 0, 100, 0];
        let framed = build_raw_uart_command_frame(&payload).unwrap();
        let mut partial = framed[..2].to_vec();

        assert!(
            take_raw_uart_framed_payload(&mut partial)
                .unwrap()
                .is_none()
        );
        assert_eq!(partial, framed[..2]);

        partial.extend_from_slice(&framed[2..]);
        let decoded = take_raw_uart_framed_payload(&mut partial).unwrap().unwrap();
        assert_eq!(decoded, (RawUartFrameKind::Command, payload.to_vec()));
        assert!(partial.is_empty());
    }

    #[test]
    fn raw_uart_parser_accepts_reversed_data_and_command_sync() {
        let data_payload = vec![1, 2, 3];
        let command_payload = vec![0x52, 0x53, 1, 1, 9, 5, 0, 100, 0];
        let mut data = build_raw_uart_frame(&data_payload).unwrap();
        data.swap(0, 1);
        let mut command = build_raw_uart_command_frame(&command_payload).unwrap();
        command.swap(0, 1);

        let decoded_data = take_raw_uart_framed_payload(&mut data).unwrap().unwrap();
        let decoded_command = take_raw_uart_framed_payload(&mut command).unwrap().unwrap();

        assert_eq!(decoded_data, (RawUartFrameKind::Data, data_payload));
        assert_eq!(
            decoded_command,
            (RawUartFrameKind::Command, command_payload)
        );
    }

    /// RF writes a turn's frames as one burst and the station often reads
    /// it at once. Each data frame is stamped at its own last byte: the read
    /// instant minus the bytes that came in after it.
    #[test]
    fn a_burst_read_at_once_stamps_each_frame_at_its_own_end() {
        // Opaque bodies (0x64/0x65 are reserved first bytes, never a
        // SEDSnet frame) keep the plain length-framing contract.
        let first = vec![0x64u8; 40];
        let second = vec![0x65u8; 100];
        let mut rx_buf = build_raw_uart_frame(&first).unwrap();
        let second_wire = build_raw_uart_frame(&second).unwrap();
        rx_buf.extend_from_slice(&second_wire);
        let mut data_frames = VecDeque::new();
        let mut trailing = VecDeque::new();
        drain_raw_uart_buffered_frames(
            &mut rx_buf,
            &mut RawUartFrameWait::default(),
            &mut data_frames,
            &mut trailing,
            &mut VecDeque::new(),
            &SerialProtocol::RawUart,
        )
        .unwrap();
        assert_eq!(data_frames, VecDeque::from([first, second]));
        assert_eq!(trailing, VecDeque::from([second_wire.len(), 0]));
        let read_ns = 5_000_000_000u64;
        // 115200 baud: 86.8 us per byte.
        assert_eq!(frame_rx_ns(read_ns, 0, 115_200), read_ns);
        assert_eq!(
            frame_rx_ns(read_ns, second_wire.len(), 115_200),
            read_ns - second_wire.len() as u64 * 10_000_000_000 / 115_200
        );
    }

    #[test]
    fn raw_uart_drain_processes_window_command_behind_data_frame() {
        let data_payload = vec![1, 2, 3];
        let command_payload = vec![0x52, 0x53, 1, 1, 9, 5, 0, 100, 0];
        let mut rx_buf = build_raw_uart_frame(&data_payload).unwrap();
        rx_buf.extend_from_slice(&build_raw_uart_command_frame(&command_payload).unwrap());
        let mut data_frames = VecDeque::new();
        let mut window_updates = VecDeque::new();

        let processed = drain_raw_uart_buffered_frames(
            &mut rx_buf,
            &mut RawUartFrameWait::default(),
            &mut data_frames,
            &mut VecDeque::new(),
            &mut window_updates,
            &SerialProtocol::RawUart,
        )
        .unwrap();

        assert!(processed);
        assert!(rx_buf.is_empty());
        assert_eq!(data_frames.pop_front(), Some(data_payload));
        let update = window_updates.pop_front().expect("missing window update");
        assert_eq!(update.kind, RadioWindowKind::UplinkOpen);
        assert_eq!(update.seq, 9);
        assert_eq!(update.credit, 5);
        assert_eq!(update.turnaround_ms, 100);
    }

    #[test]
    fn tap_non_groundstation_gps_skips_groundstation_addressed_fill_telemetry() {
        let pkt = Packet::new(
            crate::telemetry_schema::data_type("OX_TANK_PRESSURE"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("SD_CARD"),
            ],
            "GB",
            123,
            Arc::from(42.0f32.to_le_bytes().to_vec().into_boxed_slice()),
        )
        .unwrap();
        let wire = serialize::pack_packet(&pkt);
        let mut mirrored = None;
        tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
        assert!(mirrored.is_none());
    }

    #[test]
    fn tap_non_groundstation_gps_includes_non_groundstation_gps() {
        let pkt = Packet::from_f32_slice(
            crate::telemetry_schema::data_type("GPS_DATA"),
            &[1.0, 2.0, 3.0],
            &[crate::telemetry_schema::endpoint("SD_CARD")],
            123,
        )
        .unwrap();
        let wire = serialize::pack_packet(&pkt);
        let mut mirrored = None;
        tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
        assert_eq!(
            mirrored.unwrap().data_type(),
            crate::telemetry_schema::data_type("GPS_DATA")
        );
    }

    #[test]
    fn tap_non_groundstation_gps_skips_router_local_control_packets() {
        let pkt = Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("HEART_BEAT"),
            ],
            "GB",
            123,
            Arc::from([].as_slice()),
        )
        .unwrap();
        let wire = serialize::pack_packet(&pkt);
        let mut mirrored = None;
        tap_non_groundstation_gps_payload(&wire, &mut |pkt| mirrored = Some(pkt.clone()));
        assert!(mirrored.is_none());
    }
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CanFrame {
    can_id: u32,
    can_dlc: u8,
    __pad: u8,
    __res0: u8,
    __res1: u8,
    data: [u8; 8],
}

#[cfg(target_os = "linux")]
const fn ioc_write<T>(kind: u8, nr: u8) -> libc::c_ulong {
    ((IOC_WRITE << IOC_DIRSHIFT)
        | ((kind as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size_of::<T>() as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

#[cfg(target_os = "linux")]
const fn spi_ioc_message_request(count: usize) -> libc::c_ulong {
    ((IOC_WRITE << IOC_DIRSHIFT)
        | ((SPI_IOC_MAGIC as u32) << IOC_TYPESHIFT)
        | ((0u32) << IOC_NRSHIFT)
        | (((count * size_of::<SpiIocTransfer>()) as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}

#[cfg(target_os = "linux")]
fn spi_ioctl_write<T>(fd: RawFd, request: libc::c_ulong, value: &T) -> std::io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, request as _, value) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_can_socket(ifname: &str) -> anyhow::Result<RawFd> {
    let fd = unsafe { libc::socket(PF_CAN_VALUE, libc::SOCK_RAW, CAN_RAW_PROTOCOL) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("socket(PF_CAN) failed");
    }

    let timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 200_000,
    };
    let timeout_rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &timeout as *const _ as *const _,
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if timeout_rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context("setsockopt(SO_RCVTIMEO) failed");
    }

    let ifname_c = CString::new(ifname).context("CAN interface contains NUL byte")?;
    let ifindex = unsafe { libc::if_nametoindex(ifname_c.as_ptr()) };
    if ifindex == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context(format!("unknown CAN interface {ifname}"));
    }

    let addr = SockAddrCan {
        can_family: AF_CAN_VALUE,
        can_ifindex: ifindex as libc::c_int,
        addr: [0u8; 8],
    };
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            size_of::<SockAddrCan>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context(format!("bind CAN interface {ifname} failed"));
    }

    Ok(fd)
}

#[cfg(target_os = "linux")]
fn can_read_frame(fd: RawFd) -> std::io::Result<Option<CanFrame>> {
    let mut frame = CanFrame::default();
    let rc = unsafe {
        libc::read(
            fd,
            &mut frame as *mut _ as *mut libc::c_void,
            size_of::<CanFrame>(),
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return match err.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Ok(None),
            _ => Err(err),
        };
    }
    if rc == 0 {
        return Ok(None);
    }
    if rc as usize != size_of::<CanFrame>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "short CAN frame read",
        ));
    }
    Ok(Some(frame))
}

#[cfg(target_os = "linux")]
fn can_write_frame(fd: RawFd, frame: &CanFrame) -> std::io::Result<()> {
    let rc = unsafe {
        libc::write(
            fd,
            frame as *const _ as *const libc::c_void,
            size_of::<CanFrame>(),
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if rc as usize != size_of::<CanFrame>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "short CAN frame write",
        ));
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod i2c_v2_transaction_tests {
    use super::*;
    fn mock_bus(socket: UnixStream) -> I2cComms {
        I2cComms {
            rx_budget_exhausted: false,
            protocol_version: 2,
            v2_ready: false,
            inner: None,
            simulated: Some(socket),
            side_id: None,
            addr: 0x55,
            chunk_delay: Duration::ZERO,
            initial_wait: Duration::ZERO,
            tx_transfer_id: 1,
            rx_assembly: None,
        }
    }
    #[test]
    fn complete_packets_cross_variable_transactions_without_padding_or_batching() {
        for len in [1, 35, 128, 1024, i2c_packet::MAX_PAYLOAD] {
            let (client, mut peer) = UnixStream::pair().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let fixture = vec![0xA5; len];
            let expected = fixture.clone();
            let server = std::thread::spawn(move || {
                let mut mailbox = i2c_packet::Mailbox::new();
                mailbox.stage(i2c_packet::DATA, &expected).unwrap();
                let mut data_writes = 0;
                let mut body_reads = 0;
                let mut read_lengths = Vec::new();
                loop {
                    let mut op = [0; 1];
                    if peer.read_exact(&mut op).is_err() {
                        break;
                    }
                    let mut length = [0; 2];
                    peer.read_exact(&mut length).unwrap();
                    let n = u16::from_le_bytes(length) as usize;
                    match op[0] {
                        b'w' => {
                            let mut bytes = vec![0; n];
                            peer.read_exact(&mut bytes).unwrap();
                            if bytes != i2c_packet::SELECT {
                                assert_eq!(
                                    i2c_packet::packet(&bytes).unwrap(),
                                    (i2c_packet::DATA, &expected[..])
                                );
                                data_writes += 1;
                            }
                            peer.write_all(&[0]).unwrap();
                        }
                        b'r' => {
                            read_lengths.push(n);
                            let mut bytes = mailbox.header().to_vec();
                            if n > 4 {
                                bytes.extend_from_slice(mailbox.payload());
                                body_reads += 1;
                            }
                            assert_eq!(bytes.len(), n);
                            peer.write_all(&bytes).unwrap();
                            if n > 4 {
                                mailbox.complete_body(true);
                            }
                        }
                        _ => panic!("unexpected operation"),
                    }
                }
                assert_eq!(data_writes, 1);
                assert_eq!(body_reads, 1);
                assert_eq!(read_lengths, vec![4, 4, 4 + len, 4]);
            });
            let mut bus = mock_bus(client);
            bus.write_v2(&fixture).unwrap();
            assert_eq!(bus.read_v2().unwrap(), Some(fixture));
            assert_eq!(bus.read_v2().unwrap(), None);
            drop(bus);
            server.join().unwrap();
        }
    }
    #[test]
    fn legacy_peer_is_rejected_before_sending_data() {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut select = [0; 7];
            peer.read_exact(&mut select).unwrap();
            assert_eq!(&select, &[b'w', 4, 0, 0xD2, 0, 0, 0]);
            peer.write_all(&[0]).unwrap();
            let mut read = [0; 3];
            peer.read_exact(&mut read).unwrap();
            peer.write_all(&[0x49, 0x32, 1, 1]).unwrap();
        });
        let mut bus = mock_bus(client);
        assert!(
            bus.write_v2(b"must not send")
                .unwrap_err()
                .to_string()
                .contains("firmware required")
        );
        assert!(!bus.v2_ready);
        server.join().unwrap();
    }
}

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
mod radio_test_filter_tests {
    //! The radio test mode's transmit filter at the raw-UART boundary.
    use super::*;
    use crate::radio_reject_test::{FILTER_RELAY, FILTER_SILENT, egress_rejected};

    fn frames() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        // A direct AV-bay data frame (RR kind 5) and the primary's HEALTH (kind 0).
        let direct =
            build_raw_uart_command_frame(&crate::rrls::rr_frame_for_test(5, b"sdk")).unwrap();
        let health =
            build_raw_uart_command_frame(&crate::rrls::rr_frame_for_test(0, &[0; 9])).unwrap();
        let mut both = direct.clone();
        both.extend_from_slice(&health);
        (direct, health, both)
    }

    #[test]
    fn force_relay_keeps_the_rrls_frame_of_a_write_and_drops_the_av_bay_one() {
        let (direct, health, both) = frames();
        let kept = radio_test_wire_with(&both, |p| !egress_rejected(FILTER_RELAY, p));
        assert_eq!(kept.as_deref(), Some(&health[..]));
        assert_eq!(
            radio_test_wire_with(&health, |p| !egress_rejected(FILTER_RELAY, p)),
            None,
            "nothing rejected"
        );
        assert_eq!(
            radio_test_wire_with(&direct, |p| !egress_rejected(FILTER_RELAY, p)).as_deref(),
            Some(&[][..])
        );
        let silent = radio_test_wire_with(&both, |p| !egress_rejected(FILTER_SILENT, p));
        assert_eq!(silent.as_deref(), Some(&[][..]));
        // A truncated or foreign tail is dropped, never written half-framed.
        let mut junk = health.clone();
        junk.extend_from_slice(&[0xA5, 0x5A, 200, 0, 1]);
        assert_eq!(
            radio_test_wire_with(&junk, |_| true).as_deref(),
            Some(&health[..])
        );
    }

    #[test]
    fn a_rejected_frame_counts_as_written_and_never_reaches_the_uart() {
        let (_, health, both) = frames();
        let mut written = Vec::new();
        let mut accepted = 0;
        write_radio_kept(Some(health.clone()), &both, &mut accepted, |wire, n| {
            written.extend_from_slice(wire);
            *n = wire.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(written, health);
        assert_eq!(
            accepted,
            both.len(),
            "the dropped frame was sent, as far as pacing knows"
        );
        // Everything rejected: no write at all.
        let mut accepted = 0;
        write_radio_kept(Some(Vec::new()), &both, &mut accepted, |_, _| {
            panic!("nothing to write")
        })
        .unwrap();
        assert_eq!(accepted, both.len());
        // No test: the write is untouched.
        let mut accepted = 0;
        write_radio_kept(None, &both, &mut accepted, |wire, n| {
            *n = wire.len() - 1;
            Err(std::io::ErrorKind::WouldBlock.into())
        })
        .unwrap_err();
        assert_eq!(accepted, both.len() - 1);
        // Off, or not the recovery radio: nothing is filtered.
        assert_eq!(radio_test_wire(true, &both), None);
        assert_eq!(radio_test_wire(false, &both), None);
    }
}
