//! `Mesh` transmissions: beginning and finishing each kind of turn.

use super::*;

impl Mesh {
    #[cfg(test)]
    pub(crate) fn begin_transmission(&mut self, now: u64) -> Option<Transmission> {
        self.begin_transmission_at_priority(now, 0)
    }
    #[cfg(test)]
    pub(crate) fn begin_transmission_at_priority(
        &mut self,
        now: u64,
        minimum_priority: u8,
    ) -> Option<Transmission> {
        self.begin_matching_transmission(now, minimum_priority, false)
    }
    #[cfg(test)]
    pub(crate) fn begin_critical_transmission(
        &mut self,
        now: u64,
        minimum_priority: u8,
    ) -> Option<Transmission> {
        self.begin_matching_transmission(now, minimum_priority, true)
    }
    /// Returning owner receipts may pass only already-forwarded command
    /// retries at the same priority. Fresh controls and opaque SDT/READY/GPS
    /// entries remain barriers; ownership, age and service credits are unchanged.
    pub(crate) fn prioritize_receipt_over_replays(&mut self, replayed: impl Fn(u64) -> bool) {
        if self.active_transmission.is_some() {
            return;
        }
        let Some(head) = self
            .queue
            .iter()
            .enumerate()
            .filter(|(i, item)| {
                !item.independent_discovery() && item.priority >= 254 && self.dependency_ready(*i)
            })
            .max_by_key(|(i, item)| (item.priority, std::cmp::Reverse(*i)))
            .map(|(i, _)| i)
        else {
            return;
        };
        let priority = self.queue[head].priority;
        if !Transmission::batch_contract(&self.queue[head])
            .is_some_and(|(id, receipt)| !receipt && replayed(id))
        {
            return;
        }
        for index in head + 1..self.queue.len() {
            let item = &self.queue[index];
            if item.independent_discovery() || item.priority < priority {
                continue;
            }
            if item.priority != priority || !self.dependency_ready(index) {
                break;
            }
            match Transmission::batch_contract(item) {
                Some((_, true)) => {
                    let receipt = self.queue.remove(index).unwrap();
                    self.queue.insert(head, receipt);
                    break;
                }
                Some((id, false)) if replayed(id) => {}
                _ => break,
            }
        }
    }
    /// One independent background reply; it never takes critical capacity/loans.
    pub(crate) fn begin_mode_reply_transmission(&mut self, now: u64) -> Option<Transmission> {
        self.begin_mode_reply(now, false)
    }
    /// The primary's owed settings turn (see radio_io SETTINGS_TURN_MS): one
    /// relay budget frame (the RRLS's grant), else one settings framing offer,
    /// else one station-mode reply, else one HOST_CONTROL reply to the RRLS,
    /// else one station-state copy, even while protected Mesh frames such as
    /// HEALTH wait for the normal path. Nothing else. A receipt stream that
    /// never lets background admission pass would otherwise hold these back
    /// for its whole length.
    pub(crate) fn begin_owed_settings_transmission(&mut self, now: u64) -> Option<Transmission> {
        if self.role != Role::Primary {
            return None;
        }
        // Alternate after a budget frame, so a budget frame queued on every
        // turn can never starve the settings it was added to carry.
        if self.owed_turn_was_budget
            && let Some(settings) = self
                .begin_framing_offer_transmission(now, 0)
                .or_else(|| self.begin_mode_reply(now, true))
                .or_else(|| self.begin_owed_host_control(now))
                .or_else(|| self.begin_station_state_transmission(now))
        {
            self.owed_turn_was_budget = false;
            return Some(settings);
        }
        if let Some(budget) = self.begin_paid_budget_transmission(now) {
            self.owed_turn_was_budget = true;
            return Some(budget);
        }
        self.owed_turn_was_budget = false;
        self.begin_framing_offer_transmission(now, 0)
            .or_else(|| self.begin_mode_reply(now, true))
            .or_else(|| self.begin_owed_host_control(now))
            .or_else(|| self.begin_station_state_transmission(now))
    }
    /// The primary's queued HOST_CONTROL reply, in the owed turn: written
    /// only when no SDK control is queued, the lane otherwise waited 1.4-3 s
    /// in idle (rrls_idle I4) while the RRLS waits REFRESH_REPLY_MS.
    pub(super) fn begin_owed_host_control(&mut self, now: u64) -> Option<Transmission> {
        if self.role != Role::Primary || self.active_transmission.is_some() {
            return None;
        }
        let index = self
            .queue
            .iter()
            .enumerate()
            .find(|(index, q)| {
                kind_of(&q.frame.bytes) == Some(HOST_CONTROL) && self.dependency_ready(*index)
            })
            .map(|(index, _)| index)?;
        if self.queued_expired(&self.queue[index], now) {
            let expired = self.queue.remove(index).unwrap();
            self.bytes -= expired.frame.bytes.len();
            self.dropped += 1;
            return None;
        }
        let id = self.next_transmission.checked_add(1)?;
        let queued = self.queue.remove(index).unwrap();
        self.next_transmission = id;
        self.active_transmission = Some(id);
        self.active_frame_count = 1;
        self.active_recovery_control = queued.recovery_control();
        self.active_fair_delta_bytes = 0;
        self.active_survives_clear = true;
        Some(Transmission {
            queued,
            follower: None,
            id,
            physical: None,
            settings_action: None,
        })
    }
    /// One queued station-state copy, alone (the owed settings turn).
    pub(super) fn begin_station_state_transmission(&mut self, now: u64) -> Option<Transmission> {
        if self.role != Role::Primary || self.active_transmission.is_some() {
            return None;
        }
        let index = self
            .queue
            .iter()
            .position(|q| kind_of(&q.frame.bytes) == Some(STATION_STATE))?;
        if self.queued_expired(&self.queue[index], now) {
            let old = self.queue.remove(index).unwrap();
            self.bytes -= old.frame.bytes.len();
            self.dropped += 1;
            return None;
        }
        let id = self.next_transmission.checked_add(1)?;
        let queued = self.queue.remove(index).unwrap();
        self.next_transmission = id;
        self.active_transmission = Some(id);
        self.active_frame_count = 1;
        self.active_recovery_control = false;
        self.active_fair_delta_bytes = 0;
        self.active_survives_clear = false;
        Some(Transmission {
            queued,
            follower: None,
            id,
            physical: None,
            settings_action: None,
        })
    }
    pub(super) fn begin_mode_reply(&mut self, now: u64, owed: bool) -> Option<Transmission> {
        self.observe_settings_framing(now);
        if self.role != Role::Primary
            || self.active_transmission.is_some()
            || (!owed
                && self
                    .queue
                    .iter()
                    .enumerate()
                    .any(|(i, q)| q.priority >= 254 && self.dependency_ready(i)))
        {
            return None;
        }
        let index = self
            .queue
            .iter()
            .enumerate()
            .find(|(index, q)| {
                q.settings_origin == SettingsOrigin::Reply && self.dependency_ready(*index)
            })
            .map(|(index, _)| index)?;
        if now < self.queue[index].at || now.saturating_sub(self.queue[index].at) > 5_000 {
            let expired = self.queue.remove(index).unwrap();
            self.bytes -= expired.frame.bytes.len();
            self.retire_settings_parent(&expired);
            self.dropped += 1;
            return None;
        }
        let id = self.next_transmission.checked_add(1)?;
        let queued = self.queue.remove(index).unwrap();
        let mut tx = Transmission {
            queued,
            follower: None,
            id,
            physical: None,
            settings_action: None,
        };
        if !self.prepare_settings_physical(&mut tx, now) {
            self.queue.push_back(tx.queued);
            return None;
        }
        self.next_transmission = id;
        self.active_transmission = Some(id);
        self.active_frame_count = 1;
        self.active_recovery_control = tx.recovery_control();
        self.active_survives_clear = true;
        self.active_fair_delta_bytes = 0;
        Some(tx)
    }
    /// Reserve at most two already-owned canonical controls. The second is
    /// the existing normal protected winner: never search past a higher SDT,
    /// READY or GPS entry, and never consume an ordinary/metadata service turn.
    pub(crate) fn begin_bounded_transmission(
        &mut self,
        now: u64,
        minimum_priority: u8,
        critical_only: bool,
        frame_budget: usize,
    ) -> Option<Transmission> {
        if frame_budget == 0 {
            return None;
        }
        let mut transmission =
            self.begin_matching_transmission(now, minimum_priority, critical_only)?;
        if frame_budget < 2
            || self.active_fair_delta_bytes != 0
            || Transmission::batch_contract(&transmission.queued).is_none()
        {
            return Some(transmission);
        }
        let candidate = self
            .queue
            .iter()
            .enumerate()
            .filter(|(index, item)| {
                !item.independent_discovery()
                    && item.priority >= 254
                    && self.dependency_ready(*index)
            })
            .max_by_key(|(index, item)| (item.priority, std::cmp::Reverse(*index)))
            .map(|(index, _)| index);
        if let Some(index) = candidate {
            let queued = &self.queue[index];
            let wire_bytes = transmission.queued.frame.bytes.len() + queued.frame.bytes.len() + 8;
            let expired =
                now.saturating_sub(queued.at) > if queued.priority == 255 { 1500 } else { 250 };
            if queued.priority >= minimum_priority
                && !expired
                && wire_bytes <= crate::comms::RADIO_COMMAND_BATCH_MAX_BYTES
                && Transmission::batch_contract(queued).is_some()
            {
                transmission.follower = self.queue.remove(index);
                self.active_frame_count = 2;
                self.active_recovery_control = transmission.recovery_control();
                self.active_survives_clear = false;
            }
        }
        Some(transmission)
    }
    /// A typed receiver reservation reply remains an ordinary paid owner.
    /// The caller must hold the UART writer and require full Capacity readiness.
    pub(super) fn begin_framing_offer_transmission(
        &mut self,
        now: u64,
        minimum_priority: u8,
    ) -> Option<Transmission> {
        if self.active_transmission.is_some() {
            return None;
        }
        loop {
            let index = self.queue.iter().position(|q| {
                q.settings_origin == SettingsOrigin::FramingOffer && q.priority >= minimum_priority
            })?;
            if self.queued_expired(&self.queue[index], now) {
                let old = self.queue.remove(index).unwrap();
                self.bytes -= old.frame.bytes.len();
                self.retire_settings_parent(&old);
                self.dropped += 1;
                continue;
            }
            let id = self.next_transmission.checked_add(1)?;
            let queued = self.queue.remove(index).unwrap();
            self.next_transmission = id;
            self.active_transmission = Some(id);
            self.active_frame_count = 1;
            self.active_recovery_control = queued.recovery_control();
            self.active_fair_delta_bytes = 0;
            self.active_survives_clear = false;
            return Some(Transmission {
                queued,
                follower: None,
                id,
                physical: None,
                settings_action: None,
            });
        }
    }
    pub(crate) fn queued_budget_owner(&mut self, now: u64) -> bool {
        self.poll_budget(now);
        self.queue
            .iter()
            .any(|q| Self::budget_kind(&q.frame.bytes) && self.budget_reservation_ready(q, now))
    }
    pub(crate) fn begin_paid_budget_transmission(&mut self, now: u64) -> Option<Transmission> {
        if self.active_transmission.is_some() {
            return None;
        }
        self.poll_budget(now);
        let index = self.queue.iter().position(|q| {
            Self::budget_kind(&q.frame.bytes) && self.budget_reservation_ready(q, now)
        })?;
        if self.queued_expired(&self.queue[index], now) {
            return None;
        }
        let id = self.next_transmission.checked_add(1)?;
        let mut queued = self.queue.remove(index)?;
        queued.mark_budget_reserved();
        self.next_transmission = id;
        self.active_transmission = Some(id);
        self.active_frame_count = 1;
        self.active_recovery_control = queued.recovery_control();
        self.active_fair_delta_bytes = 0;
        self.budget_inflight = true;
        self.active_survives_clear = true;
        Some(Transmission {
            queued,
            follower: None,
            id,
            physical: None,
            settings_action: None,
        })
    }
    pub(crate) fn begin_primary_background_transmission(
        &mut self,
        now: u64,
        minimum_priority: u8,
        normal_ready: bool,
        allow_ordinary: bool,
    ) -> Option<Transmission> {
        let protected =
            self.begin_bounded_transmission(now, minimum_priority.max(254), !normal_ready, 1);
        if protected.is_some() {
            return protected;
        }
        if !normal_ready {
            return None;
        }
        if let Some(offer) = self.begin_framing_offer_transmission(now, minimum_priority) {
            return Some(offer);
        }
        if !allow_ordinary {
            return None;
        }
        self.begin_mode_reply_transmission(now)
            .or_else(|| self.begin_bounded_transmission(now, minimum_priority, false, 1))
    }
    pub(super) fn begin_matching_transmission(
        &mut self,
        now: u64,
        minimum_priority: u8,
        critical_only: bool,
    ) -> Option<Transmission> {
        if self.active_transmission.is_some() {
            return None;
        }
        self.poll_budget(now);
        // Never reuse a reservation identity after wraparound.
        let id = self.next_transmission.checked_add(1)?;
        // The caller gates this reservation through its shared physical UART
        // Capacity. Mesh retains ownership/priorities; it has no second bucket.
        loop {
            let protected = self
                .queue
                .iter()
                .enumerate()
                .filter(|(index, item)| {
                    !item.independent_discovery()
                        && (if critical_only {
                            item.priority >= minimum_priority && item.closes_packet_batch()
                        } else {
                            item.priority >= 254
                        })
                        && self.dependency_ready(*index)
                })
                .max_by_key(|(index, item)| (item.priority, std::cmp::Reverse(*index)))
                .map(|(index, _)| index);
            if critical_only && protected.is_none() {
                return None;
            }
            if !critical_only
                && protected.is_none()
                && let Some(offer) = self.begin_framing_offer_transmission(now, minimum_priority)
            {
                return Some(offer);
            }
            let discovery = if critical_only {
                None
            } else {
                self.queue
                    .iter()
                    .position(|item| item.independent_discovery())
            };
            // Only the ordinary head may yield into service: a later packet
            // must never leapfrog an earlier opaque SDT bootstrap or follower.
            let ordinary = if critical_only {
                None
            } else {
                self.queue
                    .iter()
                    .enumerate()
                    .find(|(index, item)| {
                        item.priority < 254
                            && !item.independent_discovery()
                            && matches!(
                                kind_of(&item.frame.bytes),
                                Some(DOWN_DATA) | Some(AV_BAY_DATA)
                            )
                            && self.dependency_ready(*index)
                    })
                    .map(|(index, _)| index)
            };
            let lanes_ready = discovery.is_some() && ordinary.is_some();
            if !critical_only && !lanes_ready {
                self.discovery_balance_bytes = 0;
                if discovery.is_none() {
                    self.receipt_service_pending = false;
                }
            }
            let contested = protected.is_none() && lanes_ready;
            let i = if let Some(index) = protected {
                index
            } else if contested {
                if self.discovery_balance_bytes > 0 {
                    ordinary.unwrap()
                } else {
                    discovery.unwrap()
                }
            } else {
                // No credit earned while a lane is absent or dependency-blocked.
                self.discovery_balance_bytes = 0;
                if discovery.is_none() {
                    self.receipt_service_pending = false;
                }
                let highest = self
                    .queue
                    .iter()
                    .enumerate()
                    .filter(|(index, item)| {
                        item.settings_origin != SettingsOrigin::Background
                            && self.dependency_ready(*index)
                    })
                    .max_by_key(|(index, item)| (item.priority, std::cmp::Reverse(*index)))
                    .map(|(index, _)| index)
                    .or_else(|| self.background_ready(now))?;
                // Preserve priority between lanes (including voice/settings),
                // then use dependency-safe FIFO inside ordinary data. A fresh
                // routine heartbeat must not starve an accepted sensor report
                // merely because no independent snapshot is currently queued.
                if matches!(
                    kind_of(&self.queue[highest].frame.bytes),
                    Some(DOWN_DATA) | Some(AV_BAY_DATA)
                ) && !self.queue[highest].independent_discovery()
                {
                    ordinary.unwrap_or(highest)
                } else {
                    highest
                }
            };
            let q = &self.queue[i];
            if q.priority < minimum_priority {
                return None;
            }
            if self.queued_expired(q, now)
                || (Self::budget_kind(&q.frame.bytes)
                    && self
                        .budget
                        .as_mut()
                        .is_none_or(|b| !b.valid(&q.frame.bytes, now)))
            {
                let old = self.queue.remove(i).unwrap();
                self.bytes -= old.frame.bytes.len();
                self.retire_settings_parent(&old);
                self.dropped += 1;
                continue;
            }
            let mut queued = self.queue.remove(i).unwrap();
            if Self::budget_kind(&queued.frame.bytes) {
                queued.mark_budget_reserved();
            }
            self.active_fair_delta_bytes = if contested {
                let cost =
                    (queued.frame.bytes.len() + 4 + usize::from(self.fair_overhead_bytes)) as i32;
                // Source-paced discovery bursts reserve four ordinary bytes per
                // independent snapshot byte to keep accepted reports below 1.5 s with allowance for radio transit.
                if queued.independent_discovery() {
                    4 * cost
                } else {
                    -cost
                }
            } else {
                0
            };
            let mut tx = Transmission {
                queued,
                follower: None,
                id,
                physical: None,
                settings_action: None,
            };
            if !self.prepare_settings_physical(&mut tx, now) {
                self.queue.push_back(tx.queued);
                return None;
            }
            self.next_transmission = id;
            self.active_transmission = Some(id);
            self.active_frame_count = 1;
            self.active_recovery_control = tx.recovery_control();
            self.budget_inflight = Self::budget_kind(&tx.queued.frame.bytes);
            self.active_survives_clear = matches!(
                kind_of(&tx.queued.frame.bytes),
                Some(POSITION)
                    | Some(VOICE)
                    | Some(SETTINGS)
                    | Some(HOST_CONTROL)
                    | Some(BUDGET_CONTROL)
                    | Some(RF_PROFILE_CONTROL)
            );
            return Some(tx);
        }
    }
    #[cfg(test)]
    pub(crate) fn finish_transmission(
        &mut self,
        transmission: Transmission,
        sent: bool,
    ) -> Option<Outgoing> {
        assert!(
            transmission.follower.is_none(),
            "paired owner requires paired completion"
        );
        self.finish_bounded_transmission(transmission, sent)
            .map(|(first, _)| first)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn dropped_frames_for_test(&self) -> u64 {
        self.dropped
    }
    /// Drops the active transmission unsent: its frames leave the queue and
    /// count as dropped (a write no radio window can carry, link version 2).
    pub(crate) fn drop_bounded_transmission(&mut self, transmission: Transmission) {
        self.active_cancelled = true;
        let _ = self.finish_bounded_transmission(transmission, false);
    }
    pub(crate) fn finish_bounded_transmission(
        &mut self,
        transmission: Transmission,
        sent: bool,
    ) -> Option<(Outgoing, Option<Outgoing>)> {
        assert_eq!(self.active_transmission, Some(transmission.id));
        let count = 1 + usize::from(transmission.follower.is_some());
        assert_eq!(usize::from(self.active_frame_count), count);
        self.active_transmission = None;
        self.active_frame_count = 0;
        self.active_recovery_control = false;
        self.budget_inflight = false;
        self.budget_committed(&transmission.queued.frame, sent);
        let fair_delta = std::mem::take(&mut self.active_fair_delta_bytes);
        let owned_bytes = transmission.queued.frame.bytes.len()
            + transmission
                .follower
                .as_ref()
                .map_or(0, |queued| queued.frame.bytes.len());
        if !sent && self.active_cancelled {
            self.active_cancelled = false;
            self.bytes -= owned_bytes;
            self.retire_settings_parent(&transmission.queued);
            self.dropped += count as u64;
            return None;
        }
        self.active_cancelled = false;
        if !sent {
            if let Some(follower) = transmission.follower {
                self.queue.push_front(follower);
            }
            self.queue.push_front(transmission.queued);
            return None;
        }
        if let Some(action) = transmission.settings_action {
            let context = self.settings_context(self.now());
            let complete = self.settings_framing.as_mut().is_some_and(|state| {
                state.complete_physical(
                    settings_framing::OwnerId::of(&transmission.queued.frame.bytes),
                    action,
                    true,
                    context,
                )
            });
            if !complete {
                self.queue.push_back(transmission.queued);
                return None;
            }
        }
        if transmission.queued.settings_origin == SettingsOrigin::FramingOffer
            && let Some((_, body)) = decode(&transmission.queued.frame.bytes)
            && let Some(state) = self.settings_framing.as_mut()
        {
            state.offer_completed(body);
        }
        self.retire_settings_parent(&transmission.queued);
        self.discovery_balance_bytes = self.discovery_balance_bytes.saturating_add(fair_delta);
        if transmission.queued.independent_discovery() {
            self.receipt_service_pending = false;
        }
        self.bytes -= owned_bytes;
        self.forwarded += count as u64;
        if self.role == Role::Rrls {
            for frame in core::iter::once(&transmission.queued.frame)
                .chain(transmission.follower.iter().map(|queued| &queued.frame))
            {
                if matches!(
                    kind_of(&frame.bytes),
                    Some(DOWN_DATA) | Some(DOWN_COMMAND) | Some(AV_BAY_DATA) | Some(AV_BAY_COMMAND)
                ) {
                    self.relayed_frames += 1;
                    self.relay_envelope_bytes += frame.bytes.len() as u64;
                }
            }
        }
        Some((
            transmission.queued.frame,
            transmission.follower.map(|queued| queued.frame),
        ))
    }
    /// Replacing a live ordinary/metadata batch with a receipt idle gap costs
    /// ordinary service. Reserve only that charged-byte service before the next
    /// independent snapshot. A successful snapshot must occur before another
    /// allowance can accrue, so repeated receipts cannot starve metadata.
    pub(crate) fn note_receipt_packet_boundary(&mut self, charged_bytes: usize) {
        let metadata_ready = self.queue.iter().any(|item| item.independent_discovery());
        let ordinary_ready = self.queue.iter().enumerate().any(|(index, item)| {
            item.priority < 254
                && !item.independent_discovery()
                && matches!(
                    kind_of(&item.frame.bytes),
                    Some(DOWN_DATA) | Some(AV_BAY_DATA)
                )
                && self.dependency_ready(index)
        });
        if !metadata_ready {
            self.receipt_service_pending = false;
            return;
        }
        if !ordinary_ready || self.receipt_service_pending || charged_bytes == 0 {
            return;
        }
        let bytes = charged_bytes.min(MAX_BYTES) as i32;
        self.discovery_balance_bytes = self.discovery_balance_bytes.saturating_add(bytes);
        self.receipt_service_pending = true;
    }
}
