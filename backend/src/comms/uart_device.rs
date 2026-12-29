//! `CommsDevice` for `UartComms`.

use super::*;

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
            // On the locked turn grid the copy goes in the station's safety
            // slot (slot 0) every turn instead of a heard gap.
            let wall = Instant::now();
            let clock = crate::simulation_clock_ms();
            let (quiet, safety_slot) = {
                let mut state = self.write_lock.lock().unwrap();
                state.sync_turn(false, true);
                let relay = self.relay_link_state(&state);
                let cap = state
                    .radio_capacity
                    .as_ref()
                    .filter(|cap| cap.turn_gated() && !relay);
                (
                    cap.map(|cap| cap.turn_quiet_ms()),
                    cap.filter(|cap| cap.turn_slots_locked(wall, clock))
                        .map(|cap| cap.safety_slot_open(wall, clock)),
                )
            };
            let now = abort_state_now_ms();
            // PILOT is open: no ABORT gap copy goes (abort_after_pilot).
            let due = if crate::abort_after_pilot::ended() {
                None
            } else {
                let mut copies = ABORT_GAP_COPIES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match (safety_slot, copies.as_mut()) {
                    // On the locked grid the copy leads the station's window
                    // in every turn that has not yet carried the Abort.
                    (Some(open), Some(copies)) => {
                        let written = slot_grid::grid_now(slot_grid::local_ms(wall, clock))
                            .is_none_or(|(turn, _)| slot_grid::abort_written_in(turn));
                        copies.take_due_slot(now, open && !written, abort_sticky_owed())
                    }
                    (None, Some(copies)) => {
                        let heard_gap = quiet.is_some_and(|quiet| {
                            AIR_BURSTS
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .young_heard_gap(now, quiet)
                        });
                        copies.take_due(now, heard_gap)
                    }
                    (_, None) => None,
                }
            };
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
        if self.recovery.is_some() && crate::rrls::is_rrls() {
            self.service_rrls_abort_repeat();
        }
        // Radio FEC: an overdue block's repairs at the end of the window.
        self.service_fec_flush();
        if self.recovery.is_some() && !crate::abort_after_pilot::ended() {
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

    fn radio_retry_gap_ms(&self) -> Option<u64> {
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        let state = self.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref()?;
        cap.turn_slots_locked(wall, clock)
            .then(|| cap.ms_until_own_slot(wall, clock))
            .flatten()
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
            Some(recovery_bytes + self.raw_uart_frame_wait.framing.header_bytes())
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
                Some((
                    id,
                    receipt,
                    bytes + self.raw_uart_frame_wait.framing.header_bytes(),
                ))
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
        // The ABORT alone (its follower is unknown here): the writer checks
        // the whole write again by its actual size.
        let header = self.raw_uart_frame_wait.framing.header_bytes();
        let Some(bypass) = state.sync_turn_for(payload, Some(payload.len() + header)) else {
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
            // The writer handle frames as its link does.
            raw_uart_frame_wait: RawUartFrameWait {
                framing: self.raw_uart_frame_wait.framing,
                ..RawUartFrameWait::default()
            },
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
        // Link version 2 removes the legacy LoRa "RS" window frames.
        if self.raw_uart_frame_wait.framing == LinkFraming::V2 {
            return Ok(());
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
