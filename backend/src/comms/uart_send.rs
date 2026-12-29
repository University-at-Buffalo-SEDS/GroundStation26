//! UART send paths: command batches, bundles and SDK writes.

use super::*;

impl UartComms {
    pub(super) fn send_command_batch_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.poll_hardware_flow_control()? {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (frames, leases);
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
        }
        #[cfg(target_os = "linux")]
        {
            if !(2..=3).contains(&frames.len())
                || !matches!(self.protocol, SerialProtocol::RawUart)
                || frames
                    .iter()
                    .any(|(priority, payload)| !is_radio_batch_command(*priority, payload))
            {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
            }
            let mut contracts = [0u64; 3];
            for (index, (priority, payload)) in frames.iter().enumerate() {
                contracts[index] = radio_packet_boundary_contract(*priority, payload)
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?
                    .0;
            }
            let mut lengths = [0; 3];
            if self.recovery.is_some() {
                self.enable_radio_capacity_control();
            }
            let mut bytes = Vec::with_capacity(RADIO_COMMAND_BATCH_MAX_BYTES);
            // One routing snapshot keeps both original wrappers in the same mode.
            let shared = self.recovery.clone();
            let mesh = shared.as_ref().map(|shared| shared.lock().unwrap());
            let route_now = mesh.as_ref().map_or(0, |mesh| mesh.now());
            for (index, (_, payload)) in frames.iter().enumerate() {
                let routed = if let Some(mesh) = mesh.as_ref() {
                    Some(
                        mesh.local_tx(false, payload, route_now)
                            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Unsupported))?,
                    )
                } else {
                    None
                };
                let body = routed.as_ref().map_or(*payload, |frame| &frame.bytes[..]);
                let framed = self
                    .raw_uart_frame_wait
                    .framing
                    .build(routed.as_ref().is_some_and(|frame| frame.command), body)?;
                if bytes.len() + framed.len() > RADIO_COMMAND_BATCH_MAX_BYTES {
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
                }
                lengths[index] = framed.len();
                bytes.extend_from_slice(&framed);
            }
            drop(mesh);
            let mut state = self.write_lock.lock().unwrap();
            // An operator command pair waits for the station's turn, unless it
            // carries an ABORT, which is never held.
            state.sync_turn(command_pair_bypasses_turn(frames), true);
            let wall = Instant::now();
            let clock = crate::simulation_clock_ms();
            if !self.refresh_recovery_capacity(&mut state, wall, clock) {
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                )
                .into());
            }
            let virtual_now = if simulated_serial_pty() { clock } else { None };
            // A new Abort in the pair waits only for bytes still on the wire.
            let new_abort = frames
                .iter()
                .any(|(_, payload)| state.new_abort_write(payload));
            if virtual_now.is_some_and(|now| !state.wire.ready(now))
                || (!new_abort
                    && state.radio_capacity.as_ref().is_some_and(|cap| {
                        !cap.turn_bypassed() && !cap.slot_write_fits(bytes.len(), wall, clock)
                    }))
                || (!new_abort
                    && state.radio_capacity.as_ref().is_some_and(|cap| {
                        !cap.ready_for_command_batch(
                            wall,
                            clock,
                            &contracts[..frames.len()],
                            bytes.len(),
                        )
                    }))
            {
                return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
            }
            start_write_leases(leases)?;
            let mut accepted = 0;
            let result = write_radio_counted(
                self.recovery.is_some(),
                &bytes,
                &mut accepted,
                |wire, accepted| {
                    write_all_fd_with_poll_counted(
                        self.inner.as_raw_fd(),
                        wire,
                        UART_TX_POLL_TIMEOUT,
                        accepted,
                    )
                    .and_then(|_| {
                        drain_fd_with_timeout(
                            self.inner.as_raw_fd(),
                            uart_wire_timeout(wire.len(), self.baud_rate),
                        )
                    })
                },
            );
            // Even a failed partial write consumed physical capacity. Retain
            // all logical packets for same-ID retry, but never forgive bytes
            // already accepted by the UART or spend their close contracts.
            if accepted > 0 {
                if let Some(now) = virtual_now {
                    state.wire.committed(now, accepted, self.baud_rate);
                }
                let stop = virtual_now.map(|_| state.wire.stop_us());
                if let Some(capacity) = state.radio_capacity.as_mut() {
                    if frames.len() == 2 {
                        capacity.committed_canonical_command_batch(
                            wall,
                            clock,
                            [lengths[0], lengths[1]],
                            [contracts[0], contracts[1]],
                            accepted,
                        );
                    } else {
                        capacity.committed_canonical_command_batch(
                            wall, clock, lengths, contracts, accepted,
                        );
                    }
                    capacity.drained(Instant::now());
                    if let Some(stop) = stop {
                        capacity.drained_virtual(stop);
                    }
                    let promoted = if result.is_ok() {
                        if frames.len() == 2 {
                            capacity.close_command_batch(wall, clock, [contracts[0], contracts[1]])
                        } else {
                            capacity.close_command_batch(wall, clock, contracts)
                        }
                    } else {
                        false
                    };
                    if promoted && frames.len() == 2 {
                        capacity
                            .allow_command_batch_tail([contracts[0], contracts[1]], bytes.len());
                    }
                    for &contract in &contracts[..frames.len()] {
                        trace_virtual_uart_admission(
                            "batch",
                            self.side_id,
                            Some((contract, false)),
                            virtual_now,
                            clock,
                            stop,
                            capacity.next_packet_virtual_ms(),
                            #[cfg(test)]
                            (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                            promoted,
                            bytes.len(),
                            accepted,
                            result.is_ok(),
                        );
                    }
                }
            }
            if result.is_ok() {
                report_write_leases_drained(leases);
                for (_, payload) in frames {
                    state.note_abort_critical_written(payload);
                }
            }
            result.map_err(Into::into)
        }
    }
    pub(super) fn send_data_with_priority_tracked(
        &mut self,
        payload: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        self.send_sdk_write_tracked(payload, payload, priority, leases)
    }
    /// Several SDK frames of one pacing class (`radio_bundle_class`) as one
    /// compact bundle: one RR envelope and one UART frame for all of them.
    /// The write is admitted and paced as its first frame.
    pub(super) fn send_bundle_tracked(
        &mut self,
        frames: &[(u8, &[u8])],
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        let records: Vec<&[u8]> = frames.iter().map(|(_, frame)| *frame).collect();
        let bundle = sedsnet::wire_bundle::pack_bundle(&records).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
        })?;
        self.send_sdk_write_tracked(frames[0].1, &bundle, frames[0].0, leases)
    }
    /// `payload` is the SDK frame that classifies the write; `sdk_wire` is
    /// what goes on the wire (the same frame, or a bundle that starts with it).
    pub(super) fn send_sdk_write_tracked(
        &mut self,
        payload: &[u8],
        sdk_wire: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        self.send_sdk_write_with_follower_tracked(payload, sdk_wire, None, priority, leases)
    }
    /// An Abort's ABORT and its FLIGHT_STATE=15 in one UART write: two RR
    /// frames, admitted and paced as the ABORT (never held for a turn or at
    /// control capacity), so FLIGHT_STATE=15 never waits for the station's
    /// next gap (T30 fullnet: 343 ms behind the ABORT).
    pub(super) fn send_abort_pair_tracked(
        &mut self,
        abort: &[u8],
        flight_state: &[u8],
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        if !is_abort_frame(abort) || !is_abort_flight_state(flight_state) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
        }
        self.send_sdk_write_with_follower_tracked(
            abort,
            abort,
            Some(flight_state),
            priority,
            leases,
        )
    }
    pub(super) fn send_sdk_write_with_follower_tracked(
        &mut self,
        payload: &[u8],
        sdk_wire: &[u8],
        follower: Option<&[u8]>,
        priority: u8,
        leases: &[sedsnet::router::PackedWriteLease],
    ) -> Result<usize, Box<dyn Error + Send + Sync>> {
        if follower.is_some() && !matches!(self.protocol, SerialProtocol::RawUart) {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported).into());
        }
        // Header bytes per frame on this link (4, or 5 with link framing v2).
        let link_header = self.raw_uart_frame_wait.framing.header_bytes();
        if !self.poll_hardware_flow_control()? {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        // An Abort's FLIGHT_STATE=15 is paced as its ABORT: no command
        // contract, loan or control-capacity hold.
        let abort_state = is_abort_flight_state(payload);
        let close_batch = !abort_state && closes_radio_packet_batch(priority, payload);
        let ordinary_owner = is_completed_sdk_ordinary_owner(priority, payload);
        let contract = if close_batch {
            radio_packet_boundary_contract(priority, payload)
        } else {
            None
        };
        // Only canonical, CRC-valid unsequenced commands may use the remaining
        // slot. Receipts, ordered packets and opaque SDT retain regular pacing.
        let command_id = matches!(self.protocol, SerialProtocol::RawUart)
            .then(|| is_radio_batch_command(priority, payload).then_some(contract))
            .flatten()
            .flatten()
            .map(|(id, _)| id);
        let canonical_receipt = (!abort_state)
            .then(|| radio_batch_control_contract(priority, payload))
            .flatten()
            .and_then(|(id, receipt)| receipt.then_some(id));
        if self.recovery.is_some() {
            self.enable_radio_capacity_control();
        }
        if !self.transmit_ready_for(priority, payload) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated UART wire is still transmitting",
            )
            .into());
        }
        // Judged on the SDK frame: below it is wrapped in the RR envelope. An
        // early copy of the Abort's FLIGHT_STATE (AbortStateBurst) takes the
        // station's gap instead.
        let sdk_payload = payload;
        let routed = if let Some(shared) = &self.recovery {
            let mesh = shared.lock().unwrap();
            let Some(frame) = mesh.local_tx(false, sdk_wire, mesh.now()) else {
                return Ok(0);
            };
            Some(frame)
        } else {
            None
        };
        // The follower's own RR frame, wrapped in the same routing snapshot.
        // A follower the mesh declines is dropped as it would be alone, and
        // the first frame still goes: a listening RRLS's Abort egress admits
        // the ABORT but not its FLIGHT_STATE=15, and the pair once returned
        // here without writing either while reporting both complete.
        let follower_framed = match follower {
            Some(next) => {
                let routed_next = match &self.recovery {
                    Some(shared) => {
                        let mesh = shared.lock().unwrap();
                        mesh.local_tx(false, next, mesh.now()).map(Some)
                    }
                    None => Some(None),
                };
                match routed_next {
                    None => None,
                    Some(routed_next) => {
                        let body = routed_next.as_ref().map_or(next, |frame| &frame.bytes[..]);
                        Some(self.raw_uart_frame_wait.framing.build(
                            routed_next.as_ref().is_some_and(|frame| frame.command),
                            body,
                        )?)
                    }
                }
            }
            None => None,
        };
        let recovery_command = routed.as_ref().is_some_and(|frame| frame.command);
        let payload = routed.as_ref().map_or(sdk_wire, |frame| &frame.bytes[..]);
        #[cfg(target_os = "linux")]
        let mut write_state = self.write_lock.lock().unwrap();
        #[cfg(not(target_os = "linux"))]
        let mut write_state = self.write_lock.lock().unwrap();
        #[cfg(target_os = "linux")]
        let virtual_wire_now =
            if simulated_serial_pty() && matches!(self.protocol, SerialProtocol::RawUart) {
                crate::simulation_clock_ms()
            } else {
                None
            };
        #[cfg(target_os = "linux")]
        if let Some(now) = virtual_wire_now
            && !write_state.wire.ready(now)
        {
            // A second writer may have committed while this call wrapped the
            // recovery envelope. This refusal occurs before any serial bytes.
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "simulated UART wire is still transmitting",
            )
            .into());
        }
        let capacity_wall = Instant::now();
        let capacity_clock = crate::simulation_clock_ms();
        // ABORT is never held for an air turn (judged before the RR wrapping:
        // the wrapped bytes are not an SDK frame, and the range fullnet's ABORT
        // waited 0.4-1.5 s for the turn that way).
        if write_state.abort_resend_absorbed(sdk_payload) {
            return Ok(0);
        }
        // The whole write as it goes on the UART (with its follower).
        let write_bytes =
            payload.len() + link_header + follower_framed.as_ref().map_or(0, Vec::len);
        let Some(bypass) = write_state.sync_turn_for(sdk_payload, Some(write_bytes)) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "an Abort re-send waits for the station's gap",
            )
            .into());
        };
        // On the locked grid only the safety slot admits an Abort (decided in
        // sync_turn_for); mesh frames never bypass the slots.
        let slots_locked = write_state
            .radio_capacity
            .as_ref()
            .is_some_and(|cap| cap.turn_slots_locked(capacity_wall, capacity_clock));
        write_state.sync_turn(
            bypass || (!slots_locked && mesh_write_bypasses_turn(payload, None, true)),
            true,
        );
        if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
            return Err(TelemetryError::HandlerError(
                "recovery budget effective transport mismatch",
            )
            .into());
        }
        // Link version 2: a write no window of this link can ever carry is
        // refused and logged once, never written past its deadline (row A4);
        // the radio worker drops it (SizeRefused) and moves on. An
        // Abort-critical write is never refused (a manual ABORT always goes
        // through): one that cannot end by the shared deadline even from
        // the window's opening is admitted by the budget instead and runs
        // late, as on version 1, and logged when it is written.
        let impossible = write_state.radio_capacity.as_ref().and_then(|cap| {
            cap.slot_write_impossible(write_bytes, bypass, capacity_wall, capacity_clock)
        });
        let abort_runs_late = impossible.filter(|_| bypass);
        if let Some((owner, largest)) = impossible.filter(|_| !bypass) {
            slot_grid::note_size_refusal(owner, write_bytes as u64, largest);
            return Err(Box::new(slot_grid::SizeRefused {
                bytes: write_bytes as u64,
                largest,
            }));
        }
        // Link version 2: an Abort-critical write on the locked grid goes
        // only while its actual bytes end by the shared deadline (its gap
        // copies too, which sync_turn_for never holds).
        if bypass
            && slots_locked
            && slot_grid::turn_plan().actual_size_admission
            && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                !cap.safety_slot_open_for(Some(write_bytes), capacity_wall, capacity_clock)
            })
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "the Abort write waits for a safety slot that holds it",
            )
            .into());
        }
        // A slot write carries what its slot holds (slot_grid); an Abort in
        // the safety slot is sized to fit and is never held here.
        if !bypass
            && write_state
                .radio_capacity
                .as_ref()
                .is_some_and(|cap| !cap.slot_write_fits(write_bytes, capacity_wall, capacity_clock))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "the write waits for a radio slot that holds it",
            )
            .into());
        }
        let new_abort = write_state.new_abort_write(sdk_payload);
        let readback = abort_readback_query(sdk_payload);
        if !new_abort
            && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                if readback {
                    return !cap.ready_for(capacity_wall, capacity_clock, true);
                }
                if let Some(id) = command_id {
                    return !cap.ready_for_command(
                        capacity_wall,
                        capacity_clock,
                        id,
                        payload.len() + link_header,
                        true,
                    );
                }
                if let Some(id) = canonical_receipt {
                    return !cap.ready_for_receipt(
                        capacity_wall,
                        capacity_clock,
                        id,
                        payload.len() + link_header,
                    );
                }
                false
            })
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "radio modem capacity is still draining",
            )
            .into());
        }
        if command_id.is_none() && canonical_receipt.is_none() && !new_abort {
            let ready = write_state.radio_capacity.as_ref().is_none_or(|cap| {
                cap.ready_for(
                    capacity_wall,
                    capacity_clock,
                    close_batch || radio_liveness_frame(priority, payload),
                ) || (!close_batch
                    && write_state.ordinary_waiting.is_some_and(|(wall, clock)| {
                        match (clock, capacity_clock) {
                            (Some(then), Some(now)) => {
                                now.saturating_sub(then) >= ORDINARY_STARVATION_MS
                            }
                            _ => {
                                capacity_wall.saturating_duration_since(wall)
                                    >= Duration::from_millis(ORDINARY_STARVATION_MS)
                            }
                        }
                    })
                    && cap.ready_for(capacity_wall, capacity_clock, true))
            });
            if !ready {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "radio modem capacity is still draining",
                )
                .into());
            }
            write_state.ordinary_waiting = None;
        }
        if let Some((owner, largest)) = abort_runs_late {
            slot_grid::note_late_abort_write(owner, write_bytes as u64, largest);
        }
        // Packet FEC (radio_fec): an ordinary write on the locked grid is
        // protected once it is written; the repairs it completes wait for the
        // end of the station's window (service_fec_flush), behind the data.
        let fec_base = payload.len() + link_header;
        let fec_eligible = matches!(self.protocol, SerialProtocol::RawUart)
            && follower.is_none()
            && !bypass
            && !new_abort
            && !readback
            && !abort_state
            && !close_batch
            && command_id.is_none()
            && canonical_receipt.is_none()
            && !is_abort_frame(sdk_payload)
            && !SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire)
            && !SENDING_ABORT_STATE_COPY.load(std::sync::atomic::Ordering::Acquire)
            && !SENDING_RRLS_ABORT_REPEAT.load(std::sync::atomic::Ordering::Acquire)
            && !crate::rrls::is_rrls()
            && !self.relay_link_state(&write_state)
            && radio_fec::active_on(self.side_id)
            && !radio_fec::carries_time_sync(sdk_payload, sdk_wire)
            && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                cap.repair_fits(fec_base, fec_base, capacity_wall, capacity_clock)
            });
        let len = payload.len();

        if len == 0 || len > u16::MAX as usize {
            return Err(format!("packet too large to send over comms: {len} bytes").into());
        }

        let mut accepted = 0;
        let io_result: std::io::Result<()> = match self.protocol {
            SerialProtocol::PacketFramed => {
                let len_bytes = (len as u16).to_le_bytes();
                start_write_leases(leases)?;
                self.inner.write_all(&len_bytes)?;
                self.inner.write_all(payload)?;
                self.inner.flush()?;
                Ok(())
            }
            SerialProtocol::RawUart => {
                #[cfg(target_os = "linux")]
                {
                    let mut framed = self
                        .raw_uart_frame_wait
                        .framing
                        .build(recovery_command, payload)?;
                    if let Some(next) = &follower_framed {
                        framed.extend_from_slice(next);
                    }
                    maybe_log_raw_uart_tx(&framed, &self.protocol);
                    start_write_leases(leases)?;
                    let result = write_radio_counted(
                        self.recovery.is_some(),
                        &framed,
                        &mut accepted,
                        |wire, accepted| {
                            write_all_fd_with_poll_counted(
                                self.inner.as_raw_fd(),
                                wire,
                                UART_TX_POLL_TIMEOUT,
                                accepted,
                            )
                            .and_then(|_| {
                                drain_fd_with_timeout(
                                    self.inner.as_raw_fd(),
                                    uart_wire_timeout(wire.len(), self.baud_rate),
                                )
                            })
                        },
                    );
                    if let Some(now) = virtual_wire_now
                        && accepted > 0
                    {
                        write_state.wire.committed(now, accepted, self.baud_rate);
                    }
                    result
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let mut framed = self
                        .raw_uart_frame_wait
                        .framing
                        .build(recovery_command, payload)?;
                    if let Some(next) = &follower_framed {
                        framed.extend_from_slice(next);
                    }
                    maybe_log_raw_uart_tx(&framed, &self.protocol);
                    start_write_leases(leases)?;
                    write_radio_counted(
                        self.recovery.is_some(),
                        &framed,
                        &mut accepted,
                        |wire, accepted| {
                            write_all_std_counted(&mut self.inner, wire, accepted)
                                .and_then(|_| self.inner.flush())
                        },
                    )
                }
            }
        };
        #[cfg(target_os = "linux")]
        let virtual_stop_us = virtual_wire_now.map(|_| write_state.wire.stop_us());
        #[cfg(not(target_os = "linux"))]
        let virtual_stop_us: Option<u64> = None;
        if fec_eligible
            && io_result.is_ok()
            && let Some((turn, _)) =
                slot_grid::grid_now(slot_grid::local_ms(capacity_wall, capacity_clock))
        {
            for repair in radio_fec::protect(self.side_id, sdk_wire) {
                write_state.fec_hold(turn, repair);
            }
        }
        if io_result.is_ok() && accepted > 0 {
            // Transmit-complete stamp for a time sync frame (no-op for others).
            // A compact bundle ends on air as one frame: every record it
            // carries completes with it, a time sync record anywhere in it too.
            note_sdk_wire_written(
                self.side_id,
                sdk_payload,
                sdk_wire,
                virtual_stop_us,
                self.baud_rate,
            );
        }
        if matches!(self.protocol, SerialProtocol::RawUart)
            && accepted > 0
            && let Some(capacity) = &mut write_state.radio_capacity
        {
            let mut joined_command_batch = false;
            if let Some(id) = command_id {
                joined_command_batch = capacity.committed_command(
                    capacity_wall,
                    capacity_clock,
                    (id, len + link_header),
                    true,
                    accepted,
                    io_result.is_ok(),
                );
            } else if let Some(id) = canonical_receipt {
                joined_command_batch = capacity.committed_receipt(
                    capacity_wall,
                    capacity_clock,
                    id,
                    len + link_header,
                    accepted,
                    io_result.is_ok(),
                );
            } else {
                capacity.committed(capacity_wall, capacity_clock, accepted);
            }
            capacity.drained(Instant::now());
            #[cfg(target_os = "linux")]
            if let Some(stop_us) = virtual_stop_us {
                capacity.drained_virtual(stop_us);
            }
            // Only complete writes and platform drains/flushes fund a close.
            // Accepted prefixes still consume debt on a failed logical frame.
            capacity.certify_completed_ordinary_owner(
                len + link_header,
                io_result.is_ok() && ordinary_owner,
            );
            if io_result.is_ok() && priority < 254 && !close_batch {
                capacity.note_successful_ordinary_service(len + link_header);
            }
            let mut promoted = false;
            if io_result.is_ok() && close_batch {
                let close_batch = !joined_command_batch;
                if close_batch {
                    promoted = capacity.close_packet_batch_for_contract(
                        capacity_wall,
                        capacity_clock,
                        contract,
                    );
                }
                if promoted && let Some(id) = command_id {
                    capacity.allow_single_command_tail(id, len + link_header);
                }
                if promoted && let Some(id) = canonical_receipt {
                    capacity.allow_single_receipt_tail(id, len + link_header);
                }
                if promoted
                    && contract.is_some_and(|(_, receipt)| receipt)
                    && let Some(mesh) = &self.recovery
                {
                    mesh.lock()
                        .unwrap()
                        .note_receipt_packet_boundary(capacity.packet_idle_service_bytes());
                }
            }
            #[cfg(target_os = "linux")]
            trace_virtual_uart_admission(
                "sdk",
                self.side_id,
                contract,
                virtual_wire_now,
                capacity_clock,
                virtual_stop_us,
                capacity.next_packet_virtual_ms(),
                #[cfg(test)]
                (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                promoted,
                len + link_header,
                accepted,
                io_result.is_ok(),
            );
        }
        if io_result.is_ok() && matches!(self.protocol, SerialProtocol::RawUart) {
            report_write_leases_drained(leases);
            for written in
                core::iter::once(sdk_payload).chain(follower.filter(|_| follower_framed.is_some()))
            {
                write_state.note_abort_critical_written(written);
            }
            // The station's window carried its Abort this turn.
            if is_abort_frame(sdk_payload) && !self.relay_link_state(&write_state) {
                slot_grid::note_abort_written(slot_grid::local_ms(capacity_wall, capacity_clock));
            }
            if self.recovery.is_some() {
                for written in core::iter::once(sdk_payload)
                    .chain(follower.filter(|_| follower_framed.is_some()))
                {
                    // An Abort's FLIGHT_STATE=15 write: schedule its early
                    // copies (none once PILOT is open: abort_after_pilot).
                    if !crate::abort_after_pilot::ended() {
                        ABORT_STATE_BURST
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_or_insert_with(Default::default)
                            .note_written(abort_state_now_ms(), written);
                    }
                    // Its later copies (re-sends) take the station's gap.
                    if let Some(id) = abort_critical_id(written) {
                        ABORT_COPIES
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .get_or_insert_with(Default::default)
                            .note_written(id);
                    }
                }
                if is_abort_frame(sdk_payload)
                    && !crate::abort_after_pilot::ended()
                    && !SENDING_ABORT_GAP_COPY.load(std::sync::atomic::Ordering::Acquire)
                    && !SENDING_RRLS_ABORT_REPEAT.load(std::sync::atomic::Ordering::Acquire)
                    && let Ok(packet) = serialize::unpack_packet(sdk_payload)
                {
                    ABORT_GAP_COPIES
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get_or_insert_with(Default::default)
                        .note_written(packet.packet_id(), sdk_payload, abort_state_now_ms());
                }
            }
        }
        // On the locked grid a bypassing write is an Abort-critical write in
        // the safety slot, admitted by the slot's budget, not its length:
        // its length is checked once it is written and the writer's lock is
        // released (diagnostic only: nothing sent, or when, changes).
        let safety_slot = (bypass
            && slots_locked
            && accepted > 0
            && matches!(self.protocol, SerialProtocol::RawUart))
        .then(|| {
            write_state
                .radio_capacity
                .as_ref()
                .and_then(|cap| cap.safety_slot_at(capacity_wall, capacity_clock))
        })
        .flatten();
        drop(write_state);
        if let Some((owner, phase)) = safety_slot {
            slot_grid::note_safety_write(
                owner,
                phase,
                (len + RAW_UART_FRAME_HEADER_SIZE + follower_framed.as_ref().map_or(0, Vec::len))
                    as u64,
                slot_grid::local_ms(capacity_wall, capacity_clock),
            );
        }
        io_result
            .map(|()| {
                let overhead =
                    rfd_profile::active().map_or(0, |p| p.transport.frame_overhead_bytes as usize);
                if accepted > 0 {
                    accepted.saturating_add(overhead)
                } else {
                    0
                }
            })
            .map_err(Into::into)
    }
    /// A FEC repair framed as this link frames its SDK writes: in the RR
    /// envelope while the mesh is on, then its UART frame. None when the mesh
    /// declines it.
    fn frame_fec_repair(
        &self,
        repair: &[u8],
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        let routed = match &self.recovery {
            Some(shared) => {
                let mesh = shared.lock().unwrap();
                match mesh.local_tx(false, repair, mesh.now()) {
                    Some(frame) => Some(frame),
                    None => return Ok(None),
                }
            }
            None => None,
        };
        let body = routed.as_ref().map_or(repair, |frame| &frame.bytes[..]);
        Ok(Some(self.raw_uart_frame_wait.framing.build(
            routed.as_ref().is_some_and(|frame| frame.command),
            body,
        )?))
    }
    /// At the end of the station's window, once per turn: the repairs this
    /// turn's writes completed (held, radio_fec) and those of an overdue
    /// partial block (closed now, not forced: only a block past its 400 ms)
    /// go in one UART write, as many as still end on air inside the window
    /// behind the data written in it and leave the Abort's safety slot open.
    /// The rest are dropped. Checked before anything is closed: the window
    /// is at its end, no Abort is owed, the UART and the ordinary pacing
    /// would take a write now.
    pub(super) fn service_fec_flush(&mut self) {
        if !matches!(self.protocol, SerialProtocol::RawUart)
            || crate::rrls::is_rrls()
            || !radio_fec::active_on(self.side_id)
            || !self.poll_hardware_flow_control().unwrap_or(false)
        {
            return;
        }
        let wall = Instant::now();
        let clock = crate::simulation_clock_ms();
        let mut write_state = self.write_lock.lock().unwrap();
        write_state.sync_turn(false, true);
        let grid_turn = slot_grid::grid_now(slot_grid::local_ms(wall, clock)).map(|(turn, _)| turn);
        write_state.fec_drop_held_unless(grid_turn);
        if self.relay_link_state(&write_state) {
            return;
        }
        // The held repairs as this link frames them (None: the mesh declines).
        let held: Vec<(usize, Option<Vec<u8>>)> = write_state
            .fec_held
            .iter()
            .map(|repair| (repair.len(), self.frame_fec_repair(repair).ok().flatten()))
            .collect();
        let held_bytes: usize = held
            .iter()
            .filter_map(|(_, f)| f.as_ref().map(Vec::len))
            .sum();
        let first_bytes = held.iter().find_map(|(_, f)| f.as_ref().map(Vec::len));
        let end_turn = |bytes: usize| {
            write_state
                .radio_capacity
                .as_ref()
                .and_then(|cap| cap.window_end_turn(bytes, radio_fec::FLUSH_LEAD_MS, wall, clock))
        };
        // The window's end for everything held, or (when all of it cannot
        // fit) for its first repair; with nothing held, for a bundle's repair.
        let turn = match first_bytes {
            Some(first) => end_turn(held_bytes).or_else(|| end_turn(first)),
            None => end_turn(radio_fec::FLUSH_REPAIR_BYTES),
        };
        let Some(turn) = turn else {
            return;
        };
        if write_state.fec_flush_turn == Some(turn)
            || !write_state
                .radio_capacity
                .as_ref()
                .is_some_and(|cap| cap.ready_for(wall, clock, false))
        {
            return;
        }
        #[cfg(target_os = "linux")]
        let virtual_wire_now = if simulated_serial_pty() {
            crate::simulation_clock_ms()
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if let Some(now) = virtual_wire_now
            && !write_state.wire.ready(now)
        {
            return;
        }
        write_state.fec_flush_turn = Some(turn);
        write_state.fec_held.clear();
        let overdue = radio_fec::flush_due(self.side_id)
            .into_iter()
            .map(|repair| (repair.len(), self.frame_fec_repair(&repair).ok().flatten()));
        let mut framed = Vec::new();
        let mut written = Vec::new();
        for (len, next) in held.into_iter().chain(overdue) {
            let fits = next.is_some_and(|next| {
                let total = framed.len() + next.len();
                let fits = write_state
                    .radio_capacity
                    .as_ref()
                    .is_some_and(|cap| cap.repair_fits(0, total, wall, clock));
                if fits {
                    framed.extend_from_slice(&next);
                    written.push(len);
                }
                fits
            });
            if !fits {
                radio_fec::note_skipped(len);
            }
        }
        if framed.is_empty() {
            return;
        }
        maybe_log_raw_uart_tx(&framed, &self.protocol);
        let mut accepted = 0;
        #[cfg(target_os = "linux")]
        let result = write_radio_counted(
            self.recovery.is_some(),
            &framed,
            &mut accepted,
            |wire, accepted| {
                write_all_fd_with_poll_counted(
                    self.inner.as_raw_fd(),
                    wire,
                    UART_TX_POLL_TIMEOUT,
                    accepted,
                )
                .and_then(|_| {
                    drain_fd_with_timeout(
                        self.inner.as_raw_fd(),
                        uart_wire_timeout(wire.len(), self.baud_rate),
                    )
                })
            },
        );
        #[cfg(not(target_os = "linux"))]
        let result = write_radio_counted(
            self.recovery.is_some(),
            &framed,
            &mut accepted,
            |wire, accepted| {
                write_all_std_counted(&mut self.inner, wire, accepted)
                    .and_then(|_| self.inner.flush())
            },
        );
        #[cfg(target_os = "linux")]
        if let Some(now) = virtual_wire_now
            && accepted > 0
        {
            write_state.wire.committed(now, accepted, self.baud_rate);
        }
        #[cfg(target_os = "linux")]
        let virtual_stop_us = virtual_wire_now.map(|_| write_state.wire.stop_us());
        if accepted > 0
            && let Some(capacity) = &mut write_state.radio_capacity
        {
            // The repairs' air is the station's: the turn's cursor and the
            // pacing charge it like any write.
            capacity.committed(wall, clock, accepted);
            capacity.drained(Instant::now());
            #[cfg(target_os = "linux")]
            if let Some(stop_us) = virtual_stop_us {
                capacity.drained_virtual(stop_us);
            }
        }
        for repair in written {
            if result.is_ok() {
                radio_fec::note_written(repair);
            } else {
                radio_fec::note_skipped(repair);
            }
        }
    }
}
