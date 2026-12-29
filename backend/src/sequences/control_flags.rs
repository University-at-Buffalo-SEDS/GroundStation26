//! Per-command flags the action policy declares (`command_flags`), so the
//! clients' generic code never names a command to decide what it may do.
//! Presentation and client routing only: the station still checks every
//! command when it arrives, and these flags never enable or admit anything.
//!
//! The declaration is this station's own and the same in every mode; it is
//! written with every serialized action policy (HTTP, WebSocket, RRLS).
//! A command without an entry has every flag off.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One command's flags; only the ones that are set are serialized.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlFlags {
    /// The emergency stop: a client may send it even when the policy does
    /// not list its control, and it keeps the legacy emergency authority on
    /// a station that does not fence commands by policy epoch.
    #[serde(default, skip_serializing_if = "is_false")]
    pub emergency: bool,
    /// An RRLS sends it without the primary command link (on its own radio).
    #[serde(default, skip_serializing_if = "is_false")]
    pub bypass_proxy: bool,
    /// Disabled while the board-abort snapshot blocks Launch (an active
    /// launch-blocking board abort, unreadable abort history that blocks,
    /// missing required board state, or a closed retraction gate).
    #[serde(default, skip_serializing_if = "is_false")]
    pub blocked_by_board_abort: bool,
    /// A phase step: while the policy sets `local_phase_controls`, the
    /// board-abort block above does not apply to it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub phase_step: bool,
    /// The `allowed_commands` entry that grants this command, when it is not
    /// the command's own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_alias: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The station's flags by command. Application knowledge: the only place
/// the clients' command flags are decided.
pub fn declared_command_flags() -> BTreeMap<&'static str, ControlFlags> {
    let mut flags = BTreeMap::new();
    flags.insert(
        "Abort",
        ControlFlags {
            emergency: true,
            bypass_proxy: true,
            ..ControlFlags::default()
        },
    );
    for cmd in ["Launch", "GroundStationLaunch"] {
        flags.insert(
            cmd,
            ControlFlags {
                blocked_by_board_abort: true,
                ..ControlFlags::default()
            },
        );
    }
    for cmd in ["AdvanceFlightState", "RewindFlightState"] {
        flags.insert(
            cmd,
            ControlFlags {
                blocked_by_board_abort: true,
                phase_step: true,
                ..ControlFlags::default()
            },
        );
    }
    for (cmd, permission) in [("NitrogenClose", "Nitrogen"), ("NitrousClose", "Nitrous")] {
        flags.insert(
            cmd,
            ControlFlags {
                permission_alias: Some(permission.into()),
                ..ControlFlags::default()
            },
        );
    }
    flags
}

/// The action policy's `command_flags` field: always the station's own
/// declaration when serialized, whatever a decoded document carried.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredCommandFlags;

impl Serialize for DeclaredCommandFlags {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        declared_command_flags().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DeclaredCommandFlags {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_policy_carries_the_declaration() {
        let policy = crate::sequences::default_action_policy();
        let value = serde_json::to_value(&policy).unwrap();
        let flags = &value["command_flags"];
        assert_eq!(
            flags["Abort"],
            serde_json::json!({"emergency": true, "bypass_proxy": true})
        );
        assert_eq!(
            flags["Launch"],
            serde_json::json!({"blocked_by_board_abort": true})
        );
        assert_eq!(
            flags["AdvanceFlightState"],
            serde_json::json!({"blocked_by_board_abort": true, "phase_step": true})
        );
        assert_eq!(
            flags["NitrogenClose"],
            serde_json::json!({"permission_alias": "Nitrogen"})
        );
        assert!(
            flags.get("Pilot").is_none(),
            "a command without flags has no entry"
        );
        let back: crate::sequences::ActionPolicyMsg = serde_json::from_value(value).unwrap();
        assert_eq!(back.command_flags, DeclaredCommandFlags);
    }

    #[test]
    fn exactly_one_emergency_command_and_it_bypasses_the_proxy() {
        let flags = declared_command_flags();
        let emergency: Vec<_> = flags.iter().filter(|(_, f)| f.emergency).collect();
        assert_eq!(emergency.len(), 1);
        assert!(emergency[0].1.bypass_proxy);
        for name in flags.keys() {
            assert!(
                crate::command_proxy::command_catalog().contains(name)
                    || crate::sequences::all_command_names_hitl().contains(name),
                "{name} is a command this station knows"
            );
        }
    }
}
