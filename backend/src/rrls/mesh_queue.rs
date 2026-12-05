//! `Mesh` queue: clearing, discovery, dependencies and enqueueing.

use super::*;

impl Mesh {
    pub(super) fn clear(&mut self) {
        self.active_cancelled |= self.active_transmission.is_some() && !self.active_survives_clear;
        let old = self.queue.len();
        let mut removed_bytes = 0;
        let framing = &mut self.settings_framing;
        self.queue.retain(|q| {
            let keep = matches!(
                kind_of(&q.frame.bytes),
                Some(POSITION)
                    | Some(VOICE)
                    | Some(SETTINGS)
                    | Some(HOST_CONTROL)
                    | Some(BUDGET_CONTROL)
                    | Some(RF_PROFILE_CONTROL)
            );
            if !keep {
                removed_bytes += q.frame.bytes.len();
                if q.settings_origin == SettingsOrigin::FramingOffer
                    && let Some((_, body)) = decode(&q.frame.bytes)
                    && let Some(state) = framing.as_mut()
                {
                    state.offer_pending(body, false);
                }
            }
            keep
        });
        self.dropped += (old - self.queue.len()) as u64;
        // An active write is outside this queue and remains owned/charged.
        // Only bytes actually removed above release their reservation.
        self.bytes -= removed_bytes;
    }
    pub(super) fn independent_discovery(frame: &Outgoing) -> bool {
        if !matches!(kind_of(&frame.bytes), Some(DOWN_DATA) | Some(AV_BAY_DATA)) {
            return false;
        }
        let Some(body) = payload_unchecked(&frame.bytes) else {
            return false;
        };
        // Canonical snapshots have no SDT dictionary/chunk dependency. Never
        // classify ground SDT through the avionics-side template namespace.
        !sedsnet::side_peek::is_side_transport_frame(body)
            && sedsnet::wire_format::peek_frame_info(body).is_ok_and(|packet| {
                packet.envelope.ty == sedsnet::config::DataType::DiscoveryAddress
            })
    }
    pub(super) fn sdt_dependency(frame: &Outgoing) -> (u8, u32) {
        if !matches!(kind_of(&frame.bytes), Some(DOWN_DATA) | Some(AV_BAY_DATA)) {
            return (0, 0);
        }
        let Some(bytes) = payload_unchecked(&frame.bytes) else {
            return (0, 0);
        };
        if !sedsnet::side_peek::is_side_transport_frame(bytes) {
            return (0, 0);
        }
        if bytes.len() < 8 {
            return (2, 0);
        }
        let end = bytes.len() - 4;
        if crc(&bytes[..end]) != u32::from_le_bytes(bytes[end..].try_into().unwrap()) {
            return (2, 0);
        }
        // A chunk's template cannot be known without reassembly. It is a
        // conservative barrier within its explicit RR wire namespace.
        if sedsnet::side_peek::is_side_transport_chunk(bytes) {
            return (2, 0);
        }
        match sedsnet::side_peek::side_template_id(bytes) {
            Some(template) => (1, template),
            None => (2, 0),
        }
    }
    pub(super) fn queued_expired(&self, q: &Queued, now: u64) -> bool {
        // New context-bound budget owner only; application/control/source TTLs below are untouched.
        if Self::budget_kind(&q.frame.bytes) {
            return now < q.at || now.saturating_sub(q.at) > 8_000;
        }

        if q.settings_origin == SettingsOrigin::FramingOffer {
            return !decode(&q.frame.bytes).is_some_and(|(kind, body)| {
                kind == settings_framing::KIND
                    && self
                        .settings_framing
                        .as_ref()
                        .is_some_and(|state| state.offer_is_live(body, self.settings_context(now)))
            });
        }
        if self.settings_parent(q) {
            let state = self.settings_framing.as_ref().unwrap();
            if state.failed(
                settings_framing::OwnerId::of(&q.frame.bytes),
                continuous_clock::now(now),
            ) {
                return true;
            }
            if state.started(settings_framing::OwnerId::of(&q.frame.bytes)) {
                return false;
            }
        }
        now.saturating_sub(q.at)
            > if matches!(
                q.settings_origin,
                SettingsOrigin::Reply | SettingsOrigin::Background
            ) {
                5_000
            } else if kind_of(&q.frame.bytes) == Some(VOICE) {
                VOICE_EXPIRY_MS
            } else if kind_of(&q.frame.bytes) == Some(STATION_STATE) {
                crate::station_state::TTL_MS
            } else if q.independent_discovery() {
                3_000
            } else if kind_of(&q.frame.bytes) == Some(HOST_CONTROL) {
                // Sent once, never re-sent every 250 ms like a relayed uplink
                // control: it lives as long as the RRLS waits for a reply.
                crate::command_proxy::HOST_CONTROL_REPLY_MS
            } else if q.priority == 255 || kind_of(&q.frame.bytes) == Some(DOWN_DATA) {
                // Retain sparse reports through bounded sensor bursts. Relayed
                // downlink reliable state and receipts (board readbacks,
                // FLIGHT_STATE, ACKs at priority 254) get the same lifetime: they
                // are only useful if they arrive, and a late one is superseded,
                // never harmful. With 250 ms they expired in any relay capacity
                // gap while bulk telemetry survived. Uplink controls relayed to
                // the AV bay keep 250 ms below: the station retransmits them
                // every 250 ms. Stateful SDT fragments remain owned and ordered.
                1500
            } else {
                250
            }
    }
    #[cfg(test)]
    pub(crate) fn has_settings_parent_for_test(&self) -> bool {
        self.queue.iter().any(|queued| self.settings_parent(queued))
    }
    pub(crate) fn ordinary_background_state(&self) -> crate::comms::OrdinaryLaneState {
        use crate::comms::OrdinaryLaneState;
        let mut owned = false;
        for (index, queued) in self.queue.iter().enumerate() {
            if queued.priority >= 254 {
                continue;
            }
            if kind_of(&queued.frame.bytes) == Some(SETTINGS)
                && queued.settings_origin == SettingsOrigin::None
            {
                owned = true;
                continue;
            }
            if queued.settings_origin == SettingsOrigin::None && queued.closes_packet_batch() {
                // Unknown opaque ownership is retained conservatively; never
                // infer a metadata service contract from TC/CP-looking bytes.
                owned = true;
                continue;
            }
            owned = true;
            if self.dependency_ready(index) {
                return OrdinaryLaneState::Ready;
            }
        }
        if owned || self.active_transmission.is_some() {
            OrdinaryLaneState::Blocked
        } else {
            OrdinaryLaneState::Empty
        }
    }
    pub(super) fn budget_reservation_ready(&self, queued: &Queued, now: u64) -> bool {
        queued.budget_ever_reserved()
            || !Self::budget_kind(&queued.frame.bytes)
            || self
                .budget
                .as_ref()
                .is_some_and(|state| state.unreserved_revoke_ready(&queued.frame.bytes, now))
    }
    pub(super) fn dependency_ready(&self, index: usize) -> bool {
        if !self.budget_reservation_ready(&self.queue[index], self.now()) {
            return false;
        }
        if self.settings_parent(&self.queue[index])
            && self.settings_framing.as_ref().is_some_and(|state| {
                !state.selectable(settings_framing::OwnerId::of(
                    &self.queue[index].frame.bytes,
                ))
            })
        {
            return false;
        }
        let item = &self.queue[index];
        item.sdt_kind == 0
            || !self.queue.iter().take(index).any(|earlier| {
                kind_of(&earlier.frame.bytes) == kind_of(&item.frame.bytes)
                    && earlier.sdt_kind != 0
                    && (earlier.sdt_kind == 2
                        || item.sdt_kind == 2
                        || earlier.sdt_template == item.sdt_template)
            })
    }
    pub(crate) fn pending_recovery_control(&self) -> bool {
        self.active_recovery_control || self.queue.iter().any(|queued| queued.recovery_control())
    }
    pub(super) fn recovery_control_for_frame(
        &mut self,
        frame: &Outgoing,
        origin: SettingsOrigin,
    ) -> bool {
        let Some((kind, body)) = decode(&frame.bytes) else {
            return true;
        };
        match kind {
            DOWN_COMMAND | UP_COMMAND | AV_BAY_COMMAND | HOST_CONTROL => true,
            DOWN_DATA | UP_DATA | AV_BAY_DATA => self
                .classify_namespace(body, kind != DOWN_DATA)
                .is_none_or(|class| class.recovery_control),
            HEALTH | READY | POSITION | VOICE | BUDGET_CONTROL | RF_PROFILE_CONTROL
            | STATION_STATE => false,
            SETTINGS => origin != SettingsOrigin::FramingOffer,
            _ => true,
        }
    }
    pub(super) fn enqueue(&mut self, frame: Outgoing, priority: u8, now: u64) {
        self.enqueue_with_origin(frame, priority, now, SettingsOrigin::None);
    }
    pub(super) fn enqueue_with_origin(
        &mut self,
        frame: Outgoing,
        priority: u8,
        now: u64,
        origin: SettingsOrigin,
    ) -> bool {
        // A bounded receiver reply is protocol metadata for admission only.
        // Its physical priority remains0 and it never receives an early loan.
        let incoming_rank = if origin == SettingsOrigin::FramingOffer {
            507
        } else {
            u16::from(priority) * 2
        };
        if frame.bytes.len() > MAX_PAYLOAD + RR_CRC_OVERHEAD {
            self.dropped += 1;
            return false;
        }
        // GPS and health are current values, not history. Keep only the newest.
        if priority == 255
            && (kind_of(&frame.bytes) == Some(HEALTH)
                || !payload_unchecked(&frame.bytes)
                    .is_some_and(sedsnet::side_peek::is_side_transport_frame))
            && let Some(i) = self
                .queue
                .iter()
                .position(|q| q.priority == 255 && kind_of(&q.frame.bytes) == kind_of(&frame.bytes))
        {
            let old = self.queue.remove(i).unwrap();
            self.bytes -= old.frame.bytes.len();
            self.dropped += 1;
        }
        while self.queue.len() + usize::from(self.active_frame_count) >= MAX_FRAMES
            || self.bytes + frame.bytes.len() + self.settings_reserved_bytes() > MAX_BYTES
        {
            let Some((i, p)) = self
                .queue
                .iter()
                .enumerate()
                .filter(|(_, q)| !self.settings_parent(q))
                .map(|(i, q)| {
                    (
                        i,
                        if q.settings_origin == SettingsOrigin::FramingOffer
                            && !self.queued_expired(q, now)
                        {
                            507
                        } else {
                            u16::from(q.priority) * 2
                        },
                    )
                })
                // Background frames go first among equals.
                .min_by_key(|(i, rank)| {
                    (
                        *rank,
                        self.queue[*i].settings_origin != SettingsOrigin::Background,
                    )
                })
            else {
                // The only reservation may belong to an active serial write;
                // it cannot be evicted or admitted a second time.
                self.dropped += 1;
                return false;
            };
            if p > incoming_rank {
                self.dropped += 1;
                return false;
            }
            let old = self.queue.remove(i).unwrap();
            self.bytes -= old.frame.bytes.len();
            self.retire_settings_parent(&old);
            self.dropped += 1;
        }
        self.bytes += frame.bytes.len();
        let independent_discovery = Self::independent_discovery(&frame);
        let (sdt_kind, sdt_template) = Self::sdt_dependency(&frame);
        let recovery_control = self.recovery_control_for_frame(&frame, origin);
        let mut queued = Queued {
            settings_origin: origin,
            frame,
            at: now,
            priority,
            flags: 0,
            sdt_kind,
            sdt_template,
        };
        if recovery_control {
            queued.flags |= Queued::RECOVERY_CONTROL;
        }
        queued.set_independent_discovery(independent_discovery);
        self.queue.push_back(queued);
        true
    }
}
