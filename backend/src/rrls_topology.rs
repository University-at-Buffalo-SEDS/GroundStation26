//! Project observed radio paths without altering the SDK's learned routes.
use crate::rrls::TopologyObservation;
use crate::types::{
    NetworkTopologyLink, NetworkTopologyNode, NetworkTopologyNodeKind, NetworkTopologyStatus,
};

/// The primary shows the RRLS Offline
/// once its last verified exchange is this old.
pub(crate) const OFFLINE_AFTER_MS: u64 = 15_000;

pub(crate) fn project(
    nodes: &mut Vec<NetworkTopologyNode>,
    links: &mut Vec<NetworkTopologyLink>,
    now_ms: u64,
    observed: TopologyObservation,
) {
    let Some(gs) = nodes
        .iter()
        .find(|n| n.group == "local")
        .map(|n| n.id.clone())
    else {
        return;
    };
    let rf = nodes
        .iter()
        .find(|n| n.sender_id.as_deref() == Some("RF"))
        .map(|n| n.id.clone());
    // A logical SDK connection is not evidence of a working direct radio path.
    if (observed.relaying || !observed.direct_age_ms.is_some_and(|age| age < 3_000))
        && let Some(rf) = &rf
    {
        links.retain(|l| {
            !((l.source == gs && l.target == *rf) || (l.target == gs && l.source == *rf))
        });
    }
    let Some(age) = observed.peer_age_ms else {
        return;
    };
    let online = age < OFFLINE_AFTER_MS;
    let status = if online {
        NetworkTopologyStatus::Online
    } else {
        NetworkTopologyStatus::Offline
    };
    let mode = if !online {
        "Offline"
    } else if observed.relaying {
        "Relaying"
    } else {
        "Standby"
    };
    // Standby is silent: presence is only the last verified exchange, so the
    // label states its age instead of claiming the radio is live now.
    let seen = format!("seen {} s ago", age / 1000);
    let id = "board_rrls".to_string();
    let node = NetworkTopologyNode {
        id: id.clone(),
        label: if observed.relaying && online {
            format!("RRLS · {mode}")
        } else {
            format!("RRLS · {mode} · {seen}")
        },
        kind: NetworkTopologyNodeKind::Board,
        status,
        group: "recovery".into(),
        sender_id: Some("RRLS".into()),
        last_seen_ms: Some(now_ms.saturating_sub(age)),
        age_ms: Some(age),
        endpoints: Vec::new(),
        show_in_details: true,
        detail: Some({
            let base = if observed.relaying && !observed.command_ready {
                "Relayed telemetry received; command readiness unconfirmed".to_string()
            } else {
                format!(
                    "Recovery radio: {}, last verified exchange {seen}",
                    mode.to_lowercase()
                )
            };
            relay_detail(&base, &observed)
        }),
        stats: None,
    };
    nodes.retain(|n| n.id != id);
    nodes.push(node);
    links.retain(|l| l.source != id && l.target != id);
    links.push(NetworkTopologyLink {
        source: gs,
        target: id.clone(),
        label: Some(mode.to_lowercase()),
        status,
    });
    if online
        && observed.relaying
        && let Some(rf) = rf
    {
        links.push(NetworkTopologyLink {
            source: id,
            target: rf,
            label: Some("relay".into()),
            status,
        });
    }
}

/// Append the primary's relay request state and the reason it last changed.
pub(crate) fn relay_detail(base: &str, observed: &TopologyObservation) -> String {
    let state = match (observed.relay_requested, observed.relaying) {
        (true, true) => "relay requested and active",
        (true, false) => {
            "relay requested; RRLS not relaying (no readiness, or it cannot hear the AV bay either)"
        }
        (false, _) => "direct path in use",
    };
    match &observed.relay_change {
        Some(change) => format!("{base} | {state} | changed {change}"),
        None => format!("{base} | {state}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn node(sender: &str, local: bool) -> NetworkTopologyNode {
        NetworkTopologyNode {
            id: format!("board_{}", sender.to_lowercase()),
            label: sender.into(),
            kind: if local {
                NetworkTopologyNodeKind::Router
            } else {
                NetworkTopologyNodeKind::Board
            },
            status: NetworkTopologyStatus::Online,
            group: if local { "local" } else { "board" }.into(),
            sender_id: Some(sender.into()),
            last_seen_ms: None,
            age_ms: None,
            endpoints: vec![],
            show_in_details: true,
            detail: None,
            stats: None,
        }
    }
    fn snapshot(o: TopologyObservation) -> (Vec<NetworkTopologyNode>, Vec<NetworkTopologyLink>) {
        let mut nodes = vec![node("GS", true), node("RF", false), node("FC", false)];
        let mut links = vec![("gs", "rf"), ("rf", "fc")]
            .into_iter()
            .map(|(a, b)| NetworkTopologyLink {
                source: format!("board_{a}"),
                target: format!("board_{b}"),
                label: None,
                status: NetworkTopologyStatus::Online,
            })
            .collect();
        project(&mut nodes, &mut links, 30_000, o);
        (nodes, links)
    }
    fn edge(links: &[NetworkTopologyLink], a: &str, b: &str) -> bool {
        links
            .iter()
            .any(|l| l.source == format!("board_{a}") && l.target == format!("board_{b}"))
    }
    #[test]
    fn direct_relay_restore_and_peer_expiry_follow_observations() {
        let mut o = TopologyObservation {
            peer_age_ms: None,
            direct_age_ms: Some(0),
            relaying: false,
            command_ready: false,
            relay_requested: false,
            relay_change: None,
        };
        let (nodes, links) = snapshot(o.clone());
        assert!(edge(&links, "gs", "rf"));
        assert!(!nodes.iter().any(|n| n.id == "board_rrls"));
        o.peer_age_ms = Some(0);
        o.direct_age_ms = None;
        o.relaying = true;
        let (nodes, links) = snapshot(o.clone());
        assert!(!edge(&links, "gs", "rf"));
        assert!(edge(&links, "gs", "rrls"));
        assert!(edge(&links, "rrls", "rf"));
        assert!(edge(&links, "rf", "fc"));
        assert!(nodes.iter().any(|n| {
            n.detail
                .as_deref()
                .is_some_and(|d| d.contains("unconfirmed"))
        }));
        o.direct_age_ms = Some(0);
        o.relaying = false;
        let (nodes, links) = snapshot(o.clone());
        assert!(edge(&links, "gs", "rf"));
        assert!(!edge(&links, "rrls", "rf"));
        assert!(
            nodes
                .iter()
                .any(|n| n.label == "RRLS · Standby · seen 0 s ago")
        );
        o.peer_age_ms = Some(4_999);
        let (nodes, _) = snapshot(o.clone());
        assert!(nodes.iter().any(|n| {
            n.label == "RRLS · Standby · seen 4 s ago"
                && n.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("last verified exchange seen 4 s ago"))
        }));
        o.relay_requested = true;
        o.relay_change = Some("12 s ago: no direct AV-bay frame for 3.0 s".into());
        let (nodes, _) = snapshot(o.clone());
        assert!(nodes.iter().any(|n| {
            n.detail.as_deref().is_some_and(|d| {
                d.contains("relay requested; RRLS not relaying")
                    && d.contains("changed 12 s ago: no direct AV-bay frame for 3.0 s")
            })
        }));
        o.relay_requested = false;
        o.relay_change = None;
        o.peer_age_ms = Some(15_000);
        o.direct_age_ms = None;
        let (nodes, links) = snapshot(o.clone());
        assert!(!edge(&links, "gs", "rf"));
        assert!(!edge(&links, "rrls", "rf"));
        assert!(
            nodes
                .iter()
                .any(|n| n.id == "board_rrls" && n.status == NetworkTopologyStatus::Offline)
        );
    }
}
