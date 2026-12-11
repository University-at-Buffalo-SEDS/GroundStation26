//! `AppState`: board presence, status broadcasts and the network topology snapshot.

use super::*;

impl AppState {
    pub(crate) fn layout_expected_boards(&self) -> std::collections::HashSet<Board> {
        let configured = crate::layout::load_layout()
            .ok()
            .map(|layout| {
                layout
                    .network_tab
                    .expected_boards
                    .into_iter()
                    .filter_map(|sender_id| Board::from_sender_id(sender_id.trim()))
                    .collect::<std::collections::HashSet<_>>()
            })
            .unwrap_or_default();
        if configured.is_empty() {
            Board::ALL
                .iter()
                .copied()
                .filter(|board| *board != Board::GroundStation)
                .collect()
        } else {
            configured
        }
    }
    /// Procedure-only liveness: explicit firmware models use actual virtual
    /// packet receipt. UI board health and ordinary deployments keep wall age.
    pub(crate) fn operational_board_recent(&self, board: Board, maximum_age_ms: u64) -> bool {
        if let Some(now) = crate::simulation_clock_ms() {
            return self
                .board_status
                .lock()
                .unwrap()
                .get(&board)
                .and_then(|status| status.last_seen_model_ms)
                .is_some_and(|seen| now >= seen && now - seen <= maximum_age_ms);
        }
        self.board_status_snapshot(crate::telemetry_task::get_current_timestamp_ms())
            .boards
            .iter()
            .any(|status| {
                status.board == board && status.age_ms.is_some_and(|age| age <= maximum_age_ms)
            })
    }
    /// Updates heartbeat tracking for a board after a packet arrives from that sender.
    pub fn mark_board_seen(&self, sender: &str, timestamp_ms: u64) {
        self.mark_board_seen_at(
            sender,
            timestamp_ms,
            std::time::Instant::now(),
            crate::simulation_clock_ms(),
        );
    }
    /// The network health name of a packet sender: the board's sender id, or
    /// the hostname of a compact `@addr:` sender.
    pub(crate) fn health_sender_id(&self, sender: &str) -> String {
        if let Some(board) = self.board_from_network_sender(sender) {
            return board.sender_id().to_string();
        }
        sender
            .strip_prefix("@addr:")
            .and_then(|address| address.parse::<u32>().ok())
            .and_then(|address| self.topology_router.get()?.resolve_address(address))
            .map_or_else(
                || sender.to_string(),
                |address| address.hostname.to_string(),
            )
    }
    /// Ingress captures retain their arrival clocks across probe/lock delays.
    pub(crate) fn mark_board_seen_at(
        &self,
        sender: &str,
        timestamp_ms: u64,
        received_at: std::time::Instant,
        simulation_ms: Option<u64>,
    ) {
        let board = self.board_from_network_sender(sender);
        let Some(board) = board else {
            self.network_health.lock().unwrap().observe(
                &self.health_sender_id(sender),
                received_at,
                timestamp_ms,
            );
            return;
        };
        let mut map = self.board_status.lock().unwrap();
        let mut force_broadcast = false;
        if let Some(status) = map.get_mut(&board) {
            let advances = status.accepts_packet_at(received_at, simulation_ms);
            if advances || status.packet_count != 0 {
                status.packet_count = status.packet_count.saturating_add(1);
            }
            if !advances {
                // Count an older valid packet without replacing newer contact,
                // EMA or warning evidence. Never freshen it to processing time.
                return;
            }
            status.last_seen_model_ms = simulation_ms;
            if let Some(last_seen) = status.last_seen_ms {
                let observed_ms = timestamp_ms.max(last_seen);
                let gap_ms = observed_ms.saturating_sub(last_seen);
                let ema = status
                    .ema_gap_ms
                    .map(|prev| ((prev * 7) + gap_ms) / 8)
                    .unwrap_or(gap_ms);
                status.ema_gap_ms = Some(ema.clamp(10, 60_000));
                status.last_seen_ms = Some(observed_ms);
            } else {
                status.last_seen_ms = Some(timestamp_ms);
                force_broadcast = true;
            }
            status.last_seen_instant = Some(received_at);
            status.warned = false;
        }
        drop(map);
        self.network_health
            .lock()
            .unwrap()
            .observe(board.sender_id(), received_at, timestamp_ms);
        self.broadcast_board_status_snapshot(timestamp_ms, force_broadcast);
    }
    /// Discovery proves liveness only for the actual announcer, at its observed
    /// age. Nested topology nodes/connections are cached reachability, not new
    /// traffic from those boards. Never refresh a leaf from its gateway's ping.
    pub fn mark_discovered_relays_seen(&self) {
        if crate::runtime_mode::is_test_fire() {
            return;
        }
        let now_ms = telemetry_task::get_current_timestamp_ms();
        let now = std::time::Instant::now();
        let Some(router) = self.topology_router.get() else {
            return;
        };
        let snapshot = router.export_topology();
        let mut force_broadcast = false;
        let mut map = self.board_status.lock().unwrap();
        for route in &snapshot.routes {
            for announcer in &route.announcers {
                let Some(board) = Board::from_sender_id(canonical_sender_id(&announcer.sender_id))
                else {
                    continue;
                };
                if board == Board::GroundStation {
                    continue;
                }
                let Some(status) = map.get_mut(&board) else {
                    continue;
                };
                force_broadcast |= status.last_seen_ms.is_none();
                let observed_ms = now_ms.saturating_sub(announcer.age_ms);
                status.last_seen_ms = Some(
                    status
                        .last_seen_ms
                        .filter(|existing| *existing <= now_ms)
                        .map_or(observed_ms, |existing| existing.max(observed_ms)),
                );
                status.observe_route_age(now, announcer.age_ms);
                if announcer.age_ms <= BOARD_SEEN_TIMEOUT_MS {
                    status.warned = false;
                }
            }
        }
        drop(map);
        // Exporting cached topology is not a packet reception.
        self.broadcast_board_status_snapshot(now_ms, force_broadcast);
    }
    pub(super) fn broadcast_board_status_snapshot(&self, now_ms: u64, force: bool) {
        let last_sent_ms = self.last_board_status_broadcast_ms.load(Ordering::Relaxed);
        if !force
            && last_sent_ms != 0
            && now_ms.saturating_sub(last_sent_ms) < BOARD_STATUS_BROADCAST_MIN_INTERVAL_MS
        {
            return;
        }
        self.last_board_status_broadcast_ms
            .store(now_ms, Ordering::Relaxed);
        let _ = self
            .board_status_tx
            .send(self.board_status_snapshot(now_ms));
    }
    /// Returns whether a board should be required for startup/state gating in the current mode.
    /// In HITL only boards present on the network are required.
    pub fn board_required_for_progression(&self, board: Board) -> bool {
        if !crate::runtime_mode::is_hitl_or_test_fire() {
            return self.layout_expected_boards().contains(&board);
        }
        if crate::runtime_mode::is_test_fire() {
            return matches!(
                board,
                Board::ValveBoard | Board::GatewayBoard | Board::ActuatorBoard
            ) || (board == Board::DaqBoard
                && (!crate::runtime_mode::is_hitl() || self.board_state_proof_enforced()));
        }

        if !self.layout_expected_boards().contains(&board) {
            return false;
        }
        let av_link_up = self.av_bay_comms_connected.load(Ordering::Relaxed);
        let fill_link_up = self.fill_comms_connected.load(Ordering::Relaxed);
        if !av_link_up
            && matches!(
                board,
                Board::FlightComputer | Board::RFBoard | Board::PowerBoard | Board::DaqBoard
            )
        {
            return false;
        }
        if !fill_link_up
            && matches!(
                board,
                Board::ValveBoard | Board::ActuatorBoard | Board::GatewayBoard
            )
        {
            return false;
        }
        // HITL runs with whichever boards are on the bench: a board that is
        // not on the network (not heard within the presence window) never
        // holds a step. Only a board that actually reports Abort stops it.
        crate::board_abort::BOARDS
            .iter()
            .position(|b| *b == board)
            .is_some_and(|i| crate::board_abort::present_mask(self) & (1 << i) != 0)
    }
    /// Returns whether every board required for the current operating mode has been observed.
    pub fn all_required_boards_seen(&self) -> bool {
        // Decide the required set first: it may read board presence itself.
        let required = Board::ALL
            .iter()
            .copied()
            .filter(|board| self.board_required_for_progression(*board))
            .collect::<Vec<_>>();
        let map = self.board_status.lock().unwrap();
        required.iter().all(|board| {
            map.get(board)
                .and_then(|status| status.last_seen_ms)
                .is_some()
        })
    }
    /// Builds the board-health payload sent to the dashboard.
    pub fn board_status_snapshot(&self, now_ms: u64) -> BoardStatusMsg {
        self.board_status_snapshot_filtered(now_ms, true)
    }
    pub(super) fn board_status_snapshot_filtered(
        &self,
        now_ms: u64,
        filter_for_mode: bool,
    ) -> BoardStatusMsg {
        let map = self.board_status.lock().unwrap();
        let visible_boards: Vec<Board> = if filter_for_mode && crate::runtime_mode::is_test_fire() {
            vec![
                Board::ValveBoard,
                Board::GatewayBoard,
                Board::ActuatorBoard,
                Board::DaqBoard,
            ]
        } else {
            Board::ALL.to_vec()
        };
        let mut boards = Vec::with_capacity(visible_boards.len());

        for board in visible_boards {
            let status = map.get(&board);
            let last_seen_ms = status.and_then(|s| s.last_seen_ms);
            let packet_count = status.map(|s| s.packet_count).unwrap_or(0);
            let age_ms = status
                .and_then(|s| s.last_seen_instant.as_ref())
                .map(|instant| instant.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
                .or_else(|| last_seen_ms.map(|ts| now_ms.saturating_sub(ts)));
            let seen = age_ms.is_some_and(|age| age <= BOARD_SEEN_TIMEOUT_MS);

            boards.push(BoardStatusEntry {
                board,
                board_label: board.as_str().to_string(),
                sender_id: board.sender_id().to_string(),
                seen,
                packet_count,
                last_seen_ms,
                age_ms,
            });
        }

        let mut out = BoardStatusMsg { boards };
        crate::primary_mirror::project_board_status(self, &mut out, now_ms);
        out
    }
    /// Projects the topology and traffic counters reported by SEDSnet into the dashboard graph.
    pub fn network_topology_snapshot(&self, now_ms: u64) -> NetworkTopologyMsg {
        let simulated = crate::flight_sim::sim_mode_enabled();
        let Some(router) = self.topology_router.get() else {
            let mut out = NetworkTopologyMsg {
                station_time: crate::telemetry_task::station_time_status(),
                generated_ms: now_ms,
                simulated,
                nodes: Vec::new(),
                links: Vec::new(),
                traffic: None,
                link_health: Vec::new(),
                health: {
                    let mut rows = self.network_health.lock().unwrap().snapshot(
                        std::time::Instant::now(),
                        crate::runtime_mode::is_test_fire(),
                    );
                    crate::host_temperature::append_local(&mut rows, now_ms, simulated);
                    crate::fc_estimator::project_network_health(self, &mut rows);
                    rows
                },
            };
            crate::primary_mirror::project_topology(self, &mut out);
            out.link_health = crate::link_health::project(
                &self.board_status_snapshot_filtered(now_ms, false),
                &crate::link_health::Rrls::current(),
            );
            return out;
        };
        let exported = router.export_topology();
        let health = {
            let mut tracker = self.network_health.lock().unwrap();
            let now = std::time::Instant::now();
            for route in &exported.routes {
                for announcer in &route.announcers {
                    tracker.announcement(
                        &announcer.sender_id,
                        &route.side_name,
                        announcer.last_seen_ms,
                        announcer.age_ms,
                        now,
                        now_ms,
                    );
                    for node in &announcer.routers {
                        tracker.membership(&node.sender_id, &route.side_name);
                    }
                }
            }
            let mut rows = tracker.snapshot(now, crate::runtime_mode::is_test_fire());
            drop(tracker);
            crate::host_temperature::append_local(&mut rows, now_ms, simulated);
            crate::fc_estimator::project_network_health(self, &mut rows);
            rows
        };
        let mut traffic_sampler = self.network_traffic.lock().unwrap();
        let runtime = router.export_runtime_stats();
        let traffic = traffic_sampler.sample(std::time::Instant::now(), &runtime.sides);
        drop(traffic_sampler);
        let local_sender = router.sender().to_string();
        // Hiding av-bay cards in Test Fire must not hide their live ages from
        // topology, or cached discovery can incorrectly keep them online.
        let board_status = self.board_status_snapshot_filtered(now_ms, false);
        let node_timing = |sender_id: &str| {
            if sender_id == local_sender {
                return (Some(now_ms), Some(0));
            }
            Board::from_sender_id(canonical_sender_id(sender_id))
                .and_then(|board| {
                    board_status
                        .boards
                        .iter()
                        .find(|entry| entry.board == board)
                })
                .map(|entry| (entry.last_seen_ms, entry.age_ms))
                .unwrap_or((None, None))
        };
        let node_status = |sender_id: &str| {
            if sender_id == local_sender {
                return if simulated {
                    NetworkTopologyStatus::Simulated
                } else {
                    NetworkTopologyStatus::Online
                };
            }
            match Board::from_sender_id(canonical_sender_id(sender_id)).and_then(|board| {
                board_status
                    .boards
                    .iter()
                    .find(|entry| entry.board == board)
            }) {
                Some(entry) if !entry.seen => NetworkTopologyStatus::Offline,
                _ if simulated => NetworkTopologyStatus::Simulated,
                _ => NetworkTopologyStatus::Online,
            }
        };
        let local_stats = NetworkTopologyStats {
            packets_sent: runtime.sides.iter().map(|side| side.tx_packets).sum(),
            packets_received: runtime.sides.iter().map(|side| side.rx_packets).sum(),
            bytes_sent: runtime.sides.iter().map(|side| side.tx_bytes).sum(),
            bytes_received: runtime.sides.iter().map(|side| side.rx_bytes).sum(),
        };
        let node_id = |sender_id: &str| {
            format!(
                "board_{}",
                sender_id
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() {
                        ch.to_ascii_lowercase()
                    } else {
                        '_'
                    })
                    .collect::<String>()
            )
        };
        let mut nodes = exported
            .routers
            .iter()
            .map(|board| {
                let is_local = board.sender_id == local_sender;
                let stats = if is_local {
                    Some(local_stats)
                } else {
                    /* A nested board does not own the GroundStation-facing
                     * relay side, so SEDSNet side counters would attribute the
                     * gateway/RF aggregate to every board on that side. Report
                     * the canonical per-board observations instead. */
                    board_status
                        .boards
                        .iter()
                        .find(|entry| entry.sender_id == board.sender_id)
                        .map(|entry| NetworkTopologyStats {
                            packets_sent: 0,
                            packets_received: entry.packet_count,
                            bytes_sent: 0,
                            bytes_received: 0,
                        })
                };
                let label = Board::from_sender_id(&board.sender_id)
                    .map(|known| known.as_str().to_string())
                    .unwrap_or_else(|| board.sender_id.clone());
                let mut endpoints = board
                    .reachable_endpoints
                    .iter()
                    .map(|endpoint| endpoint.as_str().to_string())
                    .collect::<Vec<_>>();
                endpoints.sort();
                endpoints.dedup();
                NetworkTopologyNode {
                    id: node_id(&board.sender_id),
                    label: if is_local && board.sender_id == "RRLS" {
                        "RRLS".to_string()
                    } else if is_local {
                        "Ground Station Router".to_string()
                    } else {
                        label
                    },
                    kind: if is_local {
                        NetworkTopologyNodeKind::Router
                    } else {
                        NetworkTopologyNodeKind::Board
                    },
                    status: node_status(&board.sender_id),
                    group: if is_local { "local" } else { "board" }.to_string(),
                    sender_id: Some(board.sender_id.clone()),
                    last_seen_ms: node_timing(&board.sender_id).0,
                    age_ms: node_timing(&board.sender_id).1,
                    endpoints,
                    show_in_details: true,
                    detail: stats.map(|stats| {
                        format!(
                            "Network traffic: {} tx / {} rx packets | {} tx / {} rx bytes",
                            stats.packets_sent,
                            stats.packets_received,
                            stats.bytes_sent,
                            stats.bytes_received,
                        )
                    }),
                    stats,
                }
            })
            .collect::<Vec<_>>();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut links = exported
            .links
            .iter()
            .map(|link| {
                let source_status = node_status(&link.source);
                let target_status = node_status(&link.target);
                NetworkTopologyLink {
                    source: node_id(&link.source),
                    target: node_id(&link.target),
                    label: Some("network".to_string()),
                    status: if source_status == NetworkTopologyStatus::Offline
                        || target_status == NetworkTopologyStatus::Offline
                    {
                        NetworkTopologyStatus::Offline
                    } else if simulated {
                        NetworkTopologyStatus::Simulated
                    } else {
                        NetworkTopologyStatus::Online
                    },
                }
            })
            .collect::<Vec<_>>();
        links.sort_by(|a, b| (&a.source, &a.target).cmp(&(&b.source, &b.target)));
        links.dedup_by(|a, b| a.source == b.source && a.target == b.target);

        // Keep the graph structurally complete when a memory-constrained
        // bridge exports only a connection name for a downstream router.
        // SEDSNet uses that stable name to resolve compact application/ACK
        // senders, and the UI should represent the same discovered node.
        let referenced_sender_ids = exported
            .links
            .iter()
            .flat_map(|link| [&link.source, &link.target])
            .cloned()
            .collect::<Vec<_>>();
        for sender_id in referenced_sender_ids {
            let id = node_id(&sender_id);
            if nodes.iter().any(|node| node.id == id) {
                continue;
            }
            let label = Board::from_sender_id(canonical_sender_id(&sender_id))
                .map(|known| known.as_str().to_string())
                .unwrap_or_else(|| sender_id.clone());
            nodes.push(NetworkTopologyNode {
                id,
                label,
                kind: NetworkTopologyNodeKind::Board,
                status: node_status(&sender_id),
                group: "board".to_string(),
                last_seen_ms: node_timing(&sender_id).0,
                age_ms: node_timing(&sender_id).1,
                sender_id: Some(sender_id),
                endpoints: Vec::new(),
                show_in_details: true,
                detail: None,
                stats: None,
            });
        }
        if let Some(observation) = crate::rrls::topology_observation() {
            crate::rrls_topology::project(&mut nodes, &mut links, now_ms, observation);
        }
        nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut out = NetworkTopologyMsg {
            station_time: crate::telemetry_task::station_time_status(),
            generated_ms: now_ms,
            simulated,
            nodes,
            links,
            traffic: Some(traffic),
            health,
            link_health: Vec::new(),
        };
        crate::primary_mirror::project_topology(self, &mut out);
        out.link_health =
            crate::link_health::project(&board_status, &crate::link_health::Rrls::current());
        out
    }
}
