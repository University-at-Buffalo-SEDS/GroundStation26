//! `TxQueueBudget` admission, completion, parking and draining.

use super::*;

impl TxQueueBudget {
    pub(super) fn try_send_admit(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        payload: &[u8],
        lease: Option<&sedsnet::router::PackedWriteLease>,
        activity: Option<&Arc<TransportTxActivity>>,
        stage: &mut RefusalStage,
    ) -> sedsnet::TelemetryResult<()> {
        if payload.is_empty() {
            return Err(sedsnet::TelemetryError::HandlerError(
                "empty transport write",
            ));
        }
        // A retired automatic ABORT is accepted and dropped: it never reaches
        // the air, and each dropped offer spends one of the SDK's retries.
        if crate::abort_retirement::suppress_write(payload) {
            return Ok(());
        }
        // Accepted and dropped on the radio only: the station answers these.
        if self.short_lookahead && station_answered_request(payload) {
            self.station_answered_requests
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        // Earlier parked frames go first; they keep the side's wire order.
        self.drain_parked();
        if self.short_lookahead {
            // Learn whether a chunk transfer wraps a template install.
            let _ = self.chunk_kind(payload);
        }
        let priority = radio_transport_priority(priority, payload);
        let priority = if self.short_lookahead {
            radio_lane_priority(priority, payload)
        } else {
            priority
        };
        let sdt_type = (self.short_lookahead
            && sedsnet::side_peek::is_side_transport_frame(payload))
        .then(|| self.recovery_classifier.peek_type(payload))
        .flatten();
        let priority = match sdt_type {
            Some(ty) if ty == crate::telemetry_schema::data_type("HEARTBEAT") => LIVENESS_PRIORITY,
            Some(
                sedsnet::config::DataType::TimeSyncAnnounce
                | sedsnet::config::DataType::TimeSyncRequest
                | sedsnet::config::DataType::TimeSyncResponse,
            ) => TIME_SYNC_PRIORITY,
            _ => priority,
        };
        let mut commands = (priority >= 16
            && payload.len() <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES
            && crate::comms::is_radio_batch_command(255, payload))
        .then(|| {
            self.pending_commands
                .lock()
                .expect("pending radio commands poisoned")
        });
        if commands.as_ref().is_some_and(|commands| {
            commands
                .iter()
                .any(|(queued_priority, bytes)| *queued_priority == priority && bytes == payload)
        }) {
            // Radio: the identical command still waiting is written first (a
            // failed write requeues that same allocation), so the retry is
            // accepted and dropped instead of being refused on every router
            // pass (24k refusals on the bench Pi). The original owner is
            // kept. Wired sides keep the refusal.
            if self.short_lookahead {
                self.coalesced_frames.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            // The router retains this retry on transient refusal. Reporting
            // success here would invent another accepted transport owner;
            // discarding the original would risk losing the command.
            *stage = RefusalStage::DuplicateCommand;
            return Err(sedsnet::TelemetryError::Io("side tx busy"));
        }
        // Radio: a canonical frame whose identical bytes are already parked
        // (a reliable retransmission offered while the first copy waits) is
        // the same transmission. SDT frames are never compared: identical
        // compact bytes are distinct frames of a stateful stream.
        if self.short_lookahead
            && !sedsnet::side_peek::is_side_transport_frame(payload)
            && self
                .parked
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.bytes == payload)
        {
            self.coalesced_frames.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        // Side callbacks receive schema chunks individually. Once the first
        // chunk is admitted, finish that transfer even when it crosses the
        // normal queue target; otherwise every retry can stall at chunk two.
        // These are locally generated side-transport chunks (not RX input).
        let continuation = if let Some(chunk) = sedsnet::side_peek::side_chunk_unchecked(payload) {
            let index = usize::from(chunk.index);
            let total = usize::from(chunk.total);
            // Smaller airtime chunks must not reduce the existing 64 KiB
            // byte allowance for a dynamic schema. Keep a separate bounded
            // frame count; the aggregate byte ceiling below still applies.
            if total == 0 || total > 512 || index >= total || payload.len() > 1024 {
                return Err(sedsnet::TelemetryError::HandlerError(
                    "radio chunk transfer exceeds budget",
                ));
            }
            index != 0
        } else {
            false
        };
        // Discovery uses priority 254. ACKs (255) and board commands have
        // their own bounded allowance, even while accepted schema chunks
        // exceed the ordinary target. Ownership still lasts until the write.
        // Radio only: the router keeps a rate-refused request and retries it.
        if self.short_lookahead
            && is_managed_variable_request(payload)
            && !self.managed_request_admissible()
        {
            *stage = RefusalStage::ManagedRequestRate;
            return Err(sedsnet::TelemetryError::Io("side tx busy"));
        }
        let control = uses_command_reserve(priority, payload);
        *stage = if control {
            RefusalStage::ControlBudget
        } else {
            RefusalStage::OrdinaryBudget
        };
        let receipt = (self.short_lookahead && control && is_delivery_receipt(payload))
            .then(|| receipt_key(payload))
            .flatten();
        if let Some(key) = receipt
            && self
                .pending_receipts
                .lock()
                .unwrap()
                .iter()
                .any(|(_, _, k)| *k == key)
        {
            // The identical receipt already waiting will be written first.
            self.coalesced_receipts.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if control {
            // Receipts are essential but must leave room for a new operator
            // command. Keep the same aggregate bound and retain refused frames
            // in the router; never discard an accepted receipt.
            // Radio: bounded by airtime once the paced rate is known, so a
            // receipt or command never waits behind seconds of control frames.
            let limit = if self.short_lookahead {
                self.control_cap_bytes()
            } else {
                self.limit
            };
            let allowance = if is_delivery_receipt(payload) {
                limit.saturating_sub((limit / 4).min(256))
            } else {
                limit
            };
            if self
                .pending_control
                .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                    pending
                        .checked_add(payload.len())
                        .filter(|total| *total <= allowance)
                })
                .is_err()
            {
                return self.drop_replaceable_or_refuse(payload);
            }
        } else {
            let kind = self.recovery_classifier.peek_type(payload);
            // Radio only: the wired budget has no reservation or headroom.
            // The station heartbeat (FC GND_TIMEOUT 3 s) also gets the
            // protected headroom, so bulk SDT in the writer cannot hold it.
            let protected = self.short_lookahead
                && (is_protected_type(kind)
                    || priority == LIVENESS_PRIORITY
                    || priority == TIME_SYNC_PRIORITY);
            let allowance = self
                .ordinary_limit
                .saturating_add(if continuation && !self.short_lookahead {
                    64 * 1024
                } else {
                    0
                })
                .saturating_add(if protected {
                    PROTECTED_ORDINARY_HEADROOM
                } else {
                    0
                });
            let starving = !protected
                && (payload.len() > self.ordinary_limit / 2 || must_not_starve_type(kind));
            // Radio with a park: no reservation. Every frame the writer cannot
            // take yet waits in order in the park, so holding room for a
            // refused large frame only refused other offers (157k on the
            // bench Pi).
            let reserved_for_large = if protected || self.park_frames > 0 {
                0
            } else {
                self.large_reservation(starving, kind)
            };
            // Nothing may pass a parked frame: compact SDT frames depend on
            // the templates of the frames accepted before them.
            let behind_parked = self.short_lookahead && !self.parked.lock().unwrap().is_empty();
            let admitted = if behind_parked {
                Err(0)
            } else {
                self.pending_ordinary
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                        pending
                            .checked_add(payload.len())
                            .filter(|total| *total + reserved_for_large <= allowance)
                    })
            };
            // A managed-variable request already passed its rate share
            // above (refusals for the share stay with the router); like any
            // ordinary frame it then queues behind parked frames instead of
            // being refused on every pass and never sent.
            if admitted.is_err() && self.short_lookahead {
                drop(commands.take());
                if let Some(result) = self.try_park(
                    sender,
                    priority,
                    payload,
                    lease,
                    activity,
                    protected,
                    reserved_for_large,
                ) {
                    if result.is_ok() && starving && reserved_for_large == 0 {
                        self.clear_large_waiter();
                    }
                    *stage = RefusalStage::TransportBusy;
                    return result;
                }
            }
            if admitted.is_err() {
                if reserved_for_large != 0 {
                    *stage = RefusalStage::LargeFrameReservation;
                } else if starving && self.park_frames == 0 {
                    self.note_large_waiter(payload.len(), kind);
                }
                return self.drop_replaceable_or_refuse(payload);
            }
            if starving && reserved_for_large == 0 {
                self.clear_large_waiter();
            }
        }
        let ceiling = if self.short_lookahead {
            self.limit.saturating_add(self.ordinary_limit)
        } else if control {
            self.limit.saturating_mul(2).saturating_add(64 * 1024)
        } else {
            self.limit
                .saturating_add(if continuation { 64 * 1024 } else { 0 })
        };
        *stage = RefusalStage::AggregateCeiling;
        let reserved = self
            .pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                pending
                    .checked_add(payload.len())
                    .filter(|total| *total <= ceiling)
            })
            .map_err(|_| sedsnet::TelemetryError::Io("side tx busy"));
        if let Err(error) = reserved {
            if control {
                self.pending_control
                    .fetch_sub(payload.len(), Ordering::AcqRel);
            } else {
                self.pending_ordinary
                    .fetch_sub(payload.len(), Ordering::AcqRel);
            }
            return Err(error);
        }
        if let Some(commands) = &mut commands {
            commands.push((priority, payload.to_vec()));
        }
        drop(commands);
        let owned = payload.to_vec();
        let identity = (owned.as_ptr() as usize, owned.len());
        if self.is_time_sync(payload) {
            self.note_time_sync(
                &owned,
                TxDeadline::now().after(Duration::from_millis(STALE_TIME_SYNC_MS)),
            );
        }
        if let Some(key) = receipt {
            self.pending_receipts
                .lock()
                .unwrap()
                .push((identity.0, identity.1, key));
        }
        // The receiver may pop immediately, but every worker takes this lock
        // before IO. Publish admission/progress atomically with actual channel
        // acceptance; a closed channel never admits the SDK offer.
        *stage = RefusalStage::TransportBusy;
        let mut records = self.write_leases.lock().unwrap();
        let offer = |bytes| {
            sender
                .send((priority, bytes))
                .map_err(|_| sedsnet::TelemetryError::HandlerError("radio tx queue closed"))
        };
        let accepted = if let Some(activity) = activity {
            activity.try_enqueue_owned(self.recovery_classifier.classify(payload), owned, offer)
        } else {
            // Learn accepted templates for the protected-type lookup above.
            offer(owned).inspect(|()| {
                self.recovery_classifier.classify(payload);
            })
        };
        if let Err(error) = accepted {
            drop(records);
            self.complete(priority, payload);
            return Err(error);
        }
        if let Some(lease) = lease {
            match lease.admit() {
                Ok(()) => records.push((identity.0, identity.1, lease.clone())),
                // Queue acceptance is irrevocable. A future tracker error may
                // disable pruning, never manufacture a failed physical owner.
                Err(error) => log::warn!("radio write tracking unavailable: {error}"),
            }
        }
        drop(records);
        if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some() {
            log::info!(
                "full-bay transport admitted sim={:?} priority={} len={} type={:?}",
                crate::simulation_clock_ms(),
                priority,
                payload.len(),
                serialize::peek_frame_info_unchecked(payload).map(|info| info.envelope.ty)
            );
        }
        Ok(())
    }
    pub(super) fn write_lease(&self, payload: &[u8]) -> Option<sedsnet::router::PackedWriteLease> {
        self.write_leases
            .lock()
            .unwrap()
            .iter()
            .find(|(address, len, _)| {
                *address == payload.as_ptr() as usize && *len == payload.len()
            })
            .map(|(_, _, lease)| lease.clone())
    }
    pub(super) fn complete(&self, priority: u8, payload: &[u8]) {
        self.forget_time_sync(payload);
        {
            let mut receipts = self.pending_receipts.lock().unwrap();
            if let Some(index) = receipts.iter().position(|(address, len, _)| {
                *address == payload.as_ptr() as usize && *len == payload.len()
            }) {
                receipts.swap_remove(index);
            }
        }
        let mut leases = self.write_leases.lock().unwrap();
        if let Some(index) = leases.iter().position(|(address, len, _)| {
            *address == payload.as_ptr() as usize && *len == payload.len()
        }) {
            leases.swap_remove(index);
        }
        drop(leases);
        if priority >= 16 && payload.len() <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES {
            let mut commands = self
                .pending_commands
                .lock()
                .expect("pending radio commands poisoned");
            if let Some(index) = commands.iter().position(|(queued_priority, bytes)| {
                *queued_priority == priority && bytes == payload
            }) {
                commands.swap_remove(index);
            }
        }
        let len = payload.len();
        self.pending.fetch_sub(len, Ordering::AcqRel);
        if uses_command_reserve(priority, payload) {
            self.pending_control.fetch_sub(len, Ordering::AcqRel);
        } else {
            self.pending_ordinary.fetch_sub(len, Ordering::AcqRel);
        }
        self.completions.fetch_add(1, Ordering::Release);
        self.drain_parked();
    }
    /// (refusals, admissions, completions) so far.
    pub(super) fn activity_counters(&self) -> (u64, u64, u64) {
        let r = &self.refusals;
        let refusals = [
            &r.duplicate_command,
            &r.control_budget,
            &r.ordinary_budget,
            &r.aggregate_ceiling,
            &r.large_frame_reservation,
            &r.managed_request_rate,
            &r.transport_busy,
            &r.other,
        ]
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .sum();
        (
            refusals,
            self.admissions.load(Ordering::Relaxed),
            self.completions.load(Ordering::Acquire),
        )
    }
    /// Accept a frame the writer allowance cannot take yet. None when the
    /// park is full (the router keeps the frame and offers it again).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_park(
        &self,
        sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
        priority: u8,
        payload: &[u8],
        lease: Option<&sedsnet::router::PackedWriteLease>,
        activity: Option<&Arc<TransportTxActivity>>,
        protected: bool,
        reserved_for_large: usize,
    ) -> Option<sedsnet::TelemetryResult<()>> {
        if self.park_frames == 0 {
            return None;
        }
        let _ = reserved_for_large;
        let replaceable = self.replaceable(payload);
        let install = self.replaceable_install(payload);
        let shed_stream = replaceable.map(|(stream, _)| stream).or(install);
        let (chunk, chunk_dictionary) = self.chunk_kind(payload);
        let mut parked = self.parked.lock().unwrap();
        // Only the newest of a stream is worth sending, and nothing
        // replaceable is sent once stale.
        self.drop_stale(&mut parked);
        if let Some(stream) = shed_stream {
            // A compact frame never replaces the install it depends on.
            while let Some(index) = parked
                .iter()
                .position(|p| p.shed_stream == Some(stream) && (install.is_some() || !p.install))
            {
                let frame = parked.remove(index).expect("index just found");
                self.retire_parked(frame);
            }
        }
        let cap = self.park_cap_bytes();
        // An empty park takes any one frame, so a frame larger than the
        // airtime cap still progresses.
        // A best-effort template install (heartbeat, time sync, telemetry)
        // is never refused for the airtime cap: only the newest install of
        // each template waits (superseded above), so this is bounded by the
        // number of templates. Refused, it was re-offered on every router
        // pass while schema chunks filled the park, and no heartbeat reached
        // the FC for seconds.
        // The station heartbeat likewise: only its newest frame waits.
        let cap =
            if install.is_some() || priority == LIVENESS_PRIORITY || priority == TIME_SYNC_PRIORITY
            {
                PARK_MAX_BYTES
            } else {
                cap
            };
        let fits = |parked: &VecDeque<Parked>| {
            parked.is_empty()
                || (parked.len() < self.park_frames
                    && parked.iter().map(|p| p.bytes.len()).sum::<usize>() + payload.len() <= cap)
        };
        while !fits(&parked) {
            // Oldest replaceable first; never a frame peers depend on.
            let Some(index) = parked.iter().position(|p| p.expires.is_some()) else {
                return None;
            };
            let frame = parked.remove(index).expect("index just found");
            self.retire_parked(frame);
        }
        let owned = payload.to_vec();
        let identity = (owned.as_ptr() as usize, owned.len());
        if self.is_time_sync(payload) {
            self.note_time_sync(
                &owned,
                TxDeadline::now().after(Duration::from_millis(STALE_TIME_SYNC_MS)),
            );
        }
        let mut records = self.write_leases.lock().unwrap();
        let mut park = |bytes: Vec<u8>| {
            parked.push_back(Parked {
                priority,
                bytes,
                protected,
                shed_stream,
                chunk,
                chunk_dictionary,
                expires: replaceable
                    .map(|(_, max_age)| TxDeadline::now().after(Duration::from_millis(max_age))),
                install: install.is_some(),
                lease: lease.cloned(),
                activity: activity.cloned(),
                sender: sender.clone(),
            });
            Ok(())
        };
        let accepted = if let Some(activity) = activity {
            activity.try_enqueue_owned(self.recovery_classifier.classify(payload), owned, park)
        } else {
            park(owned).inspect(|()| {
                self.recovery_classifier.classify(payload);
            })
        };
        if let Err(error) = accepted {
            return Some(Err(error));
        }
        if let Some(lease) = lease {
            match lease.admit() {
                Ok(()) => records.push((identity.0, identity.1, lease.clone())),
                Err(error) => log::warn!("radio write tracking unavailable: {error}"),
            }
        }
        drop(records);
        self.parked_total.fetch_add(1, Ordering::Relaxed);
        Some(Ok(()))
    }
    /// Unreliable, untargeted telemetry: a compact SDT reference (its
    /// template is already installed, so dropping it changes no peer state)
    /// or a canonical best-effort frame. Never discovery, time sync, managed
    /// variables, receipts, operator controls or anything reliable.
    pub(super) fn shed_stream(&self, payload: &[u8]) -> Option<u64> {
        use sedsnet::config::DataType;
        if sedsnet::side_peek::is_side_transport_frame(payload) {
            if !sedsnet::side_peek::is_side_compact_frame(payload) {
                return None;
            }
            let template = sedsnet::side_peek::side_template_id(payload)?;
            return self
                .recovery_classifier
                .peek_type(payload)
                .is_some_and(|ty| {
                    !is_protected_type(Some(ty))
                        && !is_operator_control_type(ty)
                        && !sedsnet::discovery::is_discovery_type(ty)
                        && !sedsnet::is_reliable_type(ty)
                })
                .then_some((1u64 << 40) | u64::from(template));
        }
        let info = serialize::peek_frame_info(payload).ok()?;
        let ty = info.envelope.ty;
        (info.reliable.is_none()
            && info.envelope.target_senders.is_empty()
            && !sedsnet::is_reliable_type(ty)
            && !sedsnet::discovery::is_discovery_type(ty)
            && !is_protected_type(Some(ty))
            && !is_operator_control_type(ty)
            && !matches!(
                ty,
                DataType::ManagedVariableRequest | DataType::ManagedVariableValue
            ))
        .then_some(u64::from(ty.as_u32()))
    }
    /// (is an SDT chunk, its transfer wraps a template install). Transfers
    /// are learned from their first chunk; an unknown one is conservative.
    pub(super) fn chunk_kind(&self, payload: &[u8]) -> (bool, bool) {
        let Some(chunk) = sedsnet::side_peek::side_chunk_unchecked(payload) else {
            return (false, false);
        };
        let id = u32::from(chunk.transfer);
        let index = chunk.index;
        let mut transfers = self.chunk_transfers.lock().unwrap();
        if index == 0 {
            let dictionary = sedsnet::side_peek::is_side_full_frame(chunk.payload);
            transfers.retain(|(known, _)| *known != id);
            if transfers.len() >= 32 {
                transfers.pop_front();
            }
            transfers.push_back((id, dictionary));
            return (true, dictionary);
        }
        (
            true,
            transfers
                .iter()
                .find(|(known, _)| *known == id)
                .is_none_or(|(_, d)| *d),
        )
    }
    pub(super) fn forget_write_lease(&self, payload: &[u8]) {
        let mut leases = self.write_leases.lock().unwrap();
        if let Some(index) = leases.iter().position(|(address, len, _)| {
            *address == payload.as_ptr() as usize && *len == payload.len()
        }) {
            leases.swap_remove(index);
        }
    }
    /// Hand parked frames to the writer, oldest first, while they fit the
    /// ordinary allowance. A frame the router retired meanwhile is dropped.
    pub(super) fn drain_parked(&self) {
        if !self.short_lookahead {
            return;
        }
        let mut parked = self.parked.lock().unwrap();
        self.drop_stale(&mut parked);
        loop {
            // Chunks never change the compact dictionary unless they wrap a
            // template install, so other frames may pass them: a schema
            // transfer (seconds of airtime) cannot hold a heartbeat or time
            // sync. Turns alternate so the transfer still progresses.
            let first_chunk = parked.iter().position(|p| p.chunk);
            let first_other = parked.iter().enumerate().position(|(i, p)| {
                !p.chunk
                    && (!sedsnet::side_peek::is_side_transport_frame(&p.bytes)
                        || !parked
                            .iter()
                            .take(i)
                            .any(|earlier| earlier.chunk_dictionary))
            });
            let chunk_turn = self.park_chunk_turn.load(Ordering::Relaxed);
            let liveness = liveness_compact_index(
                parked.iter().map(|p| (p.priority, &p.bytes[..])),
                LIVENESS_PRIORITY,
            )
            .or_else(|| {
                liveness_compact_index(
                    parked.iter().map(|p| (p.priority, &p.bytes[..])),
                    TIME_SYNC_PRIORITY,
                )
            });
            let index = if let Some(index) = liveness {
                index
            } else {
                match (first_other, first_chunk) {
                    (Some(other), Some(chunk)) => {
                        if chunk_turn {
                            chunk
                        } else {
                            other
                        }
                    }
                    (Some(other), None) => other,
                    (None, Some(chunk)) => chunk,
                    (None, None) => break,
                }
            };
            let front = &parked[index];
            if front
                .lease
                .as_ref()
                .is_some_and(|lease| lease.discard_if_retired())
                || crate::abort_retirement::suppress_write(&front.bytes)
            {
                let frame = parked.remove(index).expect("index just chosen");
                self.forget_write_lease(&frame.bytes);
                if let Some(activity) = &frame.activity {
                    activity.complete_frame(&frame.bytes);
                }
                continue;
            }
            let len = front.bytes.len();
            let allowance = self.ordinary_limit
                + if front.protected {
                    PROTECTED_ORDINARY_HEADROOM
                } else {
                    0
                };
            if self
                .pending_ordinary
                .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                    pending.checked_add(len).filter(|total| *total <= allowance)
                })
                .is_err()
            {
                break;
            }
            let ceiling = self.limit.saturating_add(self.ordinary_limit);
            if self
                .pending
                .try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
                    pending.checked_add(len).filter(|total| *total <= ceiling)
                })
                .is_err()
            {
                self.pending_ordinary.fetch_sub(len, Ordering::AcqRel);
                break;
            }
            let frame = parked.remove(index).expect("index just chosen");
            self.park_chunk_turn.store(!frame.chunk, Ordering::Relaxed);
            if let Err(mpsc::error::SendError((_, bytes))) =
                frame.sender.send((frame.priority, frame.bytes))
            {
                self.pending.fetch_sub(len, Ordering::AcqRel);
                self.pending_ordinary.fetch_sub(len, Ordering::AcqRel);
                self.forget_write_lease(&bytes);
                if let Some(activity) = &frame.activity {
                    activity.complete_frame(&bytes);
                }
            }
        }
    }
}
