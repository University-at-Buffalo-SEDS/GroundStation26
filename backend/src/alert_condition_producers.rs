//! Bind the initial condition producers to existing decoded observations.
//! Threshold values and warning eligibility are supplied by their current owners.
use crate::alert_conditions::BoardKey;
use crate::alert_conditions::{ConditionState, Key};
use sedsnet::{config::DataType, packet::Packet};
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub key: Key,
    pub state: ConditionState,
    pub message: String,
}
/// The caller supplies the already-established liveness/policy decision; this
/// helper neither changes timeouts nor selects an abort or launch policy.
pub fn board_liveness(
    board: BoardKey,
    affirmative_online: bool,
    eligible_offline: bool,
) -> Option<Evidence> {
    if affirmative_online {
        Some(Evidence {
            key: Key::BoardOffline(board),
            state: ConditionState::Resolved,
            message: format!("{} communications recovered", board.sender()),
        })
    } else if eligible_offline {
        Some(Evidence {
            key: Key::BoardOffline(board),
            state: ConditionState::Active,
            message: format!("{} communications offline", board.sender()),
        })
    } else {
        None
    }
}
/// A board's BOARD_HEALTH safety-declaration fault (service fault bit 4, see
/// `network_health::SERVICE_FAULT_SAFETY_NOT_URGENT`): a warning while it is
/// set, resolved when a report shows it clear. Information only: it sends no
/// command, never raises, blocks or delays ABORT, and changes no station state.
pub fn safety_types_not_urgent(board: BoardKey, set: bool) -> Evidence {
    Evidence {
        key: Key::SafetyTypesNotUrgent(board),
        state: if set {
            ConditionState::Active
        } else {
            ConditionState::Resolved
        },
        message: if set {
            format!(
                "{}: {}",
                board.sender(),
                crate::network_health::SAFETY_NOT_URGENT_LABEL
            )
        } else {
            format!(
                "{}: safety message types registered as urgent",
                board.sender()
            )
        },
    }
}
/// A successful Router::tx only proves enqueue admission. It does not prove a
/// physical radio transmission, remote heartbeat receipt, or link recovery.
pub fn heartbeat_enqueue(accepted: bool) -> Evidence {
    Evidence {
        key: Key::StationHeartbeatEnqueue,
        state: if accepted {
            ConditionState::Resolved
        } else {
            ConditionState::Active
        },
        message: if accepted {
            "Station heartbeat enqueue recovered"
        } else {
            "Station heartbeat enqueue failed"
        }
        .into(),
    }
}
/// Gate recovery using the original decoded type/value/source clock and the
/// packet's resolved sender (`AppState::canonical_network_sender_id`: SEDSnet 7
/// boards send a compact `@addr:` source, not their name, so the raw sender
/// never read "GB" and the condition never evaluated).
/// Unknown clocks (a board's boot clock before time sync) may raise a
/// low-voltage condition, but cannot prove recovery. Unknown above the low
/// threshold only holds an already raised alert; the registry never opens an
/// occurrence from it, so a board's first packets after boot are not an alert.
/// Callers stamp the condition with station receive time, never the packet's.
pub fn gateway_voltage(
    packet: &Packet,
    sender: &str,
    received_network_ms: i64,
    previous: Option<ConditionState>,
    low: f32,
    recover: f32,
) -> Option<Evidence> {
    if packet.data_type() != DataType::named("BATTERY_VOLTAGE") || !matches!(sender, "GB" | "GW") {
        return None;
    }
    let values = packet.data_as_f32().ok()?;
    let voltage = *values.first()?;
    if !voltage.is_finite() || !low.is_finite() || !recover.is_finite() || recover <= low {
        return None;
    }
    let source = i64::try_from(packet.timestamp()).ok()?;
    let clock_known = source >= 1_577_836_800_000 && received_network_ms >= 1_577_836_800_000;
    let fresh = clock_known
        && received_network_ms
            .checked_sub(source)
            .is_some_and(|age| (-100..=2000).contains(&age));
    if clock_known && !fresh {
        return None;
    }
    let state = if voltage <= low {
        ConditionState::Active
    } else if !clock_known {
        ConditionState::Unknown
    } else if voltage > recover {
        ConditionState::Resolved
    } else {
        // Fresh, synced and inside the hysteresis band: carry the last known
        // state, never Unknown. An Unknown occurrence exists only after Active
        // evidence (the registry never opens one from Unknown, and restore
        // drops provably never-Active rows), so its last known state is Active
        // and a real low holds until the recovery threshold.
        match previous {
            Some(ConditionState::Active | ConditionState::Unknown) => ConditionState::Active,
            Some(ConditionState::Resolved) | None => ConditionState::Resolved,
        }
    };
    Some(Evidence {
        key: Key::GatewayLowVoltage,
        state,
        message: match state {
            ConditionState::Active => "Fill system battery voltage low",
            ConditionState::Resolved => "Fill system battery voltage recovered",
            ConditionState::Unknown => {
                "Fill system battery voltage was low; recovery unconfirmed until the GB clock syncs"
            }
        }
        .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sedsnet::{config::DataEndpoint, wire_format};
    fn packet(sender: &str, kind: &str, source: u64, value: f32) -> Packet {
        sedsnet::config::register_schema_json_bytes(include_bytes!(
            "../config/telemetry_config.json"
        ))
        .unwrap();
        let original = Packet::new(
            DataType::named(kind),
            &[DataEndpoint::named("GROUND_STATION")],
            sender,
            source,
            std::sync::Arc::from(value.to_le_bytes()),
        )
        .unwrap();
        wire_format::unpack_packet(&wire_format::pack_packet(&original)).unwrap()
    }
    #[test]
    fn real_sdk_crc_decode_and_sender_type_bindings_prevent_foreign_or_stale_clear() {
        let at = 1_793_000_000_000;
        let low = packet("GB", "BATTERY_VOLTAGE", at, 12.9);
        assert_eq!(
            gateway_voltage(&low, low.sender(), at as i64, None, 13., 15.)
                .unwrap()
                .state,
            ConditionState::Active
        );
        for wrong in [
            packet("FC", "BATTERY_VOLTAGE", at, 16.),
            packet("GB", "FUEL_FLOW", at, 16.),
            packet("GB", "BATTERY_VOLTAGE", at - 2001, 16.),
        ] {
            assert!(
                gateway_voltage(
                    &wrong,
                    wrong.sender(),
                    at as i64,
                    Some(ConditionState::Active),
                    13.,
                    15.
                )
                .is_none()
            );
        }
        let fresh = packet("GW", "BATTERY_VOLTAGE", at, 15.1);
        assert_eq!(
            gateway_voltage(
                &fresh,
                fresh.sender(),
                at as i64,
                Some(ConditionState::Active),
                13.,
                15.
            )
            .unwrap()
            .state,
            ConditionState::Resolved
        );
        let midpoint = packet("GB", "BATTERY_VOLTAGE", at, 14.);
        assert_eq!(
            gateway_voltage(
                &midpoint,
                midpoint.sender(),
                at as i64,
                Some(ConditionState::Active),
                13.,
                15.
            )
            .unwrap()
            .state,
            ConditionState::Active
        );
        // Active -> reboot (Unknown) -> fresh synced in-band: the real low
        // still holds, and the text never claims the reading is stale.
        let held = gateway_voltage(
            &midpoint,
            midpoint.sender(),
            at as i64,
            Some(ConditionState::Unknown),
            13.,
            15.,
        )
        .unwrap();
        assert_eq!(held.state, ConditionState::Active);
        assert_eq!(held.message, "Fill system battery voltage low");
        // No known state and fresh in band: no alert.
        assert_eq!(
            gateway_voltage(&midpoint, midpoint.sender(), at as i64, None, 13., 15.)
                .unwrap()
                .state,
            ConditionState::Resolved
        );
        // A fresh, synced reading is never Unknown, whatever came before.
        for previous in [
            None,
            Some(ConditionState::Active),
            Some(ConditionState::Unknown),
            Some(ConditionState::Resolved),
        ] {
            for volts in [12.0, 13.0, 14.0, 15.0, 16.0] {
                let fresh = packet("GB", "BATTERY_VOLTAGE", at, volts);
                let evidence =
                    gateway_voltage(&fresh, fresh.sender(), at as i64, previous, 13., 15.).unwrap();
                assert_ne!(evidence.state, ConditionState::Unknown);
                assert!(!evidence.message.contains("unconfirmed"));
                assert!(!evidence.message.contains("source-time"));
            }
        }
        // the resolved sender decides, not the raw source (a compact @addr: on the wire)
        let addressed = packet("FC", "BATTERY_VOLTAGE", at, 12.9);
        assert_eq!(
            gateway_voltage(&addressed, "GB", at as i64, None, 13., 15.)
                .unwrap()
                .state,
            ConditionState::Active
        );
        assert!(gateway_voltage(&low, "FC", at as i64, None, 13., 15.).is_none());
        // A low reading alarms even on a boot clock (before time sync).
        let boot_low = packet("GB", "BATTERY_VOLTAGE", 1000, 12.9);
        assert_eq!(
            gateway_voltage(&boot_low, boot_low.sender(), at as i64, None, 13., 15.)
                .unwrap()
                .state,
            ConditionState::Active
        );
        let unknown = packet("GB", "BATTERY_VOLTAGE", 1000, 16.);
        assert_eq!(
            gateway_voltage(
                &unknown,
                unknown.sender(),
                at as i64,
                Some(ConditionState::Active),
                13.,
                15.
            )
            .unwrap()
            .state,
            ConditionState::Unknown
        );
    }
    #[test]
    fn board_policy_is_supplied_and_heartbeat_recovery_claims_only_enqueue() {
        assert!(board_liveness(BoardKey::Daq, false, false).is_none());
        assert_eq!(
            board_liveness(BoardKey::Daq, false, true).unwrap().state,
            ConditionState::Active
        );
        assert_eq!(
            board_liveness(BoardKey::Daq, true, false).unwrap().state,
            ConditionState::Resolved
        );
        assert_eq!(heartbeat_enqueue(false).state, ConditionState::Active);
        assert_eq!(
            heartbeat_enqueue(true).message,
            "Station heartbeat enqueue recovered"
        );
    }
}
