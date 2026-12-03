//! `Capacity`: closing packet batches, ordinary service, construction and air pacing.

use super::*;

impl Capacity {
    /// Promote the first interactive completion per normal batch cycle. A
    /// retry/ACK burst must not turn all ordinary traffic into one-frame
    /// packets. Keep airtime debt and the stopbit/quiet deadline unchanged.
    #[cfg(test)]
    pub(crate) fn close_packet_batch(&mut self, wall: Instant, virtual_ms: Option<u64>) {
        self.close_packet_batch_with_receipt(wall, virtual_ms, None);
    }
    #[cfg(test)]
    pub(crate) fn close_packet_batch_with_receipt(
        &mut self,
        wall: Instant,
        virtual_ms: Option<u64>,
        receipt: Option<u64>,
    ) {
        self.close_packet_batch_for_contract(wall, virtual_ms, receipt.map(|id| (id, true)));
    }
    pub(crate) fn close_packet_batch_for_contract(
        &mut self,
        wall: Instant,
        virtual_ms: Option<u64>,
        contract: Option<(u64, bool)>,
    ) -> bool {
        let cycle_ms =
            u64::from(self.packet_burst_ms).saturating_add(u64::from(self.packet_gap_ms));
        let receipt = contract.is_some_and(|(_, receipt)| receipt);
        let slot = contract.and_then(|(id, _)| {
            self.promotion_contracts[..usize::from(self.promotion_contract_count)]
                .iter()
                .position(|stored| *stored == id)
        });
        if slot.is_some_and(|slot| {
            self.promotion_flags & (1 << (slot + if receipt { 4 } else { 0 })) != 0
        }) {
            return false;
        }
        // The first returning receipt may override a recent uplink close, but
        // updates the global cooldown so later commands yield. An extra unique
        // close requires a whole idle gap funded by completed ordinary service;
        // retries never get new credit.
        let previous = if receipt {
            self.last_receipt_boundary
        } else {
            self.last_forced_boundary
        };
        if previous.is_some_and(
            |(last_wall, last_virtual)| match (virtual_ms, last_virtual) {
                (Some(now), Some(last)) => now.saturating_sub(last) < cycle_ms,
                _ => wall.saturating_duration_since(last_wall) < Duration::from_millis(cycle_ms),
            },
        ) {
            if contract.is_none()
                || self.extra_close_owed
                || !(1..=55).contains(&self.packet_gap_ms)
                || u64::from(self.ordinary_service_credit_ms) < u64::from(self.packet_gap_ms)
            {
                return false;
            }
            self.ordinary_service_credit_ms = 0;
            self.extra_close_owed = true;
        }
        self.packet_started = None;
        self.last_forced_boundary = Some((wall, virtual_ms));
        if receipt {
            self.last_receipt_boundary = Some((wall, virtual_ms));
        }
        if let Some((id, _)) = contract {
            self.remember_promotion(id, receipt);
        }
        true
    }
    pub(super) fn contract_slot(&mut self, id: u64) -> usize {
        self.promotion_contracts[..usize::from(self.promotion_contract_count)]
            .iter()
            .position(|stored| *stored == id)
            .unwrap_or_else(|| {
                let slot = usize::from(self.promotion_contract_cursor);
                self.promotion_contracts[slot] = id;
                let mask = (1 << slot) | (1 << (slot + 4));
                self.promotion_flags &= !mask;
                self.spent_loan_flags &= !mask;
                self.promotion_contract_cursor = (self.promotion_contract_cursor + 1) % 4;
                self.promotion_contract_count =
                    self.promotion_contract_count.saturating_add(1).min(4);
                slot
            })
    }
    pub(super) fn remember_promotion(&mut self, id: u64, receipt: bool) {
        let slot = self.contract_slot(id);
        self.promotion_flags |= 1 << (slot + if receipt { 4 } else { 0 });
    }
    pub(super) fn remember_spent_loan(&mut self, id: u64, receipt: bool) {
        let slot = self.contract_slot(id);
        self.spent_loan_flags |= 1 << (slot + if receipt { 4 } else { 0 });
    }
    /// A single physical boundary serves the already-owned commands. Record
    /// every logical ID only when a boundary was actually promoted.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn close_command_batch<const N: usize>(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        ids: [u64; N],
    ) -> bool {
        self.close_control_batch(wall, clock, ids.map(|id| (id, false)))
            .0
    }
    /// One physical close may serve the already-owned commands/receipts.
    /// Prefer an eligible receipt's existing permit, then ordinary commands.
    /// No new permit is created; mark every contract only after actual close.
    pub(crate) fn close_control_batch<const N: usize>(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        contracts: [(u64, bool); N],
    ) -> (bool, bool) {
        for receipt in [true, false] {
            for contract in contracts
                .into_iter()
                .filter(|(_, is_receipt)| *is_receipt == receipt)
            {
                if self.close_packet_batch_for_contract(wall, clock, Some(contract)) {
                    for (id, receipt) in contracts {
                        self.remember_promotion(id, receipt);
                    }
                    return (true, receipt);
                }
            }
        }
        (false, false)
    }
    /// Charged ordinary bytes displaced by one modem idle gap. This is a
    /// scheduler-service allowance only, never UART or airtime readiness.
    pub(crate) fn packet_idle_service_bytes(&self) -> usize {
        (u128::from(self.air_bps) * u128::from(self.share_percent) * u128::from(self.packet_gap_ms)
            / 800_000)
            .min(usize::MAX as u128) as usize
    }
    /// Synchronous physical-writer certification, separate from fairness credit.
    /// The caller holds the write lock and supplies full IO+drain success only
    /// for eligible ordinary data or a whole retained legacy SETTINGS owner.
    pub(crate) fn certify_completed_ordinary_owner(&mut self, framed_bytes: usize, complete: bool) {
        self.completed_ordinary_owner = complete
            && framed_bytes > 0
            && !self.early_frame_outstanding
            && usize::from(self.ordinary_owner_bytes) == framed_bytes;
        if !self.completed_ordinary_owner {
            self.ordinary_owner_bytes = 0;
        }
    }
    /// Bank actual completed ordinary airtime, capped at one 55ms idle gap.
    /// This never changes readiness, air debt, or the early-frame loan.
    pub(crate) fn note_successful_ordinary_service(&mut self, framed_bytes: usize) {
        if framed_bytes == 0 {
            return;
        }
        let bps = (u128::from(self.air_bps) * u128::from(self.share_percent) / 100).max(1);
        let cost = ((framed_bytes as u128 + u128::from(self.overhead_bytes)) * 8000).div_ceil(bps);
        self.ordinary_service_credit_ms =
            (u128::from(self.ordinary_service_credit_ms) + cost).min(55) as u8;
        self.extra_close_owed = false;
    }
    #[cfg(test)]
    pub(crate) fn ordinary_service_credit_ms(&self) -> u8 {
        self.ordinary_service_credit_ms
    }
    #[cfg(test)]
    pub(crate) fn extra_close_owed(&self) -> bool {
        self.extra_close_owed
    }
    pub(crate) fn packetization(&self) -> (u64, u64) {
        (
            u64::from(self.packet_burst_ms),
            u64::from(self.packet_gap_ms),
        )
    }
    pub(crate) fn from_env(uart_baud: u32) -> Self {
        let recovery = matches!(
            std::env::var("GS_RRLS_ROLE").as_deref(),
            Ok("primary" | "rrls")
        ) || std::env::var("GS_RRLS_VOICE").as_deref() == Ok("1");
        Self::from_defaults(
            uart_baud,
            Defaults {
                air_bps: 64_000,
                overhead_bytes: 16,
                packet_burst_ms: 100,
                packet_gap_ms: 55,
                host_share_percent: if recovery { 25 } else { 40 },
            },
        )
    }
    pub(crate) fn from_defaults(uart_baud: u32, defaults: Defaults) -> Self {
        let default_share = defaults.host_share_percent;
        let configured_share = std::env::var("GS_RADIO_AIR_SHARE_PERCENT")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (1..=100).contains(value));
        let mut capacity = Self::new(
            bounded_env(
                "GS_RADIO_AIR_BIT_RATE_BPS",
                defaults.air_bps,
                1_200,
                1_000_000,
            ),
            configured_share.unwrap_or(default_share),
            bounded_env(
                "GS_RADIO_AIR_FRAME_OVERHEAD_BYTES",
                defaults.overhead_bytes,
                0,
                256,
            ),
        );
        capacity.uart_baud = uart_baud.max(1);
        capacity.packet_burst_ms = u16::try_from(bounded_env(
            "GS_RADIO_PACKET_BURST_MS",
            defaults.packet_burst_ms,
            0,
            500,
        ))
        .expect("bounded burst fits u16");
        capacity.packet_gap_ms = u16::try_from(bounded_env(
            "GS_RADIO_PACKET_GAP_MS",
            defaults.packet_gap_ms,
            0,
            1_000,
        ))
        .expect("bounded gap fits u16");
        debug_assert!((1..=100).contains(&default_share), "share {default_share}%");
        capacity.default_share_percent = default_share.clamp(1, 100) as u8;
        capacity.fixed_share = configured_share.is_some();
        capacity
    }
    pub(crate) fn new(air_bps: u64, share_percent: u64, overhead_bytes: u64) -> Self {
        Self {
            next: None,
            next_packet: None,
            packet_started: None,
            last_forced_boundary: None,
            last_receipt_boundary: None,
            promotion_contracts: [0; 4],
            promotion_flags: 0,
            spent_loan_flags: 0,
            promotion_contract_count: 0,
            promotion_contract_cursor: 0,
            early_frame_outstanding: false,
            ordinary_owner_bytes: 0,
            completed_ordinary_owner: false,
            late_command_id: 0,
            late_command_len: 0,
            late_command_virtual: false,
            command_tail_open: false,
            tail_kind: TailKind::CommandPair,
            ordinary_service_credit_ms: 0,
            extra_close_owed: false,
            packet_burst_ms: 100,
            uart_baud: 115_200,
            packet_gap_ms: 55,
            air_bps,
            share_percent,
            overhead_bytes,
            default_share_percent: share_percent.clamp(1, 100) as u8,
            turn: None,
            fixed_share: false,
        }
    }
    pub(crate) fn apply_recovery_share(
        &mut self,
        requested: Option<u8>,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) {
        if self
            .next
            .is_some_and(|(_, clock)| clock.is_some() != virtual_ms.is_some())
        {
            self.completed_ordinary_owner = false;
            self.ordinary_owner_bytes = 0;
        }
        if self.fixed_share {
            return;
        }
        let share = requested
            .map(u64::from)
            .unwrap_or(u64::from(self.default_share_percent));
        assert!((1..=100).contains(&share));
        if share < self.share_percent
            && let Some((next_wall, next_virtual)) = self.next
        {
            // A reduction cannot forgive the existing reservation's remaining
            // airtime. An increase leaves it intact, preventing a transition burst.
            let scale = |value: u128| {
                value
                    .saturating_mul(self.share_percent as u128)
                    .div_ceil(share as u128)
                    .min(u64::MAX as u128) as u64
            };
            let remaining = scale(next_wall.saturating_duration_since(wall).as_nanos());
            let next_wall = wall
                .checked_add(Duration::from_nanos(remaining))
                .unwrap_or(wall);
            let next_virtual = match (next_virtual, virtual_ms) {
                (Some(next), Some(now)) => {
                    Some(now.saturating_add(scale(next.saturating_sub(now) as u128)))
                }
                (next, _) => next,
            };
            self.next = Some((next_wall, next_virtual));
        }
        if share != self.share_percent {
            self.completed_ordinary_owner = false;
            self.ordinary_owner_bytes = 0;
            self.late_command_len = 0;
            self.command_tail_open = false;
        }
        self.share_percent = share;
    }
    /// Sim/trace only: why the bucket holds a frame now.
    pub(crate) fn hold_detail(&self, wall: Instant, virtual_ms: Option<u64>) -> String {
        let until = |deadline: Option<(Instant, Option<u64>)>| {
            deadline.map_or(0, |(at_wall, at_virtual)| match (virtual_ms, at_virtual) {
                (Some(now), Some(at)) => at.saturating_sub(now),
                _ => at_wall
                    .saturating_duration_since(wall)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            })
        };
        format!(
            " bucket_wait_ms={} packet_gap_ms={} packet_ready={} early_frame={} owner_bytes={} completed_owner={} share={}%",
            until(self.next),
            until(self.next_packet),
            self.packet_ready(wall, virtual_ms),
            self.early_frame_outstanding,
            self.ordinary_owner_bytes,
            self.completed_ordinary_owner,
            self.share_percent
        ) + &self
            .gate()
            .map_or_else(String::new, |turn| turn.detail(wall, virtual_ms))
    }
    pub(crate) fn ready(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        // Taking turns, the turn replaces per-frame airtime pacing (as on RF):
        // one write of at most 15% of the period per AV-bay turn already bounds
        // the station's air, and the pacing debt from the turn's first frame
        // otherwise ended the turn after one frame. The fullnet showed the
        // station's heartbeats, time sync and receipts starved that way (time
        // sync went stale in the park and the AV-bay clocks drifted).
        // On the locked grid the window bounds the station's air the same way.
        (self.turn_paced(wall, virtual_ms)
            || self
                .gate()
                .is_some_and(|turn| turn.slot_gate(wall, virtual_ms).is_some())
            || Self::reached(self.next, wall, virtual_ms))
            && self.packet_ready(wall, virtual_ms)
    }
    /// Taking turns with the AV bay (not standby, not free-running).
    pub(super) fn turn_paced(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_some_and(|turn| {
            !turn.standby
                && !turn.relaying
                && turn
                    .last_air_rx
                    .is_some_and(|rx| since_ms(rx, wall, virtual_ms) < TURN_FREE_RUN_SILENCE_MS)
        })
    }
    pub(super) fn reached(
        deadline: Option<(Instant, Option<u64>)>,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        deadline.is_none_or(
            |(next_wall, next_virtual)| match (virtual_ms, next_virtual) {
                (Some(now), Some(next)) => now >= next,
                _ => wall >= next_wall,
            },
        )
    }
    pub(crate) fn packet_ready(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        let reached = |deadline: Option<(Instant, Option<u64>)>| {
            deadline.is_none_or(
                |(next_wall, next_virtual)| match (virtual_ms, next_virtual) {
                    (Some(now), Some(next)) => now >= next,
                    _ => wall >= next_wall,
                },
            )
        };
        // On the locked grid the window decides: frames join or start modem
        // packets while they fit it (slot_write_fits places each against the
        // air this link already wrote in the turn).
        if let Some(open) = self.gate().and_then(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .slot_gate(wall, virtual_ms)
        }) {
            return open || self.gate().is_some_and(|turn| turn.bypass);
        }
        let burst_ms = self.effective_burst_ms();
        let within_burst = self.packet_started.is_some_and(|(started, virtual_start)| {
            match (virtual_ms, virtual_start) {
                (Some(now), Some(start)) => now.saturating_sub(start) < burst_ms,
                _ => wall.saturating_duration_since(started) < Duration::from_millis(burst_ms),
            }
        });
        // A turn's write also stops taking frames once it holds the turn's
        // share at the UART rate, less one small frame (port of 52c5c3a:
        // frames started up to 30 ms into the write took station writes to
        // about 430 B at fullnet p95, ending on RF's next burst).
        let burst_bytes = burst_ms.saturating_mul(u64::from(self.uart_baud)) / 10_000;
        let joins_burst = within_burst
            && self.gate().is_none_or(|turn| {
                turn.bypass
                    || (!turn.out_of_turn
                        && (turn.standby
                            || u64::from(turn.packet_bytes) + TURN_JOIN_RESERVE_BYTES
                                <= burst_bytes))
            });
        joins_burst || (reached(self.next_packet) && self.turn_open(wall, virtual_ms))
    }
    /// Read-only diagnostic snapshot; never samples a new clock or retires state.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn next_packet_virtual_ms(&self) -> Option<u64> {
        self.next_packet.and_then(|(_, virtual_ms)| virtual_ms)
    }
    /// Read-only native-test ledger observation; never advances clocks/readiness.
    #[cfg(test)]
    pub(crate) fn next_air_virtual_ms(&self) -> Option<u64> {
        self.next.and_then(|(_, value)| value)
    }
    /// A physical tcdrain may complete later than its nominal wire duration.
    /// Anchor the quiet gap to actual completion; virtual time still follows
    /// the modeled 8N1 duration, independently of host scheduling delays.
    pub(crate) fn drained(&mut self, completed: Instant) {
        if let Some((deadline, _)) = self.next_packet.as_mut() {
            *deadline =
                (*deadline).max(completed + Duration::from_millis(u64::from(self.packet_gap_ms)));
        }
    }
    /// PTYs complete writes before their modeled UART drains. Preserve the
    /// same quiet interval as physical tcdrain, including accumulated lookahead.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn drained_virtual(&mut self, stop_us: u64) {
        let quiet_until = stop_us
            .div_ceil(1_000)
            .saturating_add(u64::from(self.packet_gap_ms));
        if let Some((_, Some(deadline))) = self.next_packet.as_mut() {
            *deadline = (*deadline).max(quiet_until);
        }
    }
    /// One loan admission still charges every original frame's overhead and
    /// individual rounding. A failed prefix charges only frames actually begun.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn committed_canonical_command_batch<const N: usize>(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        lengths: [usize; N],
        ids: [u64; N],
        accepted: usize,
    ) {
        if accepted == 0 {
            return;
        }
        let bytes = lengths
            .iter()
            .fold(0usize, |sum, len| sum.saturating_add(*len));
        let owner_loan = !ids.iter().any(|id| self.replayed_command(*id))
            && ids.first().is_some_and(|id| {
                !self.ready_for_existing_command(wall, clock, *id, bytes, true)
                    && self.completed_owner_control_ready(wall, clock, *id, bytes, true, false)
            });
        self.committed_command_batch(wall, clock, lengths, accepted);
        if owner_loan {
            let mut remaining = accepted;
            for (id, length) in ids.into_iter().zip(lengths) {
                if remaining == 0 {
                    break;
                }
                if length > 0 {
                    self.remember_spent_loan(id, false);
                }
                remaining = remaining.saturating_sub(length);
            }
        }
    }
    pub(crate) fn committed_command_batch<const N: usize>(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        lengths: [usize; N],
        accepted: usize,
    ) {
        if accepted == 0 {
            return;
        }
        let accepted = accepted.min(
            lengths
                .iter()
                .fold(0usize, |total, &len| total.saturating_add(len)),
        );
        let cost = |bytes: usize| {
            if bytes == 0 {
                0
            } else {
                ((bytes as u128 + u128::from(self.overhead_bytes)) * 8 * 1000).div_ceil(
                    (u128::from(self.air_bps) * u128::from(self.share_percent) / 100).max(1),
                ) as u64
            }
        };
        let mut remaining = accepted;
        let separate = lengths.iter().fold(0u64, |total, &length| {
            let prefix = remaining.min(length);
            remaining -= prefix;
            total.saturating_add(cost(prefix))
        });
        let extra = separate.saturating_sub(cost(accepted));
        self.committed(wall, clock, accepted);
        if let Some((next_wall, next_virtual)) = self.next.as_mut() {
            *next_wall = next_wall
                .checked_add(Duration::from_millis(extra))
                .unwrap_or(*next_wall);
            *next_virtual = next_virtual.map(|next| next.saturating_add(extra));
        }
    }
    /// Air time other modems used, charged like this host's own frames
    /// without touching packet boundaries or command loans.
    pub(crate) fn charge_heard_air_ms(
        &mut self,
        wall: Instant,
        virtual_ms: Option<u64>,
        millis: u64,
    ) {
        if millis == 0 {
            return;
        }
        let base_wall = self.next.map_or(wall, |(next, _)| next.max(wall));
        let base_virtual = virtual_ms.map(|now| match self.next {
            Some((_, Some(next))) => next.max(now),
            _ => now,
        });
        self.next = Some((
            base_wall
                .checked_add(Duration::from_millis(millis))
                .unwrap_or(base_wall),
            base_virtual.map(|now| now.saturating_add(millis)),
        ));
    }
    pub(crate) fn default_share(&self) -> u8 {
        self.default_share_percent.clamp(1, 100) as u8
    }
    /// The current paced rate in payload bytes per second.
    pub(crate) fn paced_bytes_per_s(&self) -> u64 {
        (self.paced_bps() / 8).min(u128::from(u64::MAX)) as u64
    }
    pub(super) fn paced_bps(&self) -> u128 {
        (u128::from(self.air_bps) * u128::from(self.share_percent) / 100).max(1)
    }
    pub(crate) fn committed(
        &mut self,
        wall: Instant,
        virtual_ms: Option<u64>,
        framed_bytes: usize,
    ) {
        if framed_bytes > 0 {
            self.completed_ordinary_owner = false;
            self.ordinary_owner_bytes = 0;
            self.late_command_len = 0;
            self.command_tail_open = false;
        }
        let bps = (self.air_bps as u128 * self.share_percent as u128 / 100).max(1);
        let millis = ((framed_bytes as u128 + self.overhead_bytes as u128) * 8 * 1000)
            .div_ceil(bps)
            .min(u64::MAX as u128) as u64;
        // Small writes can exhaust neither the airtime budget nor MAX_DATA.
        // Without an idle boundary they can still be held inside an async
        // modem for seconds. Keep this bound separate from air-share debt.
        let packet_ms = (framed_bytes as u64 * 10_000).div_ceil(u64::from(self.uart_baud))
            + u64::from(self.packet_gap_ms);
        let boundary_passed = self.next_packet.is_none_or(|(next_wall, next_virtual)| {
            match (virtual_ms, next_virtual) {
                (Some(now), Some(next)) => now >= next,
                _ => wall >= next_wall,
            }
        });
        if framed_bytes > 0
            && let Some(turn) = self.gate_mut()
        {
            turn.note_slot_write(wall, virtual_ms, framed_bytes as u64);
        }
        if boundary_passed {
            self.packet_started = Some((wall, virtual_ms));
            if let Some(turn) = self.gate_mut() {
                turn.started(wall, virtual_ms);
            }
        }
        if let Some(turn) = self.gate_mut() {
            turn.packet_bytes = turn
                .packet_bytes
                .saturating_add(u32::try_from(framed_bytes).unwrap_or(u32::MAX));
            // A frame joining an in-gap HEALTH's burst: now the turn is used.
            if !boundary_passed && turn.health_turn && !turn.control_only {
                turn.spend();
            }
        }
        self.next_packet = Some((
            wall.checked_add(Duration::from_millis(packet_ms))
                .unwrap_or(wall),
            virtual_ms.map(|now| now.saturating_add(packet_ms)),
        ));
        let previous = self.next;
        self.early_frame_outstanding = !Self::reached(previous, wall, virtual_ms);
        let base_wall = previous.map_or(wall, |(next, _)| next.max(wall));
        let base_virtual = virtual_ms.map(|now| match previous {
            Some((_, Some(next))) => next.max(now),
            Some((next, None)) => now.saturating_add(
                next.saturating_duration_since(wall)
                    .as_nanos()
                    .div_ceil(1_000_000)
                    .min(u64::MAX as u128) as u64,
            ),
            None => now,
        });
        let duration = Duration::from_millis(millis);
        self.next = Some((
            base_wall.checked_add(duration).unwrap_or(base_wall),
            base_virtual.map(|now| now.saturating_add(millis)),
        ));
        // Paid, representable commits are candidates only. The synchronous
        // full ordinary write+drain path must certify the exact byte count.
        if framed_bytes > 0
            && !self.early_frame_outstanding
            && base_wall.checked_add(duration).is_some()
            && base_virtual.is_none_or(|now| now.checked_add(millis).is_some())
        {
            self.ordinary_owner_bytes = u16::try_from(framed_bytes).unwrap_or(0);
        }
    }
}
