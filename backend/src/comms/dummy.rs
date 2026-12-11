//! Dummy comms: the fallback when no hardware link is present.

use super::*;

// ======================================================================
//  Dummy Comms (fallback when hardware missing)
// ======================================================================
#[derive(Debug)]
pub struct DummyComms {
    pub(super) modeled: Option<crate::testing_board_lifecycle::Link>,
    pub(super) name: &'static str,
    pub(super) side_id: Option<RouterSideId>,
    pub(super) discovery_next_announce_ms: u64,
    pub(super) timesync_next_announce_ms: u64,
    pub(super) pending_rx: std::collections::VecDeque<sedsnet::packet::Packet>,
    /// A virtual board frame the station's ingress queue had no room for:
    /// offered again before the model is polled for another.
    pub(super) held_wire: Option<Vec<u8>>,
    /// Mode epoch the testing state above was built under. After a mode
    /// switch the stand-in starts over as if it had been opened in the new
    /// mode (it simulates boards only in testing; elsewhere it stays silent).
    pub(super) epoch: u64,
}
/// DummyComms stand-ins alive in this process. Normal mode needs every
/// configured link (its old build refused to start without them), so a switch
/// into Normal is refused while any link is a stand-in.
pub(super) static DUMMY_LINKS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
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
pub(super) fn offer_model_wire(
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

    pub(super) fn modeled_link(name: &'static str) -> Option<crate::testing_board_lifecycle::Link> {
        if crate::runtime_mode::is_testing() {
            crate::testing_board_lifecycle::Link::new(name)
        } else {
            None
        }
    }

    /// Rebuild the mode-dependent state when the station mode changed since
    /// this stand-in was opened.
    pub(super) fn follow_mode(&mut self) {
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

    pub(super) fn simulated_discovery_sender(&self) -> &'static str {
        match self.name {
            "Rocket Comms" => crate::types::Board::RFBoard.sender_id(),
            "Umbilical Comms" => crate::types::Board::GatewayBoard.sender_id(),
            _ => crate::types::Board::GroundStation.sender_id(),
        }
    }

    pub(super) fn simulated_discovery_endpoints(&self) -> &'static [sedsnet::config::DataEndpoint] {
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

    pub(super) fn simulated_timesync_sources(&self) -> &'static [&'static str] {
        match self.name {
            "Rocket Comms" => DUMMY_ROCKET_TIMESYNC_SOURCES,
            "Umbilical Comms" => DUMMY_UMBILICAL_TIMESYNC_SOURCES,
            _ => &[],
        }
    }

    pub(super) fn simulated_timesync_priority(&self) -> u64 {
        match self.name {
            "Rocket Comms" => 60,
            "Umbilical Comms" => 40,
            _ => 100,
        }
    }

    pub(super) fn maybe_queue_discovery(&mut self) -> TelemetryResult<()> {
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

    pub(super) fn maybe_queue_timesync(&mut self) -> TelemetryResult<()> {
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
                        || ty == crate::telemetry_schema::data_type("GPS_NAV")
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
                        || ty == crate::telemetry_schema::data_type("GPS_NAV")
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
