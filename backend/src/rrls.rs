//! Single recovery relay over the RFD asynchronous mesh. Wi-Fi is local only.
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

#[cfg(test)]
use crate::comms::virtual_uart as receipt_test_wire;

#[path = "rrls/continuous_clock.rs"]
mod continuous_clock;
#[path = "rrls/settings_framing.rs"]
mod settings_framing;

pub(crate) mod budget_negotiation;
const BUDGET_CONTROL: u8 = 13;
const RF_PROFILE_CONTROL: u8 = 14;

const LOSS_MS: u64 = 3_000;
/// Direct AV-bay frames must arrive with no gap longer than `DIRECT_GAP_MS`
/// for this long before the primary leaves relay mode.
const RESTORE_MS: u64 = 5_000;
/// Longest gap between direct frames that still counts as a continuous direct
/// path while restoring. One-Hz reports qualify; sparse discovery bursts from a
/// relay board that keeps restarting its router (about every 2-3 s) do not.
const DIRECT_GAP_MS: u64 = 1_500;
/// Minimum time in relay mode before the direct path may be restored, and in
/// direct mode (after a restore) before relay may be requested again. Together
/// with `RESTORE_MS` this bounds a marginal link to one change per 10 s.
const RELAY_MIN_DWELL_MS: u64 = 10_000;
const DIRECT_MIN_DWELL_MS: u64 = 10_000;
/// RRLS only: how recently it must have heard the AV bay itself before it
/// offers or performs uplink relaying. A relay that cannot hear the AV bay
/// only duplicates the primary's uplink on the air.
const RRLS_AV_BAY_FRESH_MS: u64 = 5_000;
const LEASE_MS: u64 = 2_000;
/// RRLS side of the relay lease. A relaying RRLS hears the primary's HEALTH
/// through hidden-node collisions with the AV bay: in the faithful sim 14 of
/// 16 HEALTH gaps were 2-4 s. Only accepted HEALTH renews it, and HEALTH with
/// direct=true still ends the relay at once.
const RRLS_RELAY_LEASE_MS: u64 = 4_000;
/// While relaying, the primary repeats each HEALTH (same session and
/// sequence) this long after the original, so one collision does not cost a
/// whole period. Receivers drop the repeat when they heard the original.
const HEALTH_REPEAT_MS: u64 = 250;
/// How long a paired RRLS keeps its control link to the primary without a
/// fresh HEALTH (command_proxy_transport).
const PROXY_LEASE_MS: u64 = 6_000;
/// RRLS standalone takeover: with the primary unheard this long while the AV
/// bay is heard, the RRLS owns the AV bay (its own router transmits). It hands
/// back once the primary's HEALTH has been continuous for RESTORE_MS, so a
/// primary at the edge of range does not flap authority.
const TAKEOVER_MS: u64 = PROXY_LEASE_MS;
/// An RRLS that has not heard the primary at all since it booted waits this
/// long instead. Both stations usually power up together and the primary's
/// first HEALTH can take 8-14 s to reach the RRLS (its own boot, the modem
/// check, collisions); taking over at 6 s made the RRLS command the AV bay as
/// the station, network variables included, before the primary was up
/// (fullnet rrls_takeover, GS->RRLS unheard for the first 14 s).
const BOOT_TAKEOVER_MS: u64 = 30_000;
/// HEALTH byte 8: bit 0 the primary's direct AV-bay link, bit 1 a fresh
/// discovery route from the primary to RF/FC/PB (what its Abort is sent on).
const HEALTH_DIRECT: u8 = 1;
const HEALTH_AV_BAY_ROUTED: u8 = 2;
/// A heard primary that reports no AV-bay route gets authority back after
/// this long (the discovery route lifetime) only if this RRLS has none
/// either; while the RRLS reaches the AV bay it keeps command.
const HANDBACK_ROUTE_WAIT_MS: u64 = 30_000;
/// Upper bound on the primary's HEALTH period (500 ms plus loop latency),
/// used to extrapolate its sequence without ever running ahead of it.
const PROXY_HEALTH_PERIOD_BOUND_MS: u64 = 650;
const MAX_FRAMES: usize = 64;
const MAX_BYTES: usize = 65_536;
const MAX_PAYLOAD: usize = 4_080;
const HEALTH: u8 = 0;
const DOWN_DATA: u8 = 1;
const UP_DATA: u8 = 2;
const DOWN_COMMAND: u8 = 3;
const UP_COMMAND: u8 = 4;
const AV_BAY_DATA: u8 = 5;
const AV_BAY_COMMAND: u8 = 6;
const READY: u8 = 7;
const POSITION: u8 = 8;
const VOICE: u8 = 9;
/// A voice packet carries 320 ms of speech; one waiting longer than this is stale.
pub(crate) const VOICE_EXPIRY_MS: u64 = 400;
/// At most this many voice packets wait for the radio.
const VOICE_QUEUE: usize = 2;
const SETTINGS: u8 = 10;
// Host application control; kind12 remains reserved for legacy framing. Budget negotiation uses13.
const HOST_CONTROL: u8 = 11;
/// The primary's station state (T clock, station mode, flight state, mission
/// phase, underglow/buzzer view) for the RRLS's display; see station_state.rs.
/// Kinds 12-15 are taken (legacy framing, budget, RF profile, settings framing).
const STATION_STATE: u8 = 16;
/// Below Abort and control (254) and HEALTH/READY (255): it never delays them.
const STATION_STATE_PRIORITY: u8 = 250;
const MAX_SETTINGS_INBOX: usize = 4;
const SETTINGS_PEER_AGE_MS: u64 = 15_000;
/// Covers the RRLS's 2 s pairing resend with margin.
const PAIRING_PEER_AGE_MS: u64 = 5_000;
#[derive(Clone, Copy)]
struct FrameClass {
    priority: u8,
    recovery_control: bool,
}
struct TemplateClass {
    id: u32,
    uplink: bool,
    class: FrameClass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Primary,
    Rrls,
}

pub fn is_rrls() -> bool {
    std::env::var("GS_RRLS_ROLE").ok().as_deref() == Some("rrls")
}

/// The primary has asked an RRLS to relay: its direct AV-bay path is lost.
static PRIMARY_RELAYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RRLS_TAKEOVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A Mesh's window flags mirrored for the router task. The station runs one
/// Mesh; tests run many at once, each on its own thread, so under test every
/// thread keeps its own mirror instead of racing on a process-wide one.
macro_rules! mesh_flag {
    ($(#[$doc:meta])* $name:ident, $get:ident, $set:ident) => {
        $(#[$doc])*
        #[cfg(not(test))]
        static $name: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        #[cfg(test)]
        thread_local! {
            static $name: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        fn $get() -> bool {
            #[cfg(not(test))]
            return $name.load(std::sync::atomic::Ordering::Acquire);
            #[cfg(test)]
            return $name.with(std::cell::Cell::get);
        }
        fn $set(value: bool) {
            #[cfg(not(test))]
            $name.store(value, std::sync::atomic::Ordering::Release);
            #[cfg(test)]
            $name.with(|flag| flag.set(value));
        }
    };
}

mod envelope;
mod mesh_budget;
mod mesh_ingress;
mod mesh_queue;
mod mesh_relay;
mod mesh_settings;
mod mesh_transmission;
pub(crate) use envelope::*;
pub(crate) use mesh_relay::*;
mesh_flag!(
    /// RRLS: an operator Abort opened the ABORT-only egress window.
    RRLS_ABORT_EGRESS,
    abort_egress_flag,
    set_abort_egress_flag
);
/// How long a listening RRLS may put ABORT frames on the air after its
/// operator pressed Abort (covers the SDK's reliable retries and the
/// station's Abort re-sends).
const ABORT_EGRESS_MS: u64 = 10_000;
/// RRLS: the router's radio side must be enabled for an operator Abort.
pub(crate) fn abort_egress_open() -> bool {
    abort_egress_flag()
}
/// After a hand-back the AV bay still addresses this RRLS for its route
/// lifetime. For this long the listening RRLS still acknowledges what it is
/// sent and puts its discovery leave on the air (nothing else), so the boards
/// stop addressing it at once and no frame stalls waiting for it.
const HANDBACK_GRACE_MS: u64 = 5_000;
mesh_flag!(
    RRLS_HANDBACK_GRACE,
    handback_grace_flag,
    set_handback_grace_flag
);
/// RRLS: the router's radio side must stay enabled for the hand-back grace.
pub(crate) fn handback_grace_open() -> bool {
    handback_grace_flag()
}
/// A local frame's type, whatever its rocket-side framing. On that side the
/// router sends side-transport full, compact and chunked frames as well as
/// canonical ones (fullnet C-fix3: the hand-back leave is a side-transport
/// frame, and a canonical-only check filtered it out).
fn is_ack_or_leave(ty: Option<sedsnet::config::DataType>) -> bool {
    matches!(
        ty,
        Some(sedsnet::config::DataType::ReliableAck | sedsnet::config::DataType::DiscoveryLeave)
    )
}
fn is_abort(ty: Option<sedsnet::config::DataType>) -> bool {
    ty == Some(crate::telemetry_schema::data_type("ABORT"))
}
/// RRLS: it owns the AV bay because the primary is out of range.
static RRLS_HANDBACK_WAITING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// RRLS in takeover: the primary is heard again but has no route to the AV
/// bay yet, so this RRLS keeps command.
pub(crate) fn handback_waiting() -> bool {
    RRLS_HANDBACK_WAITING.load(std::sync::atomic::Ordering::Acquire)
}
pub(crate) fn takeover_active() -> bool {
    RRLS_TAKEOVER.load(std::sync::atomic::Ordering::Acquire)
}
#[cfg(test)]
pub(crate) fn set_takeover_for_test(active: bool) {
    RRLS_TAKEOVER.store(active, std::sync::atomic::Ordering::Release);
}
/// Whether this primary currently relies on an RRLS for the AV bay.
pub(crate) fn primary_relaying() -> bool {
    PRIMARY_RELAYING.load(std::sync::atomic::Ordering::Acquire)
}
#[cfg(test)]
pub(crate) fn set_primary_relaying_for_test(relaying: bool) {
    PRIMARY_RELAYING.store(relaying, std::sync::atomic::Ordering::Release);
}

pub type Shared = Arc<Mutex<Mesh>>;
static RADIO: OnceLock<(String, Shared)> = OnceLock::new();

fn role_for_link(
    link: &crate::comms_config::CommsLinkConfig,
    configured: Option<&str>,
) -> anyhow::Result<Option<Role>> {
    use crate::comms_config::{CommsLinkConfig as L, SerialProtocol};
    match configured {
        Some("off") => Ok(None),
        Some("primary") => Ok(Some(Role::Primary)),
        Some("rrls") => Ok(Some(Role::Rrls)),
        Some(_) => anyhow::bail!("GS_RRLS_ROLE must be off, primary, or rrls"),
        None => Ok(match link {
            L::Serial { serial }
            | L::CustomSerial { serial }
            | L::RaspberryPiGpioUart { serial }
                if serial.protocol == SerialProtocol::RawUart =>
            {
                Some(Role::Primary)
            }
            _ => None,
        }),
    }
}

pub fn configure(link: &crate::comms_config::CommsLinkConfig) -> anyhow::Result<()> {
    use crate::comms_config::{CommsLinkConfig as L, SerialProtocol};
    let configured = std::env::var("GS_RRLS_ROLE").ok();
    let Some(role) = role_for_link(link, configured.as_deref())? else {
        log::info!(
            "Radio recovery disabled: {}",
            if configured.as_deref() == Some("off") {
                "GS_RRLS_ROLE=off"
            } else {
                "AV-bay interface is not raw UART"
            }
        );
        return Ok(());
    };
    let serial = match link {
        L::Serial { serial } | L::CustomSerial { serial } | L::RaspberryPiGpioUart { serial } => {
            serial
        }
        _ => anyhow::bail!("RRLS requires the AV-bay raw UART radio interface"),
    };
    anyhow::ensure!(
        serial.protocol == SerialProtocol::RawUart,
        "RRLS requires raw_uart framing"
    );
    let mut random = [0; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
        .map_err(|_| anyhow::anyhow!("cannot generate recovery session identity"))?;
    let mut mesh = Mesh::new(role, u32::from_le_bytes(random));
    if crate::comms::rfd_profile::active().is_some_and(|p| {
        (p.is_embedded_default() || p.transport.usable_air_bps == 32_000)
            && p.transport.frame_overhead_bytes == 16
    }) && std::env::var_os("GS_RADIO_AIR_SHARE_PERCENT").is_none()
    {
        mesh.enable_settings_framing();
    }
    if let Some(expected) =
        crate::comms::rfd_profile::active().and_then(|p| p.recovery_budget_tuple())
    {
        mesh.enable_budget(expected);
    }
    mesh.voice_enabled = std::env::var("GS_RRLS_VOICE").ok().as_deref() == Some("1");
    RADIO
        .set((serial.port.clone(), Arc::new(Mutex::new(mesh))))
        .map_err(|_| anyhow::anyhow!("RRLS radio already configured"))?;
    log::info!(
        "Radio recovery role={role:?} port={} automatic={}",
        serial.port,
        configured.is_none()
    );
    Ok(())
}

/// Typed queued/active ownership only. A busy mesh is uncertainty, not proof
/// that an accepted controller owner has drained. No parsing/SDK lock here.
pub(crate) fn has_pending_recovery_control() -> bool {
    RADIO.get().is_some_and(|(_, mesh)| {
        mesh.try_lock()
            .map_or(true, |mesh| mesh.pending_recovery_control())
    })
}

pub fn attach(port: &str) -> Option<Shared> {
    RADIO
        .get()
        .filter(|(p, _)| p == port)
        .map(|(_, s)| s.clone())
}

#[derive(Serialize)]
pub struct Status {
    pub enabled: bool,
    pub role: Option<Role>,
    pub forwarding: bool,
    pub relay_requested: bool,
    pub direct_age_ms: Option<u64>,
    pub queued_frames: usize,
    pub dropped_frames: u64,
    /// All mesh transmissions, including presence, voice and settings.
    pub forwarded_frames: u64,
    /// Application envelopes actually transmitted by the recovery relay.
    pub relayed_frames: u64,
    /// Bytes in those RR envelopes; excludes the outer UART header.
    pub relay_envelope_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_framing: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_budget: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_decision: Option<RelayDecision>,
    /// RRLS only: why relay pacing is below the profile rate, for the operator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pacing_warning: Option<String>,
}
/// The RRLS relay paces for the modem copies it can prove. Without a modem
/// readback it assumes S5=10, which caps the relay far below the profile rate
/// (18% of 30 kbit/s); the relay then forwards only a fraction of what it
/// hears. Say so instead of relaying slowly in silence.
pub(crate) fn relay_pacing_warning(
    cap_percent: Option<u8>,
    proven_global_retries: Option<u16>,
) -> Option<String> {
    let cap = cap_percent?;
    Some(match proven_global_retries {
        None => format!(
            "Relay running at unproven-S5 pacing: no modem readback proves GLOBAL_RETRIES, so relaying is capped at {cap}% of the profile rate. Verify this station's modem."
        ),
        Some(s5) => format!(
            "Relay capped at {cap}% of the profile rate: the modem reads GLOBAL_RETRIES={s5}."
        ),
    })
}
fn current_relay_pacing_warning(role: Role) -> Option<String> {
    if role != Role::Rrls {
        return None;
    }
    let profile = crate::comms::rfd_profile::active()?;
    let cap = crate::comms::rfd_modem::link_share_cap_percent(
        profile.modem.air_bps,
        profile.transport.usable_air_bps,
        crate::comms::rfd_modem::pacing_global_retries(),
    );
    relay_pacing_warning(cap, crate::comms::rfd_modem::link_global_retries())
}
pub fn status() -> Status {
    if let Some((_, shared)) = RADIO.get() {
        let m = shared.lock().unwrap();
        let now = m.now();
        Status {
            enabled: true,
            role: Some(m.role),
            forwarding: m.active(now),
            relay_requested: m.fallback,
            direct_age_ms: m.last_direct.map(|v| now.saturating_sub(v)),
            queued_frames: m.queue.len() + usize::from(m.active_frame_count),
            dropped_frames: m.dropped,
            forwarded_frames: m.forwarded,
            relayed_frames: m.relayed_frames,
            relay_envelope_bytes: m.relay_envelope_bytes,
            settings_framing: m.settings_framing.as_ref().map(|state| state.diagnostics()),
            recovery_budget:m.budget_requested.then(||serde_json::json!({"requested_share_percent":m.negotiated_air_share(now),"effective_share_percent":m.recovery_air_share(now),"initialized":m.budget.is_some(),"effective_transport_compatible":!m.budget_transport_fault,"outbound_paused":m.budget_transport_fault,
                "fault_reason":if m.budget_transport_fault {Some("effective application/UART tuple differs from validated profile")}else{None},
                "tuple_scope":"application and UART configuration, not live modem AT readback",
                "expected_tuple":m.budget_profile.map(|p|serde_json::json!({"uart_baud":p.baud,"usable_air_bps":p.usable_bps,"rf_share_percent":p.rf_share,"frame_overhead_bytes":p.overhead,"packet_burst_ms":p.burst_ms,"packet_gap_ms":p.gap_ms,"flags":p.flags})),
                "actual_effective_tuple":m.budget_actual,"pending_queued_owner":m.queue.iter().any(|q|Mesh::budget_kind(&q.frame.bytes)),"inflight_owner":m.budget_inflight})),
            relay_decision: Some(m.relay_decision(now)),
            pacing_warning: current_relay_pacing_warning(m.role),
        }
    } else {
        Status {
            enabled: false,
            role: None,
            forwarding: false,
            relay_requested: false,
            direct_age_ms: None,
            queued_frames: 0,
            dropped_frames: 0,
            forwarded_frames: 0,
            relayed_frames: 0,
            relay_envelope_bytes: 0,
            settings_framing: None,
            recovery_budget: None,
            relay_decision: None,
            pacing_warning: None,
        }
    }
}

pub struct Outgoing {
    pub command: bool,
    pub bytes: Vec<u8>,
}
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsOrigin {
    None,
    Settings,
    Reply,
    FramingOffer,
    /// The lowest traffic on the link (recovery search sync): sent only when
    /// nothing else is queued or in flight and no voice was heard or sent
    /// within `BACKGROUND_VOICE_QUIET_MS`; the first frame evicted.
    Background,
}
/// Background frames wait this long after the last voice packet either way.
const BACKGROUND_VOICE_QUIET_MS: u64 = 2_000;

struct Queued {
    settings_origin: SettingsOrigin,
    frame: Outgoing,
    at: u64,
    priority: u8,
    flags: u8,
    sdt_kind: u8,
    sdt_template: u32,
}
impl Queued {
    const INDEPENDENT_DISCOVERY: u8 = 1;
    const BUDGET_EVER_RESERVED: u8 = 2;
    const RECOVERY_CONTROL: u8 = 4;
    fn recovery_control(&self) -> bool {
        self.flags & Self::RECOVERY_CONTROL != 0
    }
    fn independent_discovery(&self) -> bool {
        self.flags & Self::INDEPENDENT_DISCOVERY != 0
    }
    fn budget_ever_reserved(&self) -> bool {
        self.flags & Self::BUDGET_EVER_RESERVED != 0
    }
    fn set_independent_discovery(&mut self, value: bool) {
        if value {
            self.flags |= Self::INDEPENDENT_DISCOVERY;
        } else {
            self.flags &= !Self::INDEPENDENT_DISCOVERY;
        }
    }
    // Freeze protocol bytes on the first reservation, including zero-byte refusal.
    fn mark_budget_reserved(&mut self) {
        self.flags |= Self::BUDGET_EVER_RESERVED;
    }
    fn closes_packet_batch(&self) -> bool {
        if kind_of(&self.frame.bytes) == Some(HOST_CONTROL) {
            return true;
        }
        if kind_of(&self.frame.bytes) == Some(STATION_STATE) {
            return false;
        }
        !self.independent_discovery()
            && decode(&self.frame.bytes).is_some_and(|(_, body)| {
                crate::comms::closes_radio_packet_batch(self.priority, body)
            })
    }
    fn boundary_contract(&self) -> Option<(u64, bool)> {
        if kind_of(&self.frame.bytes) == Some(HOST_CONTROL) {
            let (_, body) = decode(&self.frame.bytes)?;
            return crate::command_proxy::wire_boundary(body).map(|id| (id, false));
        }
        if self.independent_discovery() || kind_of(&self.frame.bytes) == Some(STATION_STATE) {
            return None;
        }
        decode(&self.frame.bytes)
            .and_then(|(_, body)| crate::comms::radio_packet_boundary_contract(self.priority, body))
    }
}
/// One owned frame, still charged to the mesh until serial delivery finishes.
/// Keeping metadata with the frame permits retry without copying its payload.
pub(crate) struct Transmission {
    queued: Queued,
    follower: Option<Queued>,
    id: u64,
    physical: Option<Outgoing>,
    settings_action: Option<settings_framing::Action>,
}
impl Transmission {
    fn recovery_control(&self) -> bool {
        self.queued.recovery_control()
            || self.follower.as_ref().is_some_and(|q| q.recovery_control())
    }

    pub(crate) fn frame(&self) -> &Outgoing {
        self.physical.as_ref().unwrap_or(&self.queued.frame)
    }
    pub(crate) fn follower_frame(&self) -> Option<&Outgoing> {
        self.follower.as_ref().map(|queued| &queued.frame)
    }
    pub(crate) fn batch_contracts(&self) -> Option<[(u64, bool); 2]> {
        Some([
            Self::batch_contract(&self.queued)?,
            Self::batch_contract(self.follower.as_ref()?)?,
        ])
    }
    pub(crate) fn single_control_contract(&self) -> Option<(u64, bool)> {
        if self.settings_action.is_some() || self.follower.is_some() {
            return None;
        }
        Self::batch_contract(&self.queued)
    }
    fn batch_contract(queued: &Queued) -> Option<(u64, bool)> {
        if queued.priority < 254 || queued.independent_discovery() {
            return None;
        }
        if kind_of(&queued.frame.bytes) == Some(HOST_CONTROL) {
            return queued.boundary_contract();
        }
        let (_, body) = decode(&queued.frame.bytes)?;
        crate::comms::radio_batch_control_contract(queued.priority, body)
    }
    /// Ordinary-lane wire bytes eligible for funding only after full successful IO.
    /// Dependent SDT stays in its existing lane; independent discovery/control does not.
    pub(crate) fn ordinary_background_service_bytes(&self) -> usize {
        if Mesh::budget_kind(&self.frame().bytes) {
            return 0;
        }
        if self.queued.priority >= 254
            || matches!(
                self.queued.settings_origin,
                SettingsOrigin::FramingOffer | SettingsOrigin::Background
            )
            || (kind_of(&self.queued.frame.bytes) == Some(SETTINGS)
                && self.queued.settings_origin == SettingsOrigin::None)
            || (self.settings_action.is_none()
                && self.queued.settings_origin == SettingsOrigin::None
                && self.queued.closes_packet_batch())
        {
            return 0;
        }
        self.frame().bytes.len() + 4
    }
    /// One completed physical ordinary owner, not ordinary fairness funding.
    /// Protocol negotiation/HostControl is never a source of this permission.
    pub(crate) fn completed_ordinary_owner_bytes(&self) -> usize {
        if self.queued.priority >= 254
            || self.queued.independent_discovery()
            || self.queued.settings_origin == SettingsOrigin::FramingOffer
            || self.queued.closes_packet_batch()
        {
            return 0;
        }
        let kind = kind_of(&self.frame().bytes);
        // A timed-out negotiation still sends the original whole legacy owner.
        // Probe/fragment actions and their physical kind15 envelopes never fund it.
        if self.settings_action.is_some()
            && !(self.settings_action == Some(settings_framing::Action::Legacy)
                && kind == Some(SETTINGS)
                && matches!(
                    self.queued.settings_origin,
                    SettingsOrigin::Settings | SettingsOrigin::Reply
                ))
        {
            return 0;
        }
        if matches!(kind, Some(DOWN_DATA) | Some(UP_DATA) | Some(AV_BAY_DATA))
            || (kind == Some(SETTINGS)
                && matches!(
                    self.queued.settings_origin,
                    SettingsOrigin::Settings | SettingsOrigin::Reply
                ))
        {
            self.frame().bytes.len() + 4
        } else {
            0
        }
    }
    pub(crate) fn successful_ordinary_service_bytes(&self) -> usize {
        if self.queued.priority < 254
            && !self.queued.closes_packet_batch()
            && !self.queued.independent_discovery()
            && matches!(
                kind_of(&self.queued.frame.bytes),
                Some(DOWN_DATA) | Some(AV_BAY_DATA)
            )
        {
            self.queued.frame.bytes.len() + 4
        } else {
            0
        }
    }
    pub(crate) fn closes_packet_batch(&self) -> bool {
        self.settings_action.is_none() && self.queued.closes_packet_batch()
    }
    pub(crate) fn boundary_contract(&self) -> Option<(u64, bool)> {
        if self.settings_action.is_some() {
            return None;
        }
        self.queued.boundary_contract()
    }
    #[cfg(test)]
    pub(crate) fn is_receipt(&self) -> bool {
        self.queued
            .boundary_contract()
            .is_some_and(|(_, receipt)| receipt)
    }
}

pub struct Mesh {
    pub role: Role,
    /// Classifies the local router's rocket-side frames (canonical,
    /// side-transport full and compact, chunks) for the RRLS egress filters.
    /// It sees every frame in transmit order, including those filtered out.
    side_frames: std::sync::Mutex<sedsnet::side_peek::SideFramePeeker>,
    voice_enabled: bool,
    /// Last voice packet queued here or heard from the peer (background gate).
    voice_seen: Option<u64>,
    settings_peer_seen: Option<u64>,
    /// A station-pairing frame from the peer arrived over the radio. Link
    /// freshness only for the pairing exchange's own frames: no settings
    /// authority, lease or control (the exchange authenticates itself).
    pairing_peer_seen: Option<u64>,
    settings_inbox: VecDeque<Vec<u8>>,
    command_proxy_inbox: VecDeque<Vec<u8>>,
    started: Instant,
    // The shared simulation clock survives host process restarts.
    clock_origin_ms: u64,
    #[cfg(test)]
    budget_test_clock: Option<u64>,
    /// Tests: whether an operator Abort is owed, instead of the process-wide
    /// `comms::abort_owed` (parallel tests share it).
    #[cfg(test)]
    abort_owed_for_test: bool,
    session: u32,
    sequence: u32,
    last_health_sent: Option<u64>,
    /// The last HEALTH payload, until its one relaying repeat is sent.
    health_repeat: Option<Vec<u8>>,
    last_position_sent: Option<u64>,
    /// Primary: the station state it broadcasts and when.
    station_state: crate::station_state::Broadcast,
    /// RRLS: (session, revision) of the newest station state accepted.
    station_state_seen: Option<(u32, u32)>,
    primary_session: Option<u32>,
    primary_sequence: u32,
    health_received: Option<u64>,
    /// Start of the current unbroken run of primary HEALTH (gaps < LEASE_MS).
    health_streak_since: Option<u64>,
    /// RRLS standalone authority over the AV bay; see TAKEOVER_MS.
    takeover: bool,
    /// Listening RRLS: until this mesh time, ABORT frames (only) may leave on
    /// the radio although there is no takeover (an operator Abort here).
    abort_egress_until: Option<u64>,
    /// First tick: an RRLS that has never heard the primary waits BOOT_TAKEOVER_MS
    /// from here before taking over (not at once at boot); a primary that has
    /// never heard the AV bay counts its relay loss gap from here.
    first_tick: Option<u64>,
    primary_direct: bool,
    /// RRLS: the primary's latest HEALTH reported a fresh AV-bay route.
    primary_av_bay_routed: bool,
    /// RRLS in takeover: since when the primary has been heard back
    /// continuously (RESTORE_MS) while it reports no AV-bay route.
    handback_waiting_since: Option<u64>,
    /// Primary: a fresh discovery route to RF/FC/PB (set by its router owner).
    av_bay_routed: bool,
    /// RRLS: until when, after a hand-back, it still acknowledges and leaves.
    handback_grace_until: Option<u64>,
    last_direct: Option<u64>,
    direct_since: Option<u64>,
    fallback: bool,
    /// Primary relay decision record, for diagnostics and topology.
    relay_changed_at: Option<u64>,
    relay_reason: Option<RelayReason>,
    relay_transitions: u64,
    /// RRLS: last CRC-valid frame heard directly from the AV bay.
    av_bay_heard: Option<u64>,
    /// RRLS: uplink frames not relayed because it could not hear the AV bay.
    relay_suppressed_no_av_bay: u64,
    relay_seen: Option<u64>,
    topology_peer_seen: Option<u64>,
    topology_relay_rx: Option<u64>,
    last_ready_sequence: Option<u32>,
    /// The previous owed settings turn carried a budget frame; the next one
    /// gives a waiting framing offer or mode reply its turn first.
    owed_turn_was_budget: bool,
    last_ready_sent: Option<u64>,
    queue: VecDeque<Queued>,
    bytes: usize,
    dropped: u64,
    forwarded: u64,
    relayed_frames: u64,
    relay_envelope_bytes: u64,
    templates: VecDeque<TemplateClass>,
    active_transmission: Option<u64>,
    active_frame_count: u8,
    active_recovery_control: bool,
    active_cancelled: bool,
    active_survives_clear: bool,
    next_transmission: u64,
    discovery_balance_bytes: i32,
    receipt_service_pending: bool,
    active_fair_delta_bytes: i32,
    fair_overhead_bytes: u16,
    settings_framing: Option<Box<settings_framing::State>>,
    budget: Option<budget_negotiation::Driver>,
    budget_requested: bool,
    budget_profile: Option<budget_negotiation::Profile>,
    budget_actual: Option<crate::comms::EffectiveRadioBudget>,
    budget_inflight: bool,
    budget_transport_fault: bool,
}

#[cfg(test)]
mod envelope_tests;

#[cfg(test)]
mod tests;

/// RRLS has no fill-system hardware.
pub fn settings_transport() -> Option<Shared> {
    RADIO.get().map(|(_, shared)| shared.clone())
}
pub fn voice_transport() -> Option<Shared> {
    RADIO
        .get()
        .map(|(_, shared)| shared.clone())
        .filter(|shared| shared.lock().unwrap().voice_enabled)
}
pub fn voice_status() -> (bool, bool) {
    if let Some(shared) = voice_transport() {
        let mesh = shared.lock().unwrap();
        (true, mesh.voice_sendable(mesh.now()))
    } else {
        (false, false)
    }
}

#[cfg(test)]
#[path = "rrls/air_campaign.rs"]
mod air_campaign;
#[cfg(test)]
#[path = "rrls/captured_replay.rs"]
mod captured_replay;
#[cfg(test)]
#[path = "rrls/shared_air.rs"]
mod shared_air;

#[cfg(test)]
mod pair_tests;

#[cfg(test)]
#[path = "rrls/continuous_service_audit.rs"]
mod continuous_service_audit;

#[cfg(test)]
#[path = "rrls/heartbeat_owner_relay_regression.rs"]
mod heartbeat_owner_relay_regression;

#[cfg(test)]
#[path = "rrls/ordinary_provenance_tests.rs"]
mod ordinary_provenance_tests;

#[cfg(test)]
#[path = "rrls/offer_service_regression.rs"]
mod offer_service_regression;

#[cfg(test)]
mod completed_owner_certificate_tests;

#[cfg(test)]
#[path = "rrls/budget_mesh_tests.rs"]
mod budget_mesh_tests;

#[cfg(test)]
#[path = "rrls/recovery_control_tests.rs"]
mod recovery_control_tests;

#[cfg(test)]
#[path = "rrls/background_tests.rs"]
mod background_tests;
