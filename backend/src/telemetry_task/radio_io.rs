use crate::comms::{CommsDevice, RadioWindowKind};
use crate::state::AppState;
use sedsnet::packet::Packet;
use sedsnet::router::{Router, RouterSideId};
use sedsnet::wire_format as serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Duration;

use super::{
    COMMS_ERROR_LOG_INTERVAL_MS, env_usize, get_current_timestamp_ms, log_telemetry_error,
    timesync_enabled,
};

mod away_drops;
mod backlog;
mod dedicated_radio;
mod peer_link;
mod rx_and_router;
mod transport;
mod tunables_and_log;
mod tx_admit;
mod tx_budget;
mod workers;
use away_drops::AwayDrops;
use backlog::*;
pub(super) use dedicated_radio::*;
use peer_link::PeerLinkWatch;
#[cfg(test)]
pub(crate) use rx_and_router::RouterServiceForTest;
pub(crate) use rx_and_router::actuator_commands_gave_up;
pub(super) use rx_and_router::*;
pub use transport::*;
pub(super) use tunables_and_log::*;
pub use tx_budget::*;
pub(super) use workers::*;

// Managed values retain their application type on wire but use discovery's
// scheduling priority (254). Only self-contained application frames can safely
// bypass the schema FIFO. This is a host transport tag, not a wire/API change.
/// Radio priority tag for the station's HEARTBEAT when it travels as SDT
/// (template install or compact frame). The FC latches Lost_GroundStation
/// after GND_TIMEOUT (3 s) without one, so heartbeats leave the park and the
/// writer's ordered SDT queue ahead of schema chunks and other bulk SDT
/// frames. Only HEARTBEAT frames carry it, in their own order, so the
/// install still precedes the compact frames that use it.
const LIVENESS_PRIORITY: u8 = crate::comms::RADIO_LIVENESS_PRIORITY;
/// SDT time sync: ahead of bulk SDT like the heartbeat, but after receipts.
const TIME_SYNC_PRIORITY: u8 = crate::comms::RADIO_TIME_SYNC_PRIORITY;

/// The first heartbeat compact frame that may go ahead: SDT installs keep
/// their place in the stateful stream, so a compact frame only passes other
/// frames when no heartbeat install is still waiting ahead of it.
fn liveness_compact_index<'a>(
    frames: impl Iterator<Item = (u8, &'a [u8])>,
    tag: u8,
) -> Option<usize> {
    for (index, (priority, bytes)) in frames.enumerate() {
        if priority != tag || !sedsnet::side_peek::is_side_transport_frame(bytes) {
            continue;
        }
        return Some(index);
    }
    None
}

fn radio_transport_priority(priority: u8, payload: &[u8]) -> u8 {
    if (priority == 254
        && !sedsnet::side_peek::is_side_transport_frame(payload)
        && serialize::peek_frame_info_unchecked(payload)
            .is_ok_and(|info| !sedsnet::discovery::is_discovery_type(info.envelope.ty)))
        || is_abort_frame(payload)
    {
        255
    } else {
        priority
    }
}

/// ABORT is schema priority 0 (lowest), so on a busy radio it waited behind
/// the 256-byte ordinary allowance and every large-frame reservation and
/// never reached the AV bay. On the radio it is written first and uses the
/// command reserve, like a board command. Umbilical ordering is unchanged.
fn is_abort_frame(payload: &[u8]) -> bool {
    crate::comms::is_sdk_abort_frame(payload)
}
#[cfg(test)]
pub(crate) fn radio_abort_frame_for_test(payload: &[u8]) -> bool {
    is_abort_frame(payload)
}

/// Discovery state the peer needs on a bounded schedule: route announcements,
/// topology, addresses, time sources, schema and link capabilities. Requests
/// (including MANAGED_VARIABLE_REQUEST) and LEAVE are excluded.
#[cfg(test)]
fn must_not_starve(payload: &[u8]) -> bool {
    !sedsnet::side_peek::is_side_transport_frame(payload)
        && must_not_starve_type(
            serialize::peek_frame_info_unchecked(payload)
                .ok()
                .map(|info| info.envelope.ty),
        )
}
fn must_not_starve_type(ty: Option<sedsnet::config::DataType>) -> bool {
    use sedsnet::config::DataType;
    ty.is_some_and(|ty| {
        matches!(
            ty,
            DataType::DiscoveryAnnounce
                | DataType::DiscoveryTimeSyncSources
                | DataType::DiscoveryTopology
                | DataType::DiscoverySchema
                | DataType::DiscoveryLinkCapabilities
                | DataType::DiscoveryAddress
                | DataType::ManagedVariableValue
        )
    })
}

/// Small frames with a bounded-latency contract on the radio: end-to-end
/// receipts (a late ACK makes the sender's ordered stream exhaust its retries
/// and discard every queued message of that type), time sync (the station
/// leads the AV bay's clock when the RF has no GPS fix) and Abort. They are
/// never held for a large-frame reservation and may use a small headroom
/// above the ordinary allowance, also when the side transport wraps them in
/// a compact SDT frame whose type is known only from its accepted template.
fn is_protected_type(ty: Option<sedsnet::config::DataType>) -> bool {
    use sedsnet::config::DataType;
    ty.is_some_and(|ty| {
        matches!(
            ty,
            DataType::ReliableAck
                | DataType::ReliablePartialAck
                | DataType::ReliablePacketRequest
                | DataType::TimeSyncAnnounce
                | DataType::TimeSyncRequest
                | DataType::TimeSyncResponse
        ) || ty == crate::telemetry_schema::data_type("ABORT")
    })
}
/// Radio lanes by what a canonical frame is, not by its schema priority.
/// Operator controls (commands, Abort, network-variable writes such as
/// AV_BAY_UNDERGLOW, recovery requests), receipts and time sync are written
/// first, from the control allowance. Unreliable telemetry whose schema
/// priority is 200 or more (GPS_DATA, HEARTBEAT are 255) used to share the
/// control allowance and, by priority, went ahead of a priority-200 command
/// in the writer: on the bench the control allowance sat at about 1 KB, the
/// command copy never reached the air and its retries were refused as
/// duplicates. Such telemetry is now ordinary, below every control.
/// Compact SDT frames and discovery keep their priority. Radio only; the
/// result is what the writer and `complete` see, so accounting stays exact.
fn radio_lane_priority(priority: u8, payload: &[u8]) -> u8 {
    if sedsnet::side_peek::is_side_transport_frame(payload) {
        return priority;
    }
    // CRC-checked: only a real canonical frame changes lane.
    let Ok(info) = serialize::peek_frame_info(payload) else {
        return priority;
    };
    let ty = info.envelope.ty;
    if sedsnet::discovery::is_discovery_type(ty) {
        return priority;
    }
    if is_protected_type(Some(ty)) || is_operator_control_type(ty) {
        255
    } else if (200..254).contains(&priority) && !sedsnet::is_reliable_type(ty) {
        199
    } else {
        priority
    }
}
/// ABORT or an operator command: served before everything else in the
/// writer's control lane.
fn urgent_control(payload: &[u8]) -> bool {
    is_abort_frame(payload)
        || (!sedsnet::side_peek::is_side_transport_frame(payload)
            && serialize::peek_frame_info_unchecked(payload).is_ok_and(|info| {
                let ty = info.envelope.ty;
                !own_retransmit(payload)
                    && RECOVERY_CONTROL_TYPES
                        .iter()
                        .any(|name| ty == crate::telemetry_schema::data_type(name))
            }))
}
/// The station's own requests the SDK retransmits until answered (board
/// readback queries, managed-variable writes). FLIGHT_STATE stays with the
/// operator commands: it is the operator's state change, in order. On a
/// link whose downlink is failing they repeat without end; receipts and time
/// sync go before them so the far side stops retransmitting.
fn own_retransmit(payload: &[u8]) -> bool {
    use sedsnet::config::DataType;
    !sedsnet::side_peek::is_side_transport_frame(payload)
        && serialize::peek_frame_info_unchecked(payload).is_ok_and(|info| {
            let ty = info.envelope.ty;
            ty == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
                || matches!(
                    ty,
                    DataType::ManagedVariableRequest | DataType::ManagedVariableValue
                )
        })
}

fn is_operator_control_type(ty: sedsnet::config::DataType) -> bool {
    RECOVERY_CONTROL_TYPES
        .iter()
        .any(|name| ty == crate::telemetry_schema::data_type(name))
        || ty == crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST")
}

/// Extra ordinary bytes a protected compact frame may use. One time-sync or
/// receipt frame is under 64 bytes; two fit.
const PROTECTED_ORDINARY_HEADROOM: usize = 128;

fn is_managed_variable_request(payload: &[u8]) -> bool {
    !sedsnet::side_peek::is_side_transport_frame(payload)
        && serialize::peek_frame_info_unchecked(payload)
            .is_ok_and(|info| info.envelope.ty == sedsnet::config::DataType::ManagedVariableRequest)
}

/// A managed-variable request (from any board) for a variable this station
/// owns and answers itself. Nothing on the AV bay serves it: the boards there
/// hold read-only replicas, so carrying it on the radio only spends uplink air.
fn station_answered_request(payload: &[u8]) -> bool {
    is_managed_variable_request(payload)
        && sedsnet::wire_format::unpack_packet(payload)
            .ok()
            .and_then(|packet| sedsnet::discovery::decode_managed_variable_request(&packet).ok())
            .is_some_and(crate::network_variables::station_serves)
}

/// Period of the primary's owed settings turn: one framing offer or mode
/// reply (at most 92 B, so at most 92 B/s of the 256 B/s settings allowance),
/// else one HOST_CONTROL reply to an RRLS query (about 240 B, one per query).
const SETTINGS_TURN_MS: u64 = 1_000;

fn is_delivery_receipt(payload: &[u8]) -> bool {
    !sedsnet::side_peek::is_side_transport_frame(payload)
        && serialize::peek_frame_info_unchecked(payload).is_ok_and(|info| {
            matches!(
                info.envelope.ty,
                sedsnet::config::DataType::ReliableAck
                    | sedsnet::config::DataType::ReliablePartialAck
                    | sedsnet::config::DataType::ReliablePacketRequest
            )
        })
}

/// What a canonical receipt says, ignoring its timestamp: type, payload (the
/// acknowledged packet id), sender and endpoints.
fn receipt_key(payload: &[u8]) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let packet = serialize::unpack_packet(payload).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    packet.data_type().as_u32().hash(&mut hasher);
    packet.payload().hash(&mut hasher);
    packet.sender().hash(&mut hasher);
    for endpoint in packet.endpoints() {
        endpoint.as_u32().hash(&mut hasher);
    }
    Some(hasher.finish())
}

// Only delivery/application controls may consume the reserved command bytes.
// Discovery's priority-255 address/topology snapshots must not exhaust them.
fn uses_command_reserve(priority: u8, payload: &[u8]) -> bool {
    priority >= 200
        && priority != 254
        && !sedsnet::side_peek::is_side_transport_frame(payload)
        && !serialize::peek_frame_info_unchecked(payload)
            .is_ok_and(|info| sedsnet::discovery::is_discovery_type(info.envelope.ty))
}

#[cfg(test)]
mod priority_tests;

#[cfg(test)]
mod rfd_air_budget_tests {
    use super::*;
    #[test]
    fn radio_chunk_leaves_control_latency_headroom() {
        assert!(
            radio_air_budget(crate::RADIO_SIDE_MAX_FRAME_BYTES, 64_000, 40, 16)
                <= Duration::from_millis(70)
        );
    }
    #[test]
    fn budgets_shared_air_link_instead_of_uart_baud() {
        assert_eq!(
            radio_air_budget(100, 64_000, 40, 16),
            Duration::from_millis(38)
        );
        assert_eq!(
            radio_air_budget(1024, 64_000, 40, 16),
            Duration::from_millis(327)
        );
        assert_eq!(
            radio_air_budget(256, 64_000, 40, 16),
            Duration::from_millis(87)
        );
        assert_eq!(
            radio_air_budget(100, 64_000, 80, 16),
            Duration::from_millis(19)
        );
        assert!(radio_air_budget(usize::MAX, 0, 0, 128).as_millis() > 0);
    }
    #[test]
    fn voice_frame_fits_a_quarter_share_without_using_the_rocket_reservation() {
        assert_eq!(
            radio_air_budget(79, 64_000, 25, 16),
            Duration::from_millis(50)
        );
        assert!(radio_air_budget(79, 64_000, 25, 16) < Duration::from_millis(60));
    }
    #[test]
    fn slow_emulation_cannot_spend_virtual_radio_airtime_using_wall_time() {
        let wall = std::time::Instant::now();
        let deadline = TxDeadline {
            wall,
            simulated_ms: Some(1000),
        }
        .after(Duration::from_millis(87));
        assert!(!deadline.ready_at(wall + Duration::from_secs(10), Some(1086)));
        assert!(deadline.ready_at(wall, Some(1087)));
        let real = TxDeadline {
            wall,
            simulated_ms: None,
        }
        .after(Duration::from_millis(87));
        assert!(!real.ready_at(wall + Duration::from_millis(86), None));
        assert!(real.ready_at(wall + Duration::from_millis(87), None));
    }
}

#[cfg(test)]
mod rfd_worker_tests;

#[cfg(test)]
mod transport_pending_tests;

#[cfg(test)]
mod owner_limit_tests;

#[cfg(test)]
mod peer_link_tests;

#[cfg(test)]
mod away_drops_tests;
#[cfg(test)]
mod away_sender_cap_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "root_ordinary_turn_tests.rs"]
mod root_ordinary_turn_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "abort_state_worker_tests.rs"]
mod abort_state_worker_tests;

#[cfg(test)]
#[path = "ordinary_balance_tests.rs"]
mod ordinary_balance_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "budget_bootstrap_tests.rs"]
mod budget_bootstrap_tests;

#[path = "retained_write_retries.rs"]
mod retained_write_retries;

#[cfg(test)]
mod recovery_control_tests;

#[cfg(test)]
#[path = "radio_owner_ack_loss_tests.rs"]
mod owner_ack_loss_tests;

#[cfg(test)]
#[path = "radio_refusal_storm_tests.rs"]
mod refusal_storm_tests;

#[cfg(test)]
#[path = "radio_abort_retirement_tests.rs"]
mod abort_retirement_tests;

#[cfg(test)]
#[path = "radio_station_variable_tests.rs"]
mod station_variable_tests;
#[cfg(test)]
mod unordered_exhaustion_tests;
