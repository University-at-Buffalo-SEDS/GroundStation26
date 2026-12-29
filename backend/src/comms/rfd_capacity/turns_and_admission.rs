//! `Capacity`: turn gating and readiness/commit admission for commands and receipts.

use super::*;

impl Capacity {
    pub(crate) fn effective_budget_snapshot(
        &self,
        uart_baud: u32,
        hardware_flow_control: bool,
    ) -> super::super::EffectiveRadioBudget {
        super::super::EffectiveRadioBudget {
            uart_baud,
            capacity_uart_baud: self.uart_baud,
            usable_air_bps: self.air_bps,
            frame_overhead_bytes: self.overhead_bytes,
            packet_burst_ms: self.packet_burst_ms,
            packet_gap_ms: self.packet_gap_ms,
            fixed_share: self.fixed_share,
            hardware_flow_control,
        }
    }
    pub(crate) fn recovery_profile_matches(
        &self,
        expected: crate::rrls::budget_negotiation::Profile,
    ) -> bool {
        !self.fixed_share
            && self.air_bps == u64::from(expected.usable_bps)
            && self.overhead_bytes == u64::from(expected.overhead)
            && self.packet_burst_ms == expected.burst_ms
            && self.packet_gap_ms == expected.gap_ms
            && self.uart_baud == expected.baud
            && expected.flags == self.turn_flags()
    }
    /// The tuple flags this capacity declares: bit 0 is the air turn cadence.
    pub(crate) fn turn_flags(&self) -> u8 {
        if self.turn_period_ms() > 0 {
            crate::rrls::budget_negotiation::Profile::TURN_CADENCE
        } else {
            0
        }
    }
    pub(super) fn turn_period_ms(&self) -> u16 {
        self.turn.as_ref().map_or(0, |turns| turns.period_ms)
    }
    /// Profile `transport.turn_period_ms` (0 = off).
    pub(crate) fn with_turn_period(mut self, period_ms: u64) -> Self {
        let period_ms = u16::try_from(period_ms).unwrap_or(0);
        self.turn = (period_ms > 0).then(|| {
            Box::new(Turns {
                period_ms,
                quiet_ms: TURN_QUIET_MS as u16,
                gate: None,
            })
        });
        self
    }
    /// Profile `modem.serial_break_ms` (S6): an ASYNC modem closes an air
    /// packet after S6 of UART idle, so one transmission can arrive as several
    /// packets with output gaps between them. The faithful fullnet measured
    /// such gaps up to 28 ms inside RF bursts at the station (S6 = 10 ms), so
    /// the quiet time is three serial breaks, never under TURN_QUIET_MS.
    pub(crate) fn with_turn_quiet_from_serial_break(mut self, serial_break_ms: u64) -> Self {
        if let Some(turns) = self.turn.as_mut() {
            turns.quiet_ms = serial_break_ms.saturating_mul(3).clamp(TURN_QUIET_MS, 100) as u16;
        }
        self
    }
    /// Station direct link only: write in the gap after AV-bay air (TurnGate).
    pub(crate) fn enable_turn_gate(&mut self) {
        if let Some(turns) = self.turn.as_mut() {
            turns.gate = Some(TurnGate {
                quiet_ms: turns.quiet_ms,
                ..TurnGate::default()
            });
        }
    }
    pub(crate) fn turn_gated(&self) -> bool {
        self.gate().is_some()
    }
    pub(super) fn gate(&self) -> Option<&TurnGate> {
        self.turn.as_ref().and_then(|turns| turns.gate.as_ref())
    }
    pub(super) fn gate_mut(&mut self) -> Option<&mut TurnGate> {
        self.turn.as_mut().and_then(|turns| turns.gate.as_mut())
    }
    /// The last time the modem output air from another station.
    pub(crate) fn note_air_rx(&mut self, at: (Instant, Option<u64>)) {
        if let Some(turn) = self.gate_mut()
            && turn.last_air_rx.is_none_or(|last| later(at, last))
        {
            turn.last_air_rx = Some(at);
        }
    }
    /// ABORT is never held for a turn: set for the frame being admitted.
    pub(crate) fn set_turn_bypass(&mut self, bypass: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.bypass = bypass;
            // Every admission decides this anew; only the mesh-control writer sets it.
            turn.control_only = false;
        }
    }
    /// The frame being admitted is RR mesh control alone (see TurnGate::control_only).
    pub(crate) fn set_turn_control_only(&mut self, control_only: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.control_only = control_only;
        }
    }
    /// The primary relies on an RRLS relay: free-run (see TurnGate::relaying).
    pub(crate) fn set_turn_relaying(&mut self, relaying: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.relaying = relaying;
        }
    }
    /// Whose numbered gap slots this link writes in while the grid is locked
    /// (None: the heard-gap rules). Only for the slot grid's period.
    pub(crate) fn set_turn_slot_owner(
        &mut self,
        owner: Option<super::super::slot_grid::SlotOwner>,
    ) {
        let period = u64::from(self.turn_period_ms());
        if let Some(turn) = self.gate_mut() {
            turn.slot_owner =
                owner.filter(|_| period == super::super::slot_grid::turn_plan().grid.period_ms);
        }
    }
    /// The station's window context for the frame being admitted: `alone`,
    /// no RRLS heard for RRLS_ABSENT_HOLD_MS and no Abort owed; `abort_first`,
    /// an owed Abort not yet written this turn (see TurnGate).
    pub(crate) fn set_turn_slot_context(&mut self, alone: bool, abort_first: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.slot_alone = alone;
            turn.slot_abort_first = abort_first;
        }
    }
    /// Ms until this link's window may take a frame, on the locked grid: 1
    /// while it is open (a refused write is retried at once), otherwise until
    /// it opens, capped at 10 (the worker's usual gap).
    pub(crate) fn ms_until_own_slot(&self, wall: Instant, virtual_ms: Option<u64>) -> Option<u64> {
        let turn = self.gate()?;
        let (_, phase, window) = turn.slot_window(wall, virtual_ms)?;
        let period = super::super::slot_grid::turn_plan().grid.period_ms;
        let wait = if phase >= window.open_ms && phase < window.deadline_ms {
            1
        } else {
            (window.open_ms + period - phase) % period
        };
        Some(wait.clamp(1, 10))
    }
    /// The frame being admitted bypasses the turn (set_turn_bypass).
    pub(crate) fn turn_bypassed(&self) -> bool {
        self.gate().is_some_and(|turn| turn.bypass)
    }
    /// An Abort-critical write may go in this link's window now (see TurnGate).
    pub(crate) fn safety_slot_open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_some_and(|turn| {
            TurnGate {
                bypass: false,
                slot_abort_first: false,
                ..*turn
            }
            .safety_slot_open(wall, virtual_ms)
        })
    }
    /// An Abort-critical write of `bytes` (UART framed) may go in this
    /// link's window now: by its actual size under link version 2
    /// (TurnGate::safety_slot_open_for).
    pub(crate) fn safety_slot_open_for(
        &self,
        bytes: Option<usize>,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        self.gate().is_some_and(|turn| {
            TurnGate {
                bypass: false,
                slot_abort_first: false,
                ..*turn
            }
            .safety_slot_open_for(bytes.map(|b| b as u64), wall, virtual_ms)
        })
    }
    /// A write of `bytes` that no window of this link can ever carry (link
    /// version 2, TurnGate::slot_write_impossible).
    pub(crate) fn slot_write_impossible(
        &self,
        bytes: usize,
        safety: bool,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<(super::super::slot_grid::SlotOwner, u64)> {
        self.gate().and_then(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .slot_write_impossible(bytes as u64, safety, wall, virtual_ms)
        })
}
    /// Whose safety slot a write admitted at `wall` went in, and the ms into
    /// the turn it was checked at (None off the locked grid). For the
    /// writers' over-budget check (slot_grid::note_safety_write), which is
    /// diagnostic only.
    pub(crate) fn safety_slot_at(
        &self,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<(super::super::slot_grid::SlotOwner, u64)> {
        let (_, phase, window) = self.gate()?.slot_window(wall, virtual_ms)?;
        Some((window.owner, phase))
    }
    /// This link writes in slots and the grid is locked now (any frame kind).
    pub(crate) fn turn_slots_locked(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_some_and(|turn| {
            turn.slot_owner.is_some()
                && !turn.relaying
                && super::super::slot_grid::grid_now(super::super::slot_grid::local_ms(
                    wall, virtual_ms,
                ))
                .is_some()
        })
    }
    /// Whether a write of `bytes` (UART framed) fits this link's window now
    /// (TurnGate::slot_write_fits). Outside the slot rules: always.
    pub(crate) fn slot_write_fits(
        &self,
        bytes: usize,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        self.gate().is_none_or(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .slot_write_fits(bytes as u64, wall, virtual_ms)
        })
    }
    /// An Abort-carrying write larger than any window may start now, late
    /// (TurnGate::late_abort_write_may_start). Outside the slot rules: always.
    pub(crate) fn late_abort_write_may_start(
        &self,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        self.gate().is_none_or(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .late_abort_write_may_start(wall, virtual_ms)
        })
    }
    /// FEC repairs behind a write may go now (TurnGate::repair_fits).
    /// Outside the slot rules: never.
    pub(crate) fn repair_fits(
        &self,
        base: usize,
        total: usize,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        self.gate().is_some_and(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .repair_fits(base as u64, total as u64, wall, virtual_ms)
        })
    }
    /// The station's window is at its end (TurnGate::window_end_turn).
    pub(crate) fn window_end_turn(
        &self,
        bytes: usize,
        lead_ms: u64,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<u64> {
        self.gate()
            .and_then(|turn| turn.window_end_turn(bytes as u64, lead_ms, wall, virtual_ms))
    }
    /// An RRLS link outside takeover: the gate is kept but does not hold.
    pub(crate) fn set_turn_standby(&mut self, standby: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.standby = standby;
        }
    }
    /// Standby: whether the frame being admitted is the RRLS's own and must
    /// wait for quiet air (bounded). Starts its wait when the air is busy.
    pub(crate) fn set_turn_sense(&mut self, sense: bool, wall: Instant, virtual_ms: Option<u64>) {
        if let Some(turn) = self.gate_mut() {
            turn.sense = sense;
            // ABORT or a relayed frame asking in between leaves the wait as is.
            if !turn.standby || turn.quiet(wall, virtual_ms) {
                turn.held_since = None;
            } else if sense && !turn.bypass && turn.held_since.is_none() {
                turn.held_since = Some((wall, virtual_ms));
            }
        }
    }
    /// Taking turns with RF now (gated, not standby or relaying, RF heard
    /// within TURN_FREE_RUN_SILENCE_MS).
    pub(crate) fn turn_taking_now(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.turn_paced(wall, virtual_ms)
    }
    /// The turn gate would admit a frame that does not bypass it now.
    pub(crate) fn turn_gap_open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_none_or(|turn| {
            TurnGate {
                bypass: false,
                ..*turn
            }
            .open(wall, virtual_ms)
        })
    }
    /// The gap is open and young: the AV bay's air ended at most `max_ms` ago.
    /// The gate stays open until the station writes, so an unused gap would
    /// otherwise still read open when the AV bay's next turn is already on
    /// air but not yet heard. Free-run, relaying or no AV-bay air heard: open.
    pub(crate) fn turn_gap_fresh(
        &self,
        wall: Instant,
        virtual_ms: Option<u64>,
        max_ms: u64,
    ) -> bool {
        self.gate().is_none_or(|turn| {
            let gate = TurnGate {
                bypass: false,
                ..*turn
            };
            if !gate.open(wall, virtual_ms) {
                return false;
            }
            // A slot is fresh by construction: it is placed on the grid.
            if gate.relaying || gate.standby || gate.slot_gate(wall, virtual_ms).is_some() {
                return true;
            }
            gate.av_rx.or(gate.last_air_rx).is_none_or(|rx| {
                let silent = since_ms(rx, wall, virtual_ms);
                silent >= TURN_FREE_RUN_SILENCE_MS || silent <= max_ms
            })
        })
    }
    /// Heard air that carried a frame of `source` (decoded SEDSnet sender).
    pub(crate) fn note_heard_source(&mut self, source: HeardSource, at: (Instant, Option<u64>)) {
        if let Some(turn) = self.gate_mut()
            && source == HeardSource::AvBay
            && turn.av_rx.is_none_or(|last| later(at, last))
        {
            turn.av_rx = Some(at);
        }
    }
    /// The frame being admitted is the station's own mesh frame (pairing,
    /// settings, position): it uses the any-air rule (see TurnGate::open).
    pub(crate) fn set_turn_mesh_own(&mut self, own: bool) {
        if let Some(turn) = self.gate_mut() {
            turn.mesh_own = own;
        }
    }
    /// The gate's quiet time (TURN_QUIET_MS, or 3 x S6 from the profile).
    pub(crate) fn turn_quiet_ms(&self) -> u64 {
        self.gate()
            .map_or(TURN_QUIET_MS, |turn| u64::from(turn.quiet_ms))
    }
    pub(super) fn turn_open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_none_or(|turn| turn.open(wall, virtual_ms))
    }
    /// A turn's write is bounded so it ends before the AV bay's next turn: the
    /// same 15% of the period the AV bay's own burst may use.
    pub(super) fn effective_burst_ms(&self) -> u64 {
        if self.gate().is_some_and(|turn| !turn.standby) {
            u64::from(self.packet_burst_ms).min(u64::from(self.turn_period_ms()) * 15 / 100)
        } else {
            u64::from(self.packet_burst_ms)
        }
    }
    pub(crate) fn airtime_config(&self) -> (u64, u64) {
        (self.air_bps, self.share_percent)
    }
    pub(crate) fn ready_for(&self, wall: Instant, virtual_ms: Option<u64>, critical: bool) -> bool {
        if self.ready(wall, virtual_ms) {
            return true;
        }
        if !critical || self.early_frame_outstanding || !self.packet_ready(wall, virtual_ms) {
            return false;
        }
        let limit = u64::from(self.packet_burst_ms).saturating_add(u64::from(self.packet_gap_ms));
        self.next.is_some_and(
            |(next_wall, next_virtual)| match (virtual_ms, next_virtual) {
                (Some(now), Some(next)) => next.saturating_sub(now) <= limit,
                _ => next_wall.saturating_duration_since(wall) <= Duration::from_millis(limit),
            },
        )
    }
    /// A canonical unsequenced command may finish the existing bounded loan.
    /// Eligibility is validated from the wire contract, not bool critical.
    pub(crate) fn ready_for_command(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        encoded_len: usize,
        canonical: bool,
    ) -> bool {
        self.ready_for_existing_command(wall, clock, id, encoded_len, canonical)
            || self.completed_owner_control_ready(wall, clock, id, encoded_len, canonical, false)
    }
    pub(crate) fn ready_for_existing_command(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        encoded_len: usize,
        canonical_unsequenced: bool,
    ) -> bool {
        if self.replayed_command(id) {
            // A retry has already spent this contract's interactive turn. Do
            // not glue it onto an ordinary packet or extend a previous retry's
            // packet just before the returning owner receipt arrives. Normal
            // airtime plus the actual UART-stop/quiet boundary remain required.
            return encoded_len > 0
                && self.ready(wall, clock)
                && Self::reached(self.next_packet, wall, clock);
        }
        encoded_len > 0
            && (self.ready_for(wall, clock, true)
                || self.late_sibling_ready(wall, clock, id, encoded_len, canonical_unsequenced)
                || self.batch_tail_ready(wall, clock, id, encoded_len, canonical_unsequenced))
    }
    // One fully written ordinary owner may leave more than155ms air debt.
    // Its bytes remain charged; only a fresh validated control can borrow once.
    pub(super) fn completed_owner_control_ready(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
        canonical: bool,
        receipt: bool,
    ) -> bool {
        if !canonical
            || bytes == 0
            || bytes > super::super::RADIO_COMMAND_BATCH_MAX_BYTES
            || !self.completed_ordinary_owner
            || self.early_frame_outstanding
            || self.ordinary_owner_bytes == 0
            || !Self::reached(self.next_packet, wall, clock)
            || !self.turn_open(wall, clock)
        {
            return false;
        }
        if self.promotion_contracts[..usize::from(self.promotion_contract_count)]
            .iter()
            .position(|stored| *stored == id)
            .is_some_and(|slot| {
                (self.promotion_flags | self.spent_loan_flags)
                    & (1 << (slot + if receipt { 4 } else { 0 }))
                    != 0
            })
        {
            return false;
        }
        let Some((next_wall, next_clock)) = self.next else {
            return false;
        };
        if clock.is_some() != next_clock.is_some() {
            return false;
        }
        let bps = (u128::from(self.air_bps) * u128::from(self.share_percent) / 100).max(1);
        let cost = ((u128::from(self.ordinary_owner_bytes) + u128::from(self.overhead_bytes))
            * 8000)
            .div_ceil(bps) as u64;
        match (clock, next_clock) {
            (Some(now), Some(next)) => next.checked_sub(cost).is_some_and(|start| now >= start),
            _ => next_wall
                .checked_sub(Duration::from_millis(cost))
                .is_some_and(|start| wall >= start),
        }
    }
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn ready_for_command_batch(
        &self,
        wall: Instant,
        clock: Option<u64>,
        ids: &[u64],
        bytes: usize,
    ) -> bool {
        if ids.is_empty() || ids.iter().any(|id| self.replayed_command(*id)) {
            return self.ready(wall, clock) && Self::reached(self.next_packet, wall, clock);
        }
        self.ready_for_command(wall, clock, ids[0], bytes, true)
    }
    pub(crate) fn replayed_command(&self, id: u64) -> bool {
        self.promotion_contracts[..usize::from(self.promotion_contract_count)]
            .iter()
            .position(|stored| *stored == id)
            .is_some_and(|slot| (self.promotion_flags | self.spent_loan_flags) & (1 << slot) != 0)
    }
    pub(super) fn batch_tail_ready(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
        canonical: bool,
    ) -> bool {
        self.control_tail_ready(wall, clock, id, bytes, canonical, false)
    }
    pub(super) fn control_tail_ready(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
        canonical: bool,
        receipt: bool,
    ) -> bool {
        let Some((quiet, quiet_clock)) = self.next_packet else {
            return false;
        };
        let gap = u64::from(self.packet_gap_ms);
        if !self.command_tail_open
            || (self.tail_kind == TailKind::Receipt) != receipt
            || !(2..=55).contains(&gap)
        {
            return false;
        }
        let opened = (
            quiet - Duration::from_millis(gap),
            quiet_clock.map(|t| t.saturating_sub(gap)),
        );
        let until = (
            opened.0 + Duration::from_millis(gap / 2),
            opened.1.map(|t| t.saturating_add(gap / 2)),
        );
        let promoted_command = !receipt
            && self.promotion_contracts[..usize::from(self.promotion_contract_count)].contains(&id);
        canonical
            && bytes > 0
            && self.late_command_len > 0
            && !promoted_command
            && usize::from(self.late_command_len)
                .checked_add(bytes)
                .is_some_and(|total| total <= super::super::RADIO_COMMAND_BATCH_MAX_BYTES)
            && clock.is_some() == self.late_command_virtual
            && Self::reached(Some(opened), wall, clock)
            && !Self::reached(Some(until), wall, clock)
    }
    pub(crate) fn ready_for_receipt(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
    ) -> bool {
        self.ready_for(wall, clock, true)
            || self.completed_owner_control_ready(wall, clock, id, bytes, true, true)
            || self.control_tail_ready(wall, clock, id, bytes, true, true)
    }
    pub(crate) fn committed_receipt(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
        accepted: usize,
        complete: bool,
    ) -> bool {
        if accepted == 0 {
            return false;
        }
        let joined = self.control_tail_ready(wall, clock, id, bytes, true, true);
        let owner_loan = !self.ready_for(wall, clock, true)
            && !joined
            && self.completed_owner_control_ready(wall, clock, id, bytes, true, true);
        self.committed(wall, clock, accepted);
        if owner_loan {
            self.remember_spent_loan(id, true);
        }
        if joined && complete && accepted == bytes {
            self.remember_promotion(id, true);
        }
        joined
    }
    /// One later canonical receipt can share the first receipt's already-open
    /// packet. A partial write consumes the slot; no new close credit is given.
    pub(crate) fn allow_single_receipt_tail(&mut self, id: u64, bytes: usize) {
        self.allow_single_command_tail(id, bytes);
        if self.command_tail_open {
            self.tail_kind = TailKind::Receipt;
        }
    }
    /// A successful pair can accept its third command while the same modem
    /// packet is still collecting UART bytes. Never wait to fill that slot.
    /// Use only half the existing quiet gap (at most 27ms); the byte/frame
    /// limit and the separate UART stop-bit check still apply.
    pub(crate) fn allow_command_batch_tail(&mut self, ids: [u64; 2], bytes: usize) {
        if ids[0] == ids[1]
            || bytes == 0
            || bytes >= super::super::RADIO_COMMAND_BATCH_MAX_BYTES
            || !(2..=55).contains(&self.packet_gap_ms)
        {
            return;
        }
        if let Some((_, clock)) = self.next_packet {
            self.late_command_id = ids[0];
            self.late_command_len = bytes as u8;
            self.late_command_virtual = clock.is_some();
            self.command_tail_open = true;
            self.tail_kind = TailKind::CommandPair;
        }
    }
    /// Air serialization can deliver the second relay command after the first
    /// was already written. Reserve only one continuation in that same packet;
    /// it consumes no extra close permit and cannot authorize a fresh pair.
    pub(crate) fn allow_single_command_tail(&mut self, id: u64, bytes: usize) {
        if bytes == 0
            || bytes >= super::super::RADIO_COMMAND_BATCH_MAX_BYTES
            || !(2..=55).contains(&self.packet_gap_ms)
            || !self.promotion_contracts[..usize::from(self.promotion_contract_count)].contains(&id)
        {
            return;
        }
        if let Some((_, clock)) = self.next_packet {
            self.late_command_id = id;
            self.late_command_len = bytes as u8;
            self.late_command_virtual = clock.is_some();
            self.command_tail_open = true;
            self.tail_kind = TailKind::SingleCommand;
        }
    }
    pub(super) fn late_sibling_ready(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        encoded_len: usize,
        canonical_unsequenced: bool,
    ) -> bool {
        let first_id = self.late_command_id;
        let first_len = usize::from(self.late_command_len);
        let virtual_domain = self.late_command_virtual;
        if first_len == 0 || (self.command_tail_open && self.tail_kind != TailKind::SingleCommand) {
            return false;
        }
        canonical_unsequenced
            && self.early_frame_outstanding
            && id != first_id
            && encoded_len > 0
            && first_len
                .checked_add(encoded_len)
                .is_some_and(|len| len <= 128)
            && virtual_domain == clock.is_some()
            && !Self::reached(self.next, wall, clock)
            && Self::reached(self.next_packet, wall, clock)
    }
    /// Charge every accepted byte. First partial/error cannot license another
    /// frame; any positive late-sibling prefix consumes the sole remaining slot.
    pub(crate) fn committed_command(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        command: (u64, usize),
        canonical_unsequenced: bool,
        accepted: usize,
        full_io_success: bool,
    ) -> bool {
        let (id, encoded_len) = command;
        if accepted == 0 {
            return false;
        }
        let batch_tail = self.batch_tail_ready(wall, clock, id, encoded_len, canonical_unsequenced);
        let late = self.late_sibling_ready(wall, clock, id, encoded_len, canonical_unsequenced);
        let admissible = self.ready_for(wall, clock, true);
        let owner_loan =
            !self.ready_for_existing_command(wall, clock, id, encoded_len, canonical_unsequenced)
                && self.completed_owner_control_ready(
                    wall,
                    clock,
                    id,
                    encoded_len,
                    canonical_unsequenced,
                    false,
                );
        self.committed(wall, clock, accepted);
        if owner_loan {
            self.remember_spent_loan(id, false);
        }
        // Keep the existing first-loan semantics; historical IDs do not
        // create another slot in the current outstanding loan epoch.
        if !batch_tail
            && !late
            && (admissible || owner_loan)
            && canonical_unsequenced
            && full_io_success
            && accepted == encoded_len
            && (1..=128).contains(&encoded_len)
            && self.early_frame_outstanding
        {
            self.late_command_id = id;
            self.late_command_len = encoded_len as u8;
            self.late_command_virtual = clock.is_some();
            self.command_tail_open = false;
        }
        if batch_tail && full_io_success && accepted == encoded_len {
            // This continues the pair's physical packet; it does not spend
            // another close permit or refresh the global promotion cooldown.
            self.remember_promotion(id, false);
        }
        batch_tail
    }
}
