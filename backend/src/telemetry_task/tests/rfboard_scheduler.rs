//! A modelled RF-board scheduler driving web button commands.

use super::*;

pub(super) type SchedulerObservations = Arc<Mutex<Vec<(u8, bool)>>>;
pub(super) type InjectedRadioTx = (mpsc::UnboundedSender<(u8, Vec<u8>)>, Vec<u8>);
pub(super) struct TestRadioComms {
    pub(super) sent: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(super) scheduler_status: Option<SchedulerObservations>,
    pub(super) windows: VecDeque<crate::comms::RadioWindowUpdate>,
    pub(super) inject_tx_on_recv: Option<InjectedRadioTx>,
    pub(super) fail_sends: usize,
}
impl CommsDevice for TestRadioComms {
    fn recv_packet(
        &mut self,
        _router: &Router,
        _packet_tap: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }

    fn send_data(
        &mut self,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.fail_sends > 0 {
            self.fail_sends -= 1;
            return Err("injected radio send failure".into());
        }
        self.sent
            .lock()
            .expect("failed to lock sent radio payloads")
            .push(payload.to_vec());
        Ok(())
    }

    fn set_side_id(&mut self, _side_id: RouterSideId) {}

    fn recv_serialized_packets_with_budget(
        &mut self,
        _packet_sink: &mut dyn FnMut(Vec<u8>),
        _timeout: Duration,
        _max_packets: usize,
    ) -> sedsnet::TelemetryResult<()> {
        if let Some((tx, payload)) = self.inject_tx_on_recv.take() {
            tx.send((0, payload))
                .expect("failed to inject radio worker tx during recv");
        }
        Ok(())
    }

    fn take_radio_window_update(&mut self) -> Option<crate::comms::RadioWindowUpdate> {
        self.windows.pop_front()
    }

    fn send_radio_scheduler_status(
        &mut self,
        seq: u8,
        has_more: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let Some(status) = &self.scheduler_status {
            status
                .lock()
                .expect("failed to lock scheduler statuses")
                .push((seq, has_more));
        }
        Ok(())
    }
}
pub(super) const RFBOARD_SCHED_DOWNLINK: u8 = 0;
pub(super) const RFBOARD_SCHED_UPLINK: u8 = 1;
pub(super) const RFBOARD_SCHED_FLAG_HAS_MORE: u8 = 0x01;
pub(super) const RFBOARD_SCHED_FLAG_YIELD: u8 = 0x02;
pub(super) const RFBOARD_SCHED_BURST_MESSAGES: usize = 5;
pub(super) const RFBOARD_SCHED_DOWNLINK_TIMEOUT_MS: u64 = 300;
pub(super) const RFBOARD_SCHED_UPLINK_TIMEOUT_MS: u64 = 4000;
pub(super) const RFBOARD_SCHED_IDLE_UPLINK_POLL_MS: u64 = 50;
pub(super) const RFBOARD_SCHED_GRANT_RETRY_MS: u64 = 50;
pub(super) const RFBOARD_SCHED_GRANT_REANNOUNCE_MS: u64 = 5000;
pub(super) const RFBOARD_SCHED_TURNAROUND_MS: u64 = 75;
pub(super) const RFBOARD_SCHED_UPLINK_TO_DOWNLINK_TURNAROUND_MS: u64 = 150;
pub(super) const RFBOARD_SCHED_GS_TX_TURNAROUND_MS: u64 = 600;
pub(super) struct RfBoardScheduler {
    pub(super) radio_turn: u8,
    pub(super) radio_turn_seq: u8,
    pub(super) radio_turn_sent: usize,
    pub(super) radio_turn_grant_sent: bool,
    pub(super) radio_turn_started_ms: u64,
    pub(super) next_control_retry_ms: u64,
    pub(super) next_grant_reannounce_ms: u64,
    pub(super) next_idle_uplink_poll_ms: u64,
    pub(super) now_ms: u64,
    pub(super) started_at: std::time::Instant,
    pub(super) gs_seq: u8,
    pub(super) gs_flags: u8,
    pub(super) gs_seen: bool,
}
impl RfBoardScheduler {
    pub(super) fn new() -> Self {
        Self {
            radio_turn: RFBOARD_SCHED_DOWNLINK,
            radio_turn_seq: 0,
            radio_turn_sent: 0,
            radio_turn_grant_sent: false,
            radio_turn_started_ms: 0,
            next_control_retry_ms: 0,
            next_grant_reannounce_ms: 0,
            next_idle_uplink_poll_ms: 0,
            now_ms: 0,
            started_at: std::time::Instant::now(),
            gs_seq: 0,
            gs_flags: 0,
            gs_seen: false,
        }
    }

    pub(super) fn handle_ground_station_status(&mut self, seq: u8, has_more: bool) {
        self.gs_seq = seq;
        self.gs_flags = RFBOARD_SCHED_FLAG_YIELD
            | if has_more {
                RFBOARD_SCHED_FLAG_HAS_MORE
            } else {
                0
            };
        self.gs_seen = true;
    }

    pub(super) fn step(
        &mut self,
        rf_tx_queue: &mut VecDeque<Vec<u8>>,
        updates: &mut VecDeque<crate::comms::RadioWindowUpdate>,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        max_packets: usize,
    ) {
        self.now_ms = self.started_at.elapsed().as_millis().max(1) as u64;

        // Copied from rfboard26/Core/Src/telemetry_thread.c:
        // emit an initial downlink grant, alternate downlink/uplink turns,
        // retry/reannounce grants, and leave uplink when GS yields or times out.
        if self.radio_turn_started_ms == 0 {
            self.radio_turn_started_ms = self.now_ms;
            self.radio_turn_seq = self.radio_turn_seq.wrapping_add(1);
            if self.emit_radio_grant(rf_tx_queue, updates) {
                self.radio_turn_grant_sent = true;
                self.next_grant_reannounce_ms = self.now_ms + RFBOARD_SCHED_GRANT_REANNOUNCE_MS;
            } else {
                self.radio_turn_grant_sent = false;
                self.next_control_retry_ms = self.now_ms + RFBOARD_SCHED_GRANT_RETRY_MS;
            }
        }

        if self.radio_turn == RFBOARD_SCHED_DOWNLINK {
            let downlink_timeout = self.now_ms.saturating_sub(self.radio_turn_started_ms)
                >= RFBOARD_SCHED_DOWNLINK_TIMEOUT_MS;
            if self.radio_turn_sent >= RFBOARD_SCHED_BURST_MESSAGES
                || downlink_timeout
                || (rf_tx_queue.is_empty() && self.now_ms >= self.next_idle_uplink_poll_ms)
            {
                self.radio_turn = RFBOARD_SCHED_UPLINK;
                self.radio_turn_sent = 0;
                self.radio_turn_seq = self.radio_turn_seq.wrapping_add(1);
                self.radio_turn_grant_sent = false;
                self.radio_turn_started_ms = self.now_ms;
                self.next_control_retry_ms = self.now_ms + RFBOARD_SCHED_TURNAROUND_MS;
                self.next_grant_reannounce_ms =
                    self.now_ms + RFBOARD_SCHED_TURNAROUND_MS + RFBOARD_SCHED_GRANT_REANNOUNCE_MS;
                self.next_idle_uplink_poll_ms = self.now_ms + RFBOARD_SCHED_IDLE_UPLINK_POLL_MS;
                self.gs_seen = false;
            } else if self.radio_turn_grant_sent
                && max_packets > 0
                && let Some(payload) = rf_tx_queue.pop_front()
            {
                packet_sink(payload);
                self.radio_turn_sent += 1;
            }
        } else {
            let gs_done = self.gs_seen
                && self.gs_seq == self.radio_turn_seq
                && (self.gs_flags & RFBOARD_SCHED_FLAG_YIELD) != 0;
            let uplink_timeout = self.now_ms.saturating_sub(self.radio_turn_started_ms)
                >= RFBOARD_SCHED_UPLINK_TIMEOUT_MS;
            if gs_done || uplink_timeout {
                self.radio_turn = RFBOARD_SCHED_DOWNLINK;
                self.radio_turn_sent = 0;
                self.radio_turn_seq = self.radio_turn_seq.wrapping_add(1);
                self.radio_turn_grant_sent = false;
                self.radio_turn_started_ms = self.now_ms;
                self.next_control_retry_ms =
                    self.now_ms + RFBOARD_SCHED_UPLINK_TO_DOWNLINK_TURNAROUND_MS;
                self.next_grant_reannounce_ms = self.now_ms
                    + RFBOARD_SCHED_UPLINK_TO_DOWNLINK_TURNAROUND_MS
                    + RFBOARD_SCHED_GRANT_REANNOUNCE_MS;
                self.gs_seen = false;
            }
        }

        if !self.radio_turn_grant_sent && self.now_ms >= self.next_control_retry_ms {
            if self.emit_radio_grant(rf_tx_queue, updates) {
                self.radio_turn_grant_sent = true;
                self.next_grant_reannounce_ms = self.now_ms + RFBOARD_SCHED_GRANT_REANNOUNCE_MS;
            } else {
                self.radio_turn_grant_sent = false;
                self.next_control_retry_ms = self.now_ms + RFBOARD_SCHED_GRANT_RETRY_MS;
            }
        } else if self.radio_turn_grant_sent
            && self.now_ms >= self.next_grant_reannounce_ms
            && (self.radio_turn == RFBOARD_SCHED_UPLINK
                || (self.radio_turn == RFBOARD_SCHED_DOWNLINK && rf_tx_queue.is_empty()))
        {
            if self.emit_radio_grant(rf_tx_queue, updates) {
                self.next_grant_reannounce_ms = self.now_ms + RFBOARD_SCHED_GRANT_REANNOUNCE_MS;
            } else {
                self.next_grant_reannounce_ms = self.now_ms + RFBOARD_SCHED_GRANT_RETRY_MS;
            }
        }
    }

    pub(super) fn emit_radio_grant(
        &self,
        rf_tx_queue: &VecDeque<Vec<u8>>,
        updates: &mut VecDeque<crate::comms::RadioWindowUpdate>,
    ) -> bool {
        let _flags = if rf_tx_queue.is_empty() {
            0
        } else {
            RFBOARD_SCHED_FLAG_HAS_MORE
        };
        updates.push_back(crate::comms::RadioWindowUpdate {
            kind: if self.radio_turn == RFBOARD_SCHED_UPLINK {
                crate::comms::RadioWindowKind::UplinkOpen
            } else {
                crate::comms::RadioWindowKind::DownlinkOpen
            },
            seq: self.radio_turn_seq,
            credit: RFBOARD_SCHED_BURST_MESSAGES,
            turnaround_ms: RFBOARD_SCHED_GS_TX_TURNAROUND_MS,
            received_at: std::time::Instant::now(),
        });
        true
    }
}
pub(super) struct RfBoardSchedulerComms {
    pub(super) sent_from_ground: Arc<Mutex<Vec<Vec<u8>>>>,
    pub(super) ground_tx_turns: Arc<Mutex<Vec<u8>>>,
    pub(super) scheduler_status: Arc<Mutex<Vec<(u8, bool)>>>,
    pub(super) rf_tx_queue: VecDeque<Vec<u8>>,
    pub(super) updates: VecDeque<crate::comms::RadioWindowUpdate>,
    pub(super) scheduler: RfBoardScheduler,
}
impl CommsDevice for RfBoardSchedulerComms {
    fn recv_packet(
        &mut self,
        _router: &Router,
        _packet_tap: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }

    fn send_data(
        &mut self,
        payload: &[u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.sent_from_ground
            .lock()
            .expect("failed to lock ground tx packets")
            .push(payload.to_vec());
        self.ground_tx_turns
            .lock()
            .expect("failed to lock ground tx turns")
            .push(self.scheduler.radio_turn);
        Ok(())
    }

    fn set_side_id(&mut self, _side_id: RouterSideId) {}

    fn recv_serialized_packets_with_budget(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        _timeout: Duration,
        max_packets: usize,
    ) -> sedsnet::TelemetryResult<()> {
        self.scheduler.step(
            &mut self.rf_tx_queue,
            &mut self.updates,
            packet_sink,
            max_packets,
        );
        Ok(())
    }

    fn take_radio_window_update(&mut self) -> Option<crate::comms::RadioWindowUpdate> {
        self.updates.pop_front()
    }

    fn send_radio_scheduler_status(
        &mut self,
        seq: u8,
        has_more: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.scheduler.handle_ground_station_status(seq, has_more);
        self.scheduler_status
            .lock()
            .expect("failed to lock scheduler statuses")
            .push((seq, has_more));
        Ok(())
    }
}
#[tokio::test]
async fn rfboard_scheduler_drives_web_button_command_and_rf_data_paths() {
    let (db_tx, db_rx) = mpsc::channel(32);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let mut policy = state.action_policy_snapshot();
    for control in policy.controls.iter_mut() {
        if control.cmd == "Postinit" {
            control.enabled = true;
        }
    }
    state.set_action_policy(policy);
    let mut ws_rx = state.ws_tx.subscribe();

    let handler_state = state.clone();
    let ground_station_handler = sedsnet::router::EndpointHandler::new_packet_handler(
        crate::telemetry_schema::endpoint("GROUND_STATION"),
        move |pkt: &Packet| {
            handler_state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
            handler_state.mark_packet_received(get_current_timestamp_ms());
            let ingress_generation = crate::gse::automatic_generation(&handler_state);
            handler_state.ring_buffer.lock().unwrap().push(
                crate::ring_buffer::ReceivedPacket::Telemetry {
                    packet: pkt.clone(),
                    ingress_generation,
                },
            );
            Ok(())
        },
    );
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([
        ground_station_handler,
    ])));
    let (radio_tx, radio_rx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
    let side_id = {
        let radio_tx = radio_tx.clone();
        router.add_side_packed_with_priority_and_options(
            "rocket_comms",
            move |bytes, priority| {
                radio_tx
                    .send((priority, bytes.to_vec()))
                    .map_err(|_| sedsnet::TelemetryError::HandlerError("radio tx closed"))?;
                Ok(())
            },
            sedsnet::router::RouterSideOptions {
                // Raw UART reliability is handled by the RF-board scheduler, matching main.
                reliable_enabled: false,
                link_local_enabled: true,
                ..Default::default()
            },
        )
    };
    let rf_discovery = sedsnet::discovery::build_discovery_announce(
        Board::RFBoard.sender_id(),
        1,
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
    )
    .expect("failed to build RF discovery");
    router
        .rx_packed_from_side(&serialize::pack_packet(&rf_discovery), side_id)
        .expect("failed to queue RF discovery");
    router
        .process_all_queues_with_timeout(0)
        .expect("failed to process RF discovery");

    let gps_values = [31.7619_f32, -106.485_f32, 1412.5_f32];
    let gps_pkt = Packet::new(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::RFBoard.sender_id(),
        123_456,
        f32_payload(&gps_values),
    )
    .expect("failed to build RF GPS packet");
    let sent_from_ground = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let ground_tx_turns = Arc::new(Mutex::new(Vec::<u8>::new()));
    let scheduler_status = Arc::new(Mutex::new(Vec::<(u8, bool)>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> =
        Arc::new(Mutex::new(Box::new(RfBoardSchedulerComms {
            sent_from_ground: sent_from_ground.clone(),
            ground_tx_turns: ground_tx_turns.clone(),
            scheduler_status: scheduler_status.clone(),
            rf_tx_queue: VecDeque::from([serialize::pack_packet(&gps_pkt).to_vec()]),
            updates: VecDeque::new(),
            scheduler: RfBoardScheduler::new(),
        })));
    let shutdown_rx = state.shutdown_subscribe();
    let telemetry = tokio::spawn(telemetry_task(
        state.clone(),
        router.clone(),
        vec![CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: radio_rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        }],
        cmd_rx,
        db_rx,
        shutdown_rx,
    ));

    if crate::runtime_mode::is_testing() {
        queue_locally_routed_flight_command(
            &state,
            &router,
            "Postinit test command",
            &[FlightComputerCommands::Postinit as u8],
        )
        .expect("failed to queue test command through router");
    } else {
        state
            .cmd_tx
            .send(TelemetryCommand::Postinit)
            .await
            .expect("failed to send command through AppState command channel");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state
                    .last_command_ms
                    .lock()
                    .expect("failed to lock last command map")
                    .contains_key("Postinit")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for telemetry task to accept Postinit command");
    }

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let row = ws_rx.recv().await.expect("telemetry websocket closed");
            if row.sender_id == Board::RFBoard.sender_id()
                && row.data_type == *crate::telemetry_schema::data_type("GPS_DATA").as_str()
            {
                assert_eq!(row.values, gps_values.map(Some).to_vec());
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for RF-board downlink telemetry");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            {
                let sent = sent_from_ground
                    .lock()
                    .expect("failed to lock ground tx packets");
                let flight_command_seen = sent
                    .iter()
                    .filter_map(|payload| serialize::unpack_packet(payload).ok())
                    .any(|pkt| {
                        pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND")
                            && pkt.payload() == [FlightComputerCommands::Postinit as u8]
                            && pkt
                                .endpoints()
                                .contains(&crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"))
                    });
                if flight_command_seen {
                    break;
                }
                drop(sent);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for GS command during RF-board uplink");

    state.request_shutdown();
    telemetry.await.expect("telemetry task join failed");

    assert_eq!(
        state
            .latest_gps_fix_by_sender
            .lock()
            .unwrap()
            .get(Board::RFBoard.sender_id())
            .cloned(),
        Some(gps_values.map(Some).to_vec())
    );
    assert!(
        ground_tx_turns
            .lock()
            .expect("failed to lock ground tx turns")
            .iter()
            .all(|turn| *turn == RFBOARD_SCHED_UPLINK),
        "ground station must only transmit during RF-board uplink turns"
    );
}
