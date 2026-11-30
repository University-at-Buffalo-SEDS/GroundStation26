//! The station's links to the systems it depends on, for the live diagrams
//! (docs/live-diagrams.md, "Link health"): the fill system, the AV bay and
//! the RRLS. Judged only from what the station already tracks: board
//! presence (`BoardStatusMsg`, the same ages as the board cards) and the
//! recovery radio's observed path (`rrls::topology_observation`). No new
//! firmware messages.
use crate::rrls::TopologyObservation;
use crate::types::{Board, BoardStatusMsg, LinkHealthState, NetworkLinkHealth};

/// A board link is fresh while its newest packet is at most this old. The
/// slowest boards (RF, PB) report every second; the RRLS relay takes over
/// after 3 s without a direct AV-bay frame.
pub(crate) const STALE_AFTER_MS: u64 = 3_000;
/// Lost at the age the board cards call a board offline.
pub(crate) const LOST_AFTER_MS: u64 = crate::state::BOARD_SEEN_TIMEOUT_MS;
/// The RRLS answers the primary's station state (every
/// `station_state::PERIOD_MS`); one missed answer is stale.
pub(crate) const RRLS_STALE_AFTER_MS: u64 = crate::station_state::PERIOD_MS + 2_500;

/// The boards the station reaches through the fill system's umbilical
/// (Pico-Fi, gateway, fill CAN bus).
const FILL: [Board; 4] = [
    Board::GatewayBoard,
    Board::ValveBoard,
    Board::ActuatorBoard,
    Board::DaqBoard,
];
/// The boards the station reaches over the AV-bay radio (direct or relayed).
const AV_BAY: [Board; 3] = [Board::FlightComputer, Board::RFBoard, Board::PowerBoard];

/// What the station knows about its RRLS.
#[derive(Clone)]
pub(crate) enum Rrls {
    /// No recovery radio on this station.
    NotFitted,
    /// This station is the RRLS; the link to the primary is not judged here.
    ThisStation,
    /// This station is the primary; the radio's observed path.
    Primary(TopologyObservation),
}

impl Rrls {
    pub(crate) fn current() -> Self {
        if crate::rrls::is_rrls() {
            return Rrls::ThisStation;
        }
        crate::rrls::topology_observation().map_or(Rrls::NotFitted, Rrls::Primary)
    }
}

fn judge(age_ms: Option<u64>, stale_after_ms: u64, lost_after_ms: u64) -> LinkHealthState {
    match age_ms {
        Some(age) if age <= stale_after_ms => LinkHealthState::Fresh,
        Some(age) if age <= lost_after_ms => LinkHealthState::Stale,
        _ => LinkHealthState::Lost,
    }
}

/// The name a diagram draws for a board.
fn short(board: Board) -> &'static str {
    match board {
        Board::GatewayBoard => "GW",
        other => other.sender_id(),
    }
}

fn seconds(age_ms: u64) -> String {
    format!("{:.1} s", age_ms as f64 / 1000.0)
}

/// A link made of boards: its age is the newest board's; the summary says
/// how many are heard (short enough for a diagram label), the detail which
/// are silent.
fn board_link(
    id: &str,
    label: &str,
    group: &[Board],
    boards: &BoardStatusMsg,
    path: Option<&str>,
) -> NetworkLinkHealth {
    let age = |board: Board| {
        boards
            .boards
            .iter()
            .find(|entry| entry.board == board)
            .and_then(|entry| entry.age_ms)
    };
    let newest = group.iter().filter_map(|b| age(*b)).min();
    let state = judge(newest, STALE_AFTER_MS, LOST_AFTER_MS);
    let heard = group
        .iter()
        .filter(|b| age(**b).is_some_and(|a| a <= STALE_AFTER_MS))
        .count();
    let mut summary = match newest {
        None => "never heard".to_string(),
        Some(_) => format!("{heard}/{} boards", group.len()),
    };
    if let Some(path) = path.filter(|_| state == LinkHealthState::Fresh) {
        summary.push_str(" · ");
        summary.push_str(path);
    }
    let detail = group
        .iter()
        .map(|b| match age(*b) {
            Some(a) => format!("{} heard {} ago", short(*b), seconds(a)),
            None => format!("{} never heard", short(*b)),
        })
        .collect::<Vec<_>>()
        .join(", ");
    NetworkLinkHealth {
        id: id.into(),
        label: label.into(),
        state,
        age_ms: newest,
        stale_after_ms: Some(STALE_AFTER_MS),
        lost_after_ms: Some(LOST_AFTER_MS),
        summary,
        detail: Some(detail),
    }
}

/// How the AV bay is reached right now, from the recovery radio's view.
fn av_bay_path(rrls: &Rrls) -> Option<&'static str> {
    match rrls {
        Rrls::Primary(o) if o.relaying => Some("via RRLS"),
        Rrls::Primary(o) if o.direct_age_ms.is_some_and(|a| a < 3_000) => Some("direct"),
        _ => None,
    }
}

fn rrls_links(rrls: &Rrls) -> [NetworkLinkHealth; 2] {
    let unknown = |id: &str, label: &str, summary: &str| NetworkLinkHealth {
        id: id.into(),
        label: label.into(),
        state: LinkHealthState::Unknown,
        age_ms: None,
        stale_after_ms: None,
        lost_after_ms: None,
        summary: summary.into(),
        detail: None,
    };
    let o = match rrls {
        Rrls::NotFitted => {
            let why = "no recovery radio on this station";
            return [
                unknown("rrls", "RRLS", why),
                unknown("rrls_relay", "RRLS relay", why),
            ];
        }
        Rrls::ThisStation => {
            let why = "this station is the RRLS";
            return [
                unknown("rrls", "RRLS", why),
                unknown("rrls_relay", "RRLS relay", why),
            ];
        }
        Rrls::Primary(o) => o,
    };
    // The topology calls the RRLS offline at OFFLINE_AFTER_MS exactly.
    let lost_after = crate::rrls_topology::OFFLINE_AFTER_MS - 1;
    let state = judge(o.peer_age_ms, RRLS_STALE_AFTER_MS, lost_after);
    let reachable = o.peer_age_ms.is_some_and(|a| a <= lost_after);
    let relaying = reachable && o.relaying;
    let mode = if o.peer_age_ms.is_none() {
        "never heard"
    } else if !reachable {
        "not heard"
    } else if relaying && o.command_ready {
        "relaying both ways"
    } else if relaying {
        "relaying downlink only"
    } else if o.relay_requested {
        "not relaying (requested)"
    } else {
        "standby (direct radio)"
    };
    let base = match o.peer_age_ms {
        Some(age) => format!(
            "Recovery radio: last verified exchange {} ago",
            seconds(age)
        ),
        None => "Recovery radio: no verified exchange yet".to_string(),
    };
    let detail = crate::rrls_topology::relay_detail(&base, o);
    let link = NetworkLinkHealth {
        id: "rrls".into(),
        label: "RRLS".into(),
        state,
        age_ms: o.peer_age_ms,
        stale_after_ms: Some(RRLS_STALE_AFTER_MS),
        lost_after_ms: Some(lost_after),
        summary: mode.into(),
        detail: Some(detail.clone()),
    };
    // The relay itself: carrying traffic, idle on standby, or failing a
    // request (asked to relay and not relaying).
    let (relay_state, relay_summary) = if relaying && o.command_ready {
        (LinkHealthState::Fresh, "telemetry ↓ + commands ↑")
    } else if relaying {
        (LinkHealthState::Fresh, "telemetry ↓ only")
    } else if o.relay_requested {
        (LinkHealthState::Lost, "requested, not relaying")
    } else {
        (LinkHealthState::Idle, "standby")
    };
    let relay = NetworkLinkHealth {
        id: "rrls_relay".into(),
        label: "RRLS relay".into(),
        state: relay_state,
        age_ms: None,
        stale_after_ms: None,
        lost_after_ms: None,
        summary: relay_summary.into(),
        detail: Some(detail),
    };
    [link, relay]
}

/// Every link entry, in a fixed order: `fill`, `av_bay`, `rrls`, `rrls_relay`.
pub(crate) fn project(boards: &BoardStatusMsg, rrls: &Rrls) -> Vec<NetworkLinkHealth> {
    let [link, relay] = rrls_links(rrls);
    vec![
        board_link("fill", "Fill system", &FILL, boards, None),
        board_link("av_bay", "AV bay", &AV_BAY, boards, av_bay_path(rrls)),
        link,
        relay,
    ]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::types::BoardStatusEntry;

    pub(crate) fn boards(ages: &[(Board, Option<u64>)]) -> BoardStatusMsg {
        BoardStatusMsg {
            boards: Board::ALL
                .iter()
                .map(|board| {
                    let age_ms = ages
                        .iter()
                        .find(|(b, _)| b == board)
                        .and_then(|(_, age)| *age);
                    BoardStatusEntry {
                        board: *board,
                        board_label: board.as_str().into(),
                        sender_id: board.sender_id().into(),
                        seen: age_ms.is_some_and(|a| a <= LOST_AFTER_MS),
                        packet_count: 0,
                        last_seen_ms: None,
                        age_ms,
                    }
                })
                .collect(),
        }
    }

    pub(crate) fn observation() -> TopologyObservation {
        TopologyObservation {
            peer_age_ms: Some(1_000),
            direct_age_ms: Some(200),
            relaying: false,
            command_ready: false,
            relay_requested: false,
            relay_change: None,
        }
    }

    fn find<'a>(links: &'a [NetworkLinkHealth], id: &str) -> &'a NetworkLinkHealth {
        links.iter().find(|l| l.id == id).unwrap()
    }

    #[test]
    fn board_links_are_fresh_stale_or_lost_by_their_newest_board() {
        let status = boards(&[
            (Board::GatewayBoard, Some(200)),
            (Board::ValveBoard, Some(400)),
            (Board::ActuatorBoard, Some(300)),
            (Board::DaqBoard, Some(31_000)),
            (Board::FlightComputer, Some(5_000)),
            (Board::RFBoard, Some(6_000)),
        ]);
        let links = project(&status, &Rrls::Primary(observation()));
        let fill = find(&links, "fill");
        assert_eq!(fill.state, LinkHealthState::Fresh);
        assert_eq!(fill.age_ms, Some(200));
        assert_eq!(fill.summary, "3/4 boards");
        assert!(
            fill.detail
                .as_deref()
                .unwrap()
                .contains("DAQ heard 31.0 s ago")
        );
        let av = find(&links, "av_bay");
        assert_eq!(av.state, LinkHealthState::Stale);
        assert_eq!(av.summary, "0/3 boards");
        assert!(av.detail.as_deref().unwrap().contains("PB never heard"));

        let lost = project(
            &boards(&[(Board::FlightComputer, Some(LOST_AFTER_MS + 1))]),
            &Rrls::NotFitted,
        );
        assert_eq!(find(&lost, "av_bay").state, LinkHealthState::Lost);
        assert_eq!(find(&lost, "av_bay").summary, "0/3 boards");
        assert_eq!(find(&lost, "fill").state, LinkHealthState::Lost);
        assert_eq!(find(&lost, "fill").summary, "never heard");
        let all = project(
            &boards(&[
                (Board::FlightComputer, Some(10)),
                (Board::RFBoard, Some(10)),
                (Board::PowerBoard, Some(10)),
            ]),
            &Rrls::NotFitted,
        );
        assert_eq!(find(&all, "av_bay").summary, "3/3 boards");
        let relayed = Rrls::Primary(TopologyObservation {
            relaying: true,
            ..observation()
        });
        let all = project(
            &boards(&[
                (Board::FlightComputer, Some(10)),
                (Board::RFBoard, Some(10)),
            ]),
            &relayed,
        );
        assert_eq!(find(&all, "av_bay").summary, "2/3 boards · via RRLS");
        assert!(
            find(&all, "av_bay")
                .detail
                .as_deref()
                .unwrap()
                .contains("PB never heard")
        );
    }

    #[test]
    fn rrls_links_follow_the_recovery_radio() {
        let status = boards(&[]);
        let mut o = observation();
        let links = project(&status, &Rrls::Primary(o.clone()));
        assert_eq!(find(&links, "rrls").state, LinkHealthState::Fresh);
        assert_eq!(find(&links, "rrls").summary, "standby (direct radio)");
        assert_eq!(find(&links, "rrls_relay").state, LinkHealthState::Idle);

        o.relaying = true;
        o.command_ready = true;
        o.relay_requested = true;
        o.direct_age_ms = None;
        let links = project(&status, &Rrls::Primary(o.clone()));
        assert_eq!(find(&links, "rrls").summary, "relaying both ways");
        let relay = find(&links, "rrls_relay");
        assert_eq!(relay.state, LinkHealthState::Fresh);
        assert_eq!(relay.summary, "telemetry ↓ + commands ↑");
        assert!(
            relay
                .detail
                .as_deref()
                .unwrap()
                .contains("relay requested and active")
        );

        o.command_ready = false;
        let links = project(&status, &Rrls::Primary(o.clone()));
        assert_eq!(find(&links, "rrls_relay").summary, "telemetry ↓ only");
        assert_eq!(find(&links, "rrls").summary, "relaying downlink only");

        o.relaying = false;
        o.peer_age_ms = Some(RRLS_STALE_AFTER_MS + 1);
        let links = project(&status, &Rrls::Primary(o.clone()));
        assert_eq!(find(&links, "rrls").state, LinkHealthState::Stale);
        assert_eq!(find(&links, "rrls").summary, "not relaying (requested)");
        assert_eq!(find(&links, "rrls_relay").state, LinkHealthState::Lost);

        o.peer_age_ms = Some(crate::rrls_topology::OFFLINE_AFTER_MS);
        let links = project(&status, &Rrls::Primary(o.clone()));
        assert_eq!(find(&links, "rrls").state, LinkHealthState::Lost);
        assert_eq!(find(&links, "rrls").summary, "not heard");

        for (rrls, why) in [
            (Rrls::NotFitted, "no recovery radio on this station"),
            (Rrls::ThisStation, "this station is the RRLS"),
        ] {
            let links = project(&status, &rrls);
            for id in ["rrls", "rrls_relay"] {
                assert_eq!(find(&links, id).state, LinkHealthState::Unknown);
                assert_eq!(find(&links, id).summary, why);
            }
        }
    }
}
