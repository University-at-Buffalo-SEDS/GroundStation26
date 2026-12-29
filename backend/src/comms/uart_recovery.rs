//! UART receive-side recovery: flushing recovery selections and taking framed packets.

use super::*;

impl UartComms {
    pub(super) fn flush_recovery_selection_gated(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<BackgroundProgress> {
        let owed_settings = selection == RecoveryEgressSelection::OwedSettings;
        let mode_only = selection == RecoveryEgressSelection::ModeReplyOnly || owed_settings;
        let budget_only = selection == RecoveryEgressSelection::PaidBudgetOnly;
        let primary_background = matches!(
            selection,
            RecoveryEgressSelection::PrimaryBackground
                | RecoveryEgressSelection::PrimaryBackgroundControls
        );
        let allow_background_ordinary =
            selection != RecoveryEgressSelection::PrimaryBackgroundControls;
        if !self.poll_hardware_flow_control()? {
            return Ok(BackgroundProgress::default());
        }
        let shared = self.recovery.as_ref().unwrap().clone();
        self.enable_radio_capacity_control();
        // Header bytes per frame on this link (4, or 5 with link framing v2).
        let link_header = self.raw_uart_frame_wait.framing.header_bytes();
        let mut serviced_frames = 0;
        let mut progress = BackgroundProgress::default();
        // Safety-slot writes made, checked against their budget once the
        // writer's lock is released (diagnostic only).
        let mut safety_writes = Vec::new();
        while serviced_frames
            < if mode_only || primary_background || budget_only {
                1
            } else {
                4
            }
        {
            // A bounded pair stays one retained owner until the full write
            // completes; refusal restores both original logical frames.
            #[cfg(target_os = "linux")]
            let mut write_state = self.write_lock.lock().unwrap();
            #[cfg(not(target_os = "linux"))]
            let mut write_state = self.write_lock.lock().unwrap();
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
                break;
            }
            let capacity_wall = Instant::now();
            let capacity_clock = crate::simulation_clock_ms();
            if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                ));
            }
            // Selection may reach mesh control, which is never held for an air
            // turn; the selected frame's turn is checked again below.
            write_state.sync_turn(true, false);
            let normal_ready = !write_state
                .radio_capacity
                .as_ref()
                .is_some_and(|cap| !cap.ready(capacity_wall, capacity_clock));
            // The owed settings turn may use the bounded critical loan, as a
            // receipt does; otherwise a receipt stream keeps the normal bucket
            // just short of ready and the turn would never be taken.
            let owed_ready = owed_settings
                && write_state
                    .radio_capacity
                    .as_ref()
                    .is_none_or(|cap| cap.ready_for(capacity_wall, capacity_clock, true));
            if (mode_only || budget_only) && !normal_ready && !owed_ready {
                break;
            }
            let transmission = {
                let mut mesh = shared.lock().unwrap();
                let now = mesh.now();
                if !mode_only && let Some(capacity) = write_state.radio_capacity.as_ref() {
                    mesh.prioritize_receipt_over_replays(|id| capacity.replayed_command(id));
                }
                #[cfg(target_os = "linux")]
                {
                    if budget_only {
                        mesh.begin_paid_budget_transmission(now)
                    } else if owed_settings {
                        mesh.begin_owed_settings_transmission(now)
                    } else if mode_only {
                        mesh.begin_mode_reply_transmission(now)
                    } else if primary_background {
                        mesh.begin_primary_background_transmission(
                            now,
                            minimum_priority,
                            normal_ready,
                            allow_background_ordinary,
                        )
                    } else {
                        // A still-open packet may have only one remaining
                        // command slot. Do not reserve a fresh pair against it.
                        let frame_budget =
                            if write_state.radio_capacity.as_ref().is_none_or(|cap| {
                                cap.ready_for(capacity_wall, capacity_clock, true)
                            }) {
                                4 - serviced_frames
                            } else {
                                1
                            };
                        let selected = mesh.begin_bounded_transmission(
                            now,
                            minimum_priority,
                            !normal_ready,
                            frame_budget,
                        );
                        if selected.as_ref().is_some_and(|tx| {
                            tx.batch_contracts().is_some_and(|contracts| {
                                contracts.iter().any(|(id, receipt)| {
                                    !receipt
                                        && write_state
                                            .radio_capacity
                                            .as_ref()
                                            .is_some_and(|cap| cap.replayed_command(*id))
                                })
                            })
                        }) {
                            // Preserve both retained owners, then select just
                            // one retry. A paired write must not bypass the
                            // per-contract requirement for a real idle boundary.
                            mesh.finish_bounded_transmission(selected.unwrap(), false);
                            mesh.begin_bounded_transmission(now, minimum_priority, !normal_ready, 1)
                        } else {
                            selected
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    if budget_only {
                        mesh.begin_paid_budget_transmission(now)
                    } else if owed_settings {
                        mesh.begin_owed_settings_transmission(now)
                    } else if mode_only {
                        mesh.begin_mode_reply_transmission(now)
                    } else if primary_background {
                        mesh.begin_primary_background_transmission(
                            now,
                            minimum_priority,
                            normal_ready,
                            allow_background_ordinary,
                        )
                    } else {
                        mesh.begin_bounded_transmission(now, minimum_priority, !normal_ready, 1)
                    }
                }
            };
            let Some(transmission) = transmission else {
                if let Some(cap) = write_state.radio_capacity.as_mut() {
                    cap.set_turn_bypass(false);
                }
                break;
            };
            if !self.refresh_recovery_capacity(&mut write_state, capacity_wall, capacity_clock) {
                shared
                    .lock()
                    .unwrap()
                    .finish_bounded_transmission(transmission, false);
                return Err(TelemetryError::HandlerError(
                    "recovery budget effective transport mismatch",
                ));
            }
            let control_may_bypass = write_state.mesh_control_may_bypass(
                &transmission.frame().bytes,
                transmission
                    .follower_frame()
                    .map(|follower| &follower.bytes[..]),
                capacity_wall,
                capacity_clock,
            );
            if let Some(cap) = write_state.radio_capacity.as_mut() {
                let bypass = mesh_write_bypasses_turn(
                    &transmission.frame().bytes,
                    transmission
                        .follower_frame()
                        .map(|follower| &follower.bytes[..]),
                    control_may_bypass,
                );
                // On the locked grid mesh control never bypasses the slots, and
                // a mesh write carrying an Abort goes in the safety slot.
                let bypass = if cap.turn_slots_locked(capacity_wall, capacity_clock) {
                    bypass
                        && mesh_write_bypasses_turn(
                            &transmission.frame().bytes,
                            transmission
                                .follower_frame()
                                .map(|follower| &follower.bytes[..]),
                            false,
                        )
                        && cap.safety_slot_open_for(
                            Some(
                                transmission.frame().bytes.len()
                                    + link_header
                                    + transmission
                                        .follower_frame()
                                        .map_or(0, |f| f.bytes.len() + link_header),
                            ),
                            capacity_wall,
                            capacity_clock,
                        )
                } else {
                    bypass
                };
                cap.set_turn_bypass(bypass);
                // Mesh control alone does not spend the station's turn: an
                // Abort re-send waiting for the gap (range6: HEALTH took the
                // gaps and the ABORT re-send left 1.3 s after the press) or the
                // turn's ordinary write still gets it.
                cap.set_turn_control_only(
                    is_mesh_control_frame(&transmission.frame().bytes)
                        && transmission
                            .follower_frame()
                            .is_none_or(|follower| is_mesh_control_frame(&follower.bytes)),
                );
                // A standby RRLS's own control (observe refresh, discovery,
                // settings/pairing, position) waits, bounded, for quiet air;
                // relayed data keeps the RRLS pacing.
                // The station's own mesh frames (pairing, settings, position) keep
                // the any-air rule for opening a turn (port of 8192bb0).
                cap.set_turn_mesh_own(
                    is_station_own_mesh_frame(&transmission.frame().bytes)
                        || transmission
                            .follower_frame()
                            .is_some_and(|follower| is_station_own_mesh_frame(&follower.bytes)),
                );
                cap.set_turn_sense(
                    is_station_own_mesh_frame(&transmission.frame().bytes)
                        || transmission
                            .follower_frame()
                            .is_some_and(|follower| is_station_own_mesh_frame(&follower.bytes)),
                    capacity_wall,
                    capacity_clock,
                );
            }
            let control_only = is_mesh_control_frame(&transmission.frame().bytes)
                && transmission
                    .follower_frame()
                    .is_none_or(|follower| is_mesh_control_frame(&follower.bytes));
            let stale_gap = control_only
                && !control_may_bypass
                && write_state.radio_capacity.as_ref().is_some_and(|cap| {
                    cap.turn_gated()
                        && !cap.turn_gap_fresh(
                            capacity_wall,
                            capacity_clock,
                            MESH_CONTROL_GAP_WINDOW_MS,
                        )
                });
            let readback = transmission
                .frame()
                .bytes
                .get(4..transmission.frame().bytes.len().saturating_sub(4))
                .is_some_and(abort_readback_query)
                && transmission.follower_frame().is_none();
            let slot_bytes = transmission.frame().bytes.len()
                + link_header
                + transmission
                    .follower_frame()
                    .map_or(0, |follower| follower.bytes.len() + link_header);
            // Link version 2: a mesh write no window of this link can carry
            // is dropped once, with one log line (row A4), instead of being
            // held at the head of the queue for ever. A write carrying an
            // ABORT (an RRLS operator's command-proxy Abort included) is never
            // dropped: a manual ABORT always goes through. If it is that
            // large it starts at the window's opening and runs late, logged.
            let impossible = write_state.radio_capacity.as_ref().and_then(|cap| {
                cap.slot_write_impossible(slot_bytes, false, capacity_wall, capacity_clock)
            });
            let carries_abort = mesh_write_carries_abort(
                &transmission.frame().bytes,
                transmission.follower_frame().map(|f| &f.bytes[..]),
            );
            if let Some((owner, largest)) = impossible.filter(|_| !carries_abort) {
                if let Some(cap) = write_state.radio_capacity.as_mut() {
                    cap.set_turn_bypass(false);
                }
                slot_grid::note_size_refusal(owner, slot_bytes as u64, largest);
                shared
                    .lock()
                    .unwrap()
                    .drop_bounded_transmission(transmission);
                continue;
            }
            let late_abort = impossible.filter(|_| carries_abort);
            let refused = stale_gap
                || write_state.radio_capacity.as_ref().is_some_and(|cap| {
                    !cap.turn_bypassed()
                        && if late_abort.is_some() {
                            !cap.late_abort_write_may_start(capacity_wall, capacity_clock)
                        } else {
                            !cap.slot_write_fits(slot_bytes, capacity_wall, capacity_clock)
                        }
                })
                || write_state.radio_capacity.as_ref().is_some_and(|cap| {
                    if readback {
                        return !cap.ready_for(capacity_wall, capacity_clock, true);
                    }
                    if let Some((id, receipt)) = transmission.single_control_contract() {
                        if receipt {
                            return !cap.ready_for_receipt(
                                capacity_wall,
                                capacity_clock,
                                id,
                                transmission.frame().bytes.len() + link_header,
                            );
                        }
                        let bytes = &transmission.frame().bytes;
                        let canonical = bytes
                            .get(4..bytes.len().saturating_sub(4))
                            .and_then(|body| radio_batch_control_contract(254, body))
                            == Some((id, false));
                        return if canonical {
                            !cap.ready_for_command(
                                capacity_wall,
                                capacity_clock,
                                id,
                                bytes.len() + link_header,
                                true,
                            )
                        } else {
                            !cap.ready_for_existing_command(
                                capacity_wall,
                                capacity_clock,
                                id,
                                bytes.len() + link_header,
                                true,
                            )
                        };
                    }
                    !cap.ready_for(
                        capacity_wall,
                        capacity_clock,
                        transmission.closes_packet_batch() || owed_settings,
                    )
                });
            if refused {
                if let Some(cap) = write_state.radio_capacity.as_mut() {
                    cap.set_turn_bypass(false);
                }
                shared
                    .lock()
                    .unwrap()
                    .finish_bounded_transmission(transmission, false);
                break;
            }
            if let Some((owner, largest)) = late_abort {
                slot_grid::note_late_abort_write(owner, slot_bytes as u64, largest);
            }
            let frame_count = 1 + usize::from(transmission.follower_frame().is_some());
            let result = (|| -> TelemetryResult<()> {
                let framing = self.raw_uart_frame_wait.framing;
                let build =
                    |frame: &crate::rrls::Outgoing| framing.build(frame.command, &frame.bytes);
                let mut framed = build(transmission.frame())
                    .map_err(|_| TelemetryError::HandlerError("RRLS frame too large"))?;
                let mut lengths = [framed.len(), 0];
                let contracts = transmission.batch_contracts();
                if let Some(follower) = transmission.follower_frame() {
                    if contracts.is_none() {
                        return Err(TelemetryError::HandlerError("invalid RRLS control pair"));
                    }
                    let second = build(follower)
                        .map_err(|_| TelemetryError::HandlerError("RRLS frame too large"))?;
                    lengths[1] = second.len();
                    if framed.len() + second.len() > RADIO_COMMAND_BATCH_MAX_BYTES {
                        return Err(TelemetryError::HandlerError("RRLS control pair too large"));
                    }
                    framed.extend_from_slice(&second);
                }
                let mut accepted = 0;
                #[cfg(target_os = "linux")]
                let io_result = write_radio_counted(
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
                let io_result = write_radio_counted(
                    self.recovery.is_some(),
                    &framed,
                    &mut accepted,
                    |wire, accepted| {
                        write_all_std_counted(&mut self.inner, wire, accepted)
                            .and_then(|_| self.inner.flush())
                    },
                );
                shared
                    .lock()
                    .unwrap()
                    .note_settings_physical_prefix(&transmission, accepted);
                #[cfg(target_os = "linux")]
                if let Some(now) = virtual_wire_now
                    && accepted > 0
                {
                    write_state.wire.committed(now, accepted, self.baud_rate);
                }
                #[cfg(target_os = "linux")]
                let virtual_stop_us = virtual_wire_now.map(|_| write_state.wire.stop_us());
                if io_result.is_ok() {
                    #[cfg(target_os = "linux")]
                    let end = virtual_stop_us;
                    #[cfg(not(target_os = "linux"))]
                    let end = None;
                    crate::telemetry_task::note_frame_written(
                        self.side_id,
                        crate::rrls::sdk_payload_of(&transmission.frame().bytes),
                        end,
                        lengths[1],
                        self.baud_rate,
                    );
                    if let Some(follower) = transmission.follower_frame() {
                        crate::telemetry_task::note_frame_written(
                            self.side_id,
                            crate::rrls::sdk_payload_of(&follower.bytes),
                            end,
                            0,
                            self.baud_rate,
                        );
                    }
                    #[cfg(target_os = "linux")]
                    let model_stop = virtual_stop_us;
                    #[cfg(not(target_os = "linux"))]
                    let model_stop = None;
                    shared
                        .lock()
                        .unwrap()
                        .note_settings_counted_drain(&transmission, model_stop);
                }
                if accepted > 0 {
                    write_state.mesh_control_held = None;
                }
                if accepted > 0
                    && let Some(capacity) = &mut write_state.radio_capacity
                {
                    let mut joined_packet = false;
                    if lengths[1] > 0 {
                        capacity.committed_command_batch(
                            capacity_wall,
                            capacity_clock,
                            lengths,
                            accepted,
                        );
                    } else if let Some((id, receipt)) = transmission.single_control_contract() {
                        if receipt {
                            joined_packet = capacity.committed_receipt(
                                capacity_wall,
                                capacity_clock,
                                id,
                                framed.len(),
                                accepted,
                                io_result.is_ok(),
                            );
                        } else {
                            joined_packet = capacity.committed_command(
                                capacity_wall,
                                capacity_clock,
                                (id, framed.len()),
                                true,
                                accepted,
                                io_result.is_ok(),
                            );
                        }
                    } else {
                        capacity.committed(capacity_wall, capacity_clock, accepted);
                    }
                    capacity.drained(Instant::now());
                    #[cfg(target_os = "linux")]
                    if let Some(stop_us) = virtual_stop_us {
                        capacity.drained_virtual(stop_us);
                    }
                    let mut promoted = false;
                    let mut receipt_promoted = false;
                    let contract = transmission.boundary_contract();
                    if io_result.is_ok() && transmission.closes_packet_batch() && !joined_packet {
                        if let Some(contracts) = contracts {
                            (promoted, receipt_promoted) = capacity.close_control_batch(
                                capacity_wall,
                                capacity_clock,
                                contracts,
                            );
                        } else {
                            promoted = capacity.close_packet_batch_for_contract(
                                capacity_wall,
                                capacity_clock,
                                contract,
                            );
                            receipt_promoted =
                                promoted && contract.is_some_and(|(_, receipt)| receipt);
                        }
                    }
                    if promoted {
                        if let Some((id, receipt)) = transmission.single_control_contract() {
                            if receipt {
                                capacity.allow_single_receipt_tail(id, framed.len());
                            } else {
                                capacity.allow_single_command_tail(id, framed.len());
                            }
                        } else if let Some([(first, false), (second, false)]) = contracts {
                            capacity.allow_command_batch_tail([first, second], framed.len());
                        }
                    }
                    capacity.certify_completed_ordinary_owner(
                        framed.len(),
                        io_result.is_ok()
                            && transmission.completed_ordinary_owner_bytes() == framed.len(),
                    );
                    if io_result.is_ok() {
                        capacity.note_successful_ordinary_service(
                            transmission.successful_ordinary_service_bytes(),
                        );
                    }
                    if receipt_promoted {
                        shared
                            .lock()
                            .unwrap()
                            .note_receipt_packet_boundary(capacity.packet_idle_service_bytes());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(contracts) = contracts {
                            for contract in contracts {
                                trace_virtual_uart_admission(
                                    "mesh-pair",
                                    self.side_id,
                                    Some(contract),
                                    virtual_wire_now,
                                    capacity_clock,
                                    virtual_stop_us,
                                    capacity.next_packet_virtual_ms(),
                                    #[cfg(test)]
                                    (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                                    promoted,
                                    framed.len(),
                                    accepted,
                                    io_result.is_ok(),
                                );
                            }
                        } else {
                            trace_virtual_uart_admission(
                                "mesh",
                                self.side_id,
                                contract,
                                virtual_wire_now,
                                capacity_clock,
                                virtual_stop_us,
                                capacity.next_packet_virtual_ms(),
                                #[cfg(test)]
                                (capacity.next_air_virtual_ms(), capacity.airtime_config()),
                                promoted,
                                framed.len(),
                                accepted,
                                io_result.is_ok(),
                            );
                        }
                    }
                }
                io_result?;
                Ok(())
            })();
            // On the locked grid a bypassing mesh write is an Abort in the
            // safety slot, admitted by the slot's budget, not its length.
            if result.is_ok()
                && let Some((owner, phase)) = write_state
                    .radio_capacity
                    .as_ref()
                    .filter(|cap| {
                        cap.turn_bypassed() && cap.turn_slots_locked(capacity_wall, capacity_clock)
                    })
                    .and_then(|cap| cap.safety_slot_at(capacity_wall, capacity_clock))
            {
                safety_writes.push((
                    owner,
                    phase,
                    slot_bytes as u64,
                    slot_grid::local_ms(capacity_wall, capacity_clock),
                ));
            }
            if let Some(cap) = write_state.radio_capacity.as_mut() {
                cap.set_turn_bypass(false);
            }
            let ordinary_bytes = if result.is_ok() {
                transmission.ordinary_background_service_bytes()
            } else {
                0
            };
            if result.is_ok() {
                progress.physical_completed = true;
                if ordinary_bytes > 0 {
                    let overhead = rfd_profile::active()
                        .map_or(0, |p| p.transport.frame_overhead_bytes as usize);
                    progress.ordinary_charge = progress
                        .ordinary_charge
                        .saturating_add(ordinary_bytes.saturating_add(overhead));
                }
            }
            shared
                .lock()
                .unwrap()
                .finish_bounded_transmission(transmission, result.is_ok());
            result?;
            serviced_frames += frame_count;
        }
        for (owner, phase, bytes, local) in safety_writes {
            slot_grid::note_safety_write(owner, phase, bytes, local);
        }
        Ok(progress)
    }
    pub(super) fn try_take_framed_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        if self.rx_buf.len() < 2 {
            return Ok(None);
        }

        let frame_len = u16::from_le_bytes([self.rx_buf[0], self.rx_buf[1]]) as usize;
        if frame_len == 0 || frame_len > MAX_PACKET_SIZE {
            self.rx_buf.clear();
            return Err(TelemetryError::HandlerError(
                "invalid frame length from comms",
            ));
        }

        let total_len = 2 + frame_len;
        if self.rx_buf.len() < total_len {
            return Ok(None);
        }

        let payload = self.rx_buf[2..total_len].to_vec();
        self.rx_buf.drain(..total_len);
        Ok(Some(payload))
    }
    pub(super) fn try_take_raw_uart_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        if self.recovery.is_some() {
            self.drain_recovery_frames()?;
        } else {
            let _ = drain_raw_uart_buffered_frames(
                &mut self.rx_buf,
                &mut self.raw_uart_frame_wait,
                &mut self.raw_uart_data_frames,
                &mut self.raw_uart_data_trailing,
                &mut self.radio_window_updates,
                &self.protocol,
            )?;
        }
        let frame = self.raw_uart_data_frames.pop_front();
        self.last_take_trailing = if frame.is_some() {
            self.raw_uart_data_trailing.pop_front().unwrap_or(0)
        } else {
            0
        };
        Ok(frame)
    }
    pub(super) fn try_take_packet(&mut self) -> TelemetryResult<Option<Vec<u8>>> {
        match self.protocol {
            SerialProtocol::PacketFramed => self.try_take_framed_packet(),
            SerialProtocol::RawUart => self.try_take_raw_uart_packet(),
        }
    }
    pub(super) fn process_buffered_payloads_with_budget(
        &mut self,
        packet_sink: &mut dyn FnMut(Vec<u8>),
        max_packets: usize,
    ) -> TelemetryResult<bool> {
        let mut processed_any = false;
        let mut remaining = max_packets.max(1);

        while remaining > 0 {
            let Some(payload) = self.try_take_packet()? else {
                break;
            };
            processed_any = true;
            remaining -= 1;
            // Transport fragments and compact references are not standalone
            // canonical packets. The owning router validates/reassembles them.
            maybe_log_raw_uart_decoded(&payload, &self.protocol);
            self.invalidate_retry_on_metadata(&payload);
            packet_sink(payload);
        }

        Ok(processed_any)
    }
    pub(super) fn process_buffered_packets(
        &mut self,
        router: &Router,
        side_id: RouterSideId,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<bool> {
        let mut processed_any = false;

        while let Some(payload) = self.try_take_packet()? {
            processed_any = true;
            // The serial envelope has already validated framing, length, and CRC.
            // Do not require its payload to be a complete canonical SEDSNet packet:
            // sides configured with `with_small_packet_transport` carry fragments
            // here, and the router owns their validation and reassembly.  Rejecting
            // fragments here prevents discovery from ever crossing the radio link.
            self.invalidate_retry_on_metadata(&payload);
            // The read instant is when the last buffered byte arrived; this
            // frame's last byte arrived its trailing bytes earlier (a burst
            // read at once would otherwise stamp every frame at its end).
            let rx_ns = self.last_rx_read.map(|stamp| {
                frame_rx_ns(
                    crate::telemetry_task::router_rx_ns(router, stamp),
                    self.last_take_trailing,
                    self.baud_rate,
                )
            });
            queue_uart_router_payload_at(
                router,
                side_id,
                &payload,
                &self.protocol,
                packet_tap,
                rx_ns,
            )?;
        }
        Ok(processed_any)
    }
}
