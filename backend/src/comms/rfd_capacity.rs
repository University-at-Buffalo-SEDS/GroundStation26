//! Capacity backpressure before UART offload, independent of modem MAC/turns.
//! Retain the next frame in its priority queue until one bounded airtime share
//! has drained. Bounded write batches also leave a serial packet boundary.
//! No AUX, GRANT, receive windows, accumulated idle credit or blocking sleep.
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TailKind {
    CommandPair,
    SingleCommand,
    Receipt,
}

pub(crate) struct Defaults {
    pub air_bps: u64,
    pub overhead_bytes: u64,
    pub packet_burst_ms: u64,
    pub packet_gap_ms: u64,
    pub host_share_percent: u64,
}

pub(crate) struct Capacity {
    next: Option<(Instant, Option<u64>)>,
    next_packet: Option<(Instant, Option<u64>)>,
    packet_started: Option<(Instant, Option<u64>)>,
    last_forced_boundary: Option<(Instant, Option<u64>)>,
    last_receipt_boundary: Option<(Instant, Option<u64>)>,
    promotion_contracts: [u64; 4],
    promotion_flags: u8,
    spent_loan_flags: u8,
    promotion_contract_count: u8,
    promotion_contract_cursor: u8,
    early_frame_outstanding: bool,
    ordinary_owner_bytes: u16,
    completed_ordinary_owner: bool,
    late_command_id: u64,
    late_command_len: u8,
    late_command_virtual: bool,
    command_tail_open: bool,
    tail_kind: TailKind,
    ordinary_service_credit_ms: u8,
    extra_close_owed: bool,
    packet_burst_ms: u16,
    uart_baud: u32,
    packet_gap_ms: u16,
    air_bps: u64,
    share_percent: u64,
    overhead_bytes: u64,
    /// A percentage (the share is 1..=100); u8 keeps the fixed host state small.
    default_share_percent: u8,
    fixed_share: bool,
    /// Air turn-taking (profile `transport.turn_period_ms`, declared in the
    /// tuple); its gate only on the station's direct RFD link. Boxed: the
    /// capacity's fixed host state stays one pointer larger.
    turn: Option<Box<Turns>>,
}

/// After an AV-bay transmission ends, the station writes once, coalesced, in
/// the gap before the AV bay's next turn (docs: GroundStation26
/// docs/backend/rfd-modem-check.md "Turn-taking"; FirmwareSimulator
/// docs/rfd-air-scheduling.md). Two ASYNC modems transmitting at once lose
/// both packets: the RFD900x2 bench pair lost 97-99% that way.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Turns {
    period_ms: u16,
    quiet_ms: u16,
    gate: Option<TurnGate>,
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TurnGate {
    /// Quiet air that ends another station's transmission (TURN_QUIET_MS, or
    /// derived from the modem's serial break by the profile).
    quiet_ms: u16,
    last_air_rx: Option<(Instant, Option<u64>)>,
    served_rx: Option<(Instant, Option<u64>)>,
    last_start: Option<(Instant, Option<u64>)>,
    bypass: bool,
    /// The link is an RRLS that relays (no takeover): it keeps its pacing.
    standby: bool,
    /// Standby only: the frame being admitted is the RRLS's own (observe
    /// refresh, discovery queries), sent only after the quiet time of quiet
    /// air or once it has waited STANDBY_MAX_WAIT_MS. Relayed frames are not.
    sense: bool,
    /// Standby: when the RRLS's own frame first found the air busy.
    held_since: Option<(Instant, Option<u64>)>,
    /// The primary relies on an RRLS relay: it free-runs at normal pacing.
    /// While relaying, the RRLS forwards RF's burst right after hearing it,
    /// in the very gap the station would write into, so the station's turn
    /// writes met the relay at RF (at boot RF then got none of the station's
    /// time sync for 10 s and stranded a FLIGHT_STATE write).
    relaying: bool,
    /// The current packet was started by a bypassing frame (ABORT, mesh
    /// control): it did not use the turn, and ordinary frames may not join it.
    out_of_turn: bool,
    /// The frame being admitted is RR mesh control alone (HEALTH, READY,
    /// budget/RF-profile control). Written in the gap it does not spend the
    /// station's turn: the gap stays open for the turn's own write.
    control_only: bool,
    /// The current packet is a HEALTH started in the station's gap that no
    /// frame has joined yet: the first frame joining its burst spends the turn.
    health_turn: bool,
    /// The last heard air that carried an AV-bay frame (HeardSource::AvBay,
    /// stamped when the frame decoded). Once AV-bay air is known only it
    /// opens a station turn: the RRLS's writes and the station's own frames
    /// relayed back are heard air too (port of second-gap-health 1ab9ce2 /
    /// 185b3b9, without its standby RRLS second gap).
    av_rx: Option<(Instant, Option<u64>)>,
    /// The AV-bay air the last turn write answered.
    served_av: Option<(Instant, Option<u64>)>,
    /// The frame being admitted is the station's own mesh frame (pairing,
    /// settings, position): it keeps the any-air rule (port of 8192bb0).
    mesh_own: bool,
    /// Bytes committed to the current packet (reset when a packet starts).
    packet_bytes: u32,
}
/// Whose frame a run of heard air carried (decoded SEDSnet sender).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeardSource {
    /// An AV-bay board: any source but the station and the RRLS, or a plain
    /// frame whose header does not decode (only the AV bay writes those).
    AvBay,
    /// The station (SEDSnet sender "GS", or the RR envelope kinds 5 and 6).
    Station,
}
/// A turn's write takes no more frames once it is within this much of its
/// byte share (see Capacity::packet_ready; port of 52c5c3a).
pub(crate) const TURN_JOIN_RESERVE_BYTES: u64 = 64;
/// A standby RRLS sends its own frames after the gate's quiet time of no air
/// (no AV-bay or station bytes heard): sent blind, most met GS or RF air and
/// 79% were lost RRLS->GS (radio-tx-storm rrls-txgap root cause). It waits no
/// longer than this, then sends anyway.
pub(crate) const STANDBY_MAX_WAIT_MS: u64 = 200;
/// The AV bay's transmission has ended once no air byte arrived for this long
/// (the default; the shipped profile derives it from S6).
pub(crate) const TURN_QUIET_MS: u64 = 20;
/// No AV-bay air for this long (out of range, RF off or not yet heard): the
/// station free-runs. Turns exist to avoid colliding with RF; with RF silent
/// that reason is gone, so free-run writes use normal pacing, each packet
/// still bounded to the turn's 15% burst so a returning AV bay is heard.
pub(crate) const TURN_FREE_RUN_SILENCE_MS: u64 = 1_000;
fn since_ms(from: (Instant, Option<u64>), wall: Instant, virtual_ms: Option<u64>) -> u64 {
    match (virtual_ms, from.1) {
        (Some(now), Some(then)) => now.saturating_sub(then),
        _ => wall
            .saturating_duration_since(from.0)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64,
    }
}
fn later(a: (Instant, Option<u64>), b: (Instant, Option<u64>)) -> bool {
    match (a.1, b.1) {
        (Some(x), Some(y)) => x > y,
        _ => a.0 > b.0,
    }
}
impl TurnGate {
    pub(crate) fn open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        if self.bypass || (self.relaying && !self.standby) {
            return true;
        }
        if self.standby {
            return !self.sense
                || self.quiet(wall, virtual_ms)
                || self
                    .held_since
                    .is_some_and(|held| since_ms(held, wall, virtual_ms) >= STANDBY_MAX_WAIT_MS);
        }
        match self.last_air_rx {
            None => true,
            Some(rx) => {
                let silent = since_ms(rx, wall, virtual_ms);
                if silent >= TURN_FREE_RUN_SILENCE_MS {
                    return true;
                }
                // Only AV-bay air opens a turn (once any is known); AV bay silent
                // for 1 s: free-run. The station's own mesh frames keep the
                // any-air rule: with one write per AV-bay turn they waited behind
                // the SDK frames and RRLS pairing failed (turns-b3).
                let new_turn = match self.av_rx.filter(|_| !self.mesh_own) {
                    Some(av) if since_ms(av, wall, virtual_ms) >= TURN_FREE_RUN_SILENCE_MS => {
                        return true;
                    }
                    Some(av) => self.served_av.is_none_or(|served| later(av, served)),
                    None => self.served_rx.is_none_or(|served| later(rx, served)),
                };
                silent >= u64::from(self.quiet_ms) && new_turn
            }
        }
    }
    fn quiet(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.last_air_rx
            .is_none_or(|rx| since_ms(rx, wall, virtual_ms) >= u64::from(self.quiet_ms))
    }
    fn started(&mut self, wall: Instant, virtual_ms: Option<u64>) {
        self.held_since = None;
        self.packet_bytes = 0;
        // A frame that is never held for a turn (ABORT, mesh control) and
        // starts out of turn does not use the station's turn, and ordinary
        // frames do not join its burst (mid-turn that would open the air to
        // frames that must wait for the gap). Started in the station's own
        // gap, it is the turn's write: ordinary frames may join it, so
        // HEALTH does not cost an extra air packet (R2-confirm: HEALTH alone
        // was 2 of the station's 6.95 air packets/s).
        self.out_of_turn = (self.bypass || self.control_only)
            && !self.standby
            && !TurnGate {
                bypass: false,
                ..*self
            }
            .open(wall, virtual_ms);
        if self.out_of_turn {
            return;
        }
        self.last_start = Some((wall, virtual_ms));
        // HEALTH in the station's gap lets the turn's frames join its burst
        // (one air packet) and spends the turn only once one does: alone, a
        // frame that misses the burst (its airtime pacing not yet due) still
        // gets the gap, as before.
        self.health_turn = self.control_only;
        if self.control_only {
            return;
        }
        self.spend();
    }
    fn spend(&mut self) {
        self.health_turn = false;
        self.served_rx = self.last_air_rx;
        self.served_av = self.av_rx;
    }
    fn detail(&self, wall: Instant, virtual_ms: Option<u64>) -> String {
        format!(
            " turn_open={} air_rx_age_ms={} served={} bypass={} standby={} sense={} held_ms={}",
            self.open(wall, virtual_ms),
            self.last_air_rx
                .map_or(-1, |rx| since_ms(rx, wall, virtual_ms) as i64),
            self.last_air_rx
                .is_some_and(|rx| self.served_rx.is_some_and(|served| !later(rx, served))),
            self.bypass,
            self.standby,
            self.sense,
            self.held_since
                .map_or(-1, |held| since_ms(held, wall, virtual_ms) as i64)
        )
    }
}
/// All modems share one half-duplex channel and each host paces only its own
/// UART, just under one modem's drain rate. Air the host hears from others is
/// charged to its own bucket, so busy hosts together stay under the drain and
/// no modem buffer (4 KiB, no RTS/CTS) overflows. Heard air takes at most
/// this share of the bucket, so a busy neighbour never starves this host.
const HEARD_AIR_MAX_PERCENT: u64 = 60;
/// Heard-air credit carried over a quiet spell, in us.
const HEARD_CREDIT_MAX_US: u64 = 150_000;

/// Air heard from other modems not yet charged, and the credit (us of this
/// host's air time) heard traffic may still take.
pub(crate) struct HeardAir {
    pending_us: u64,
    credit_us: u64,
    at: Option<(Instant, Option<u64>)>,
}
impl Default for HeardAir {
    fn default() -> Self {
        Self {
            pending_us: 0,
            credit_us: HEARD_CREDIT_MAX_US,
            at: None,
        }
    }
}
impl HeardAir {
    /// Charge `air_bytes` heard from other modems (payload plus per-packet
    /// overhead) to `cap`, at most HEARD_AIR_MAX_PERCENT of its pacing.
    pub(crate) fn charge(
        &mut self,
        cap: &mut Capacity,
        wall: Instant,
        virtual_ms: Option<u64>,
        air_bytes: u64,
    ) {
        let elapsed_ms = match (self.at, virtual_ms) {
            (None, _) => 0,
            (Some((_, Some(then))), Some(now)) => now.saturating_sub(then),
            (Some((then, _)), _) => wall
                .saturating_duration_since(then)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        };
        self.at = Some((wall, virtual_ms));
        self.credit_us = self
            .credit_us
            .saturating_add(elapsed_ms.saturating_mul(10 * HEARD_AIR_MAX_PERCENT))
            .min(HEARD_CREDIT_MAX_US);
        let cost_us = (u128::from(air_bytes) * 8_000_000)
            .div_ceil(cap.paced_bps())
            .min(u128::from(u64::MAX)) as u64;
        let charged = cost_us.min(self.credit_us);
        self.credit_us -= charged;
        self.pending_us = self.pending_us.saturating_add(charged);
        let millis = self.pending_us / 1_000;
        self.pending_us %= 1_000;
        cap.charge_heard_air_ms(wall, virtual_ms, millis);
    }
}
fn bounded_env(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|value| (min..=max).contains(value))
        .unwrap_or(default)
}
impl Capacity {
    pub(crate) fn effective_budget_snapshot(
        &self,
        uart_baud: u32,
        hardware_flow_control: bool,
    ) -> super::EffectiveRadioBudget {
        super::EffectiveRadioBudget {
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
    fn turn_period_ms(&self) -> u16 {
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
    fn gate(&self) -> Option<&TurnGate> {
        self.turn.as_ref().and_then(|turns| turns.gate.as_ref())
    }
    fn gate_mut(&mut self) -> Option<&mut TurnGate> {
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
            if gate.relaying || gate.standby {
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
    fn turn_open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_none_or(|turn| turn.open(wall, virtual_ms))
    }
    /// A turn's write is bounded so it ends before the AV bay's next turn: the
    /// same 15% of the period the AV bay's own burst may use.
    fn effective_burst_ms(&self) -> u64 {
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
    fn completed_owner_control_ready(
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
            || bytes > super::RADIO_COMMAND_BATCH_MAX_BYTES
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
    fn batch_tail_ready(
        &self,
        wall: Instant,
        clock: Option<u64>,
        id: u64,
        bytes: usize,
        canonical: bool,
    ) -> bool {
        self.control_tail_ready(wall, clock, id, bytes, canonical, false)
    }
    fn control_tail_ready(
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
                .is_some_and(|total| total <= super::RADIO_COMMAND_BATCH_MAX_BYTES)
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
            || bytes >= super::RADIO_COMMAND_BATCH_MAX_BYTES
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
            || bytes >= super::RADIO_COMMAND_BATCH_MAX_BYTES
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
    fn late_sibling_ready(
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
    fn contract_slot(&mut self, id: u64) -> usize {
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
    fn remember_promotion(&mut self, id: u64, receipt: bool) {
        let slot = self.contract_slot(id);
        self.promotion_flags |= 1 << (slot + if receipt { 4 } else { 0 });
    }
    fn remember_spent_loan(&mut self, id: u64, receipt: bool) {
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
        (self.turn_paced(wall, virtual_ms) || Self::reached(self.next, wall, virtual_ms))
            && self.packet_ready(wall, virtual_ms)
    }
    /// Taking turns with the AV bay (not standby, not free-running).
    fn turn_paced(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.gate().is_some_and(|turn| {
            !turn.standby
                && !turn.relaying
                && turn
                    .last_air_rx
                    .is_some_and(|rx| since_ms(rx, wall, virtual_ms) < TURN_FREE_RUN_SILENCE_MS)
        })
    }
    fn reached(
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
    fn paced_bps(&self) -> u128 {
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
#[cfg(test)]
#[path = "rfd_capacity/tests.rs"]
mod tests;
#[cfg(test)]
mod funded_extra_close_tests {
    use super::*;
    #[test]
    fn extra_close_requires_actual_service_and_repayment_without_forgiving_air_debt() {
        let wall = Instant::now();
        let mut c = Capacity::new(64_000, 35, 16);
        c.committed(wall, Some(0), 55);
        c.drained_virtual(4786);
        let debt = c.next.unwrap().1;
        let quiet = c.next_packet.unwrap().1;
        assert!(c.close_packet_batch_for_contract(wall, Some(0), Some((1, false))));
        assert!(
            !c.close_packet_batch_for_contract(wall, Some(60), Some((2, false))),
            "no idle credit"
        );
        c.note_successful_ordinary_service(75);
        assert!(
            !c.close_packet_batch_for_contract(wall, Some(60), Some((2, false))),
            "insufficient funded service"
        );
        c.note_successful_ordinary_service(48);
        assert!(c.close_packet_batch_for_contract(wall, Some(60), Some((2, false))));
        assert!(c.extra_close_owed());
        assert_eq!(c.next.unwrap().1, debt, "no airtime forgiveness");
        assert_eq!(c.next_packet.unwrap().1, quiet, "no new readiness");
        assert!(
            !c.close_packet_batch_for_contract(wall, Some(120), Some((3, false))),
            "one unpaid extra close only"
        );
        c.note_successful_ordinary_service(48);
        assert!(!c.extra_close_owed());
        assert!(
            !c.close_packet_batch_for_contract(wall, Some(120), Some((3, false))),
            "refill still bounded"
        );
        c.note_successful_ordinary_service(75);
        assert!(c.close_packet_batch_for_contract(wall, Some(120), Some((3, false))));
    }
}
#[cfg(test)]
mod funded_wall_and_partial_tests {
    use super::*;
    #[test]
    fn wall_clock_funding_and_failed_prefix_keep_actual_debt_and_credit_ownership() {
        let start = Instant::now();
        let mut c = Capacity::new(64_000, 35, 16);
        c.committed(start, None, 55);
        c.drained(start + Duration::from_millis(5));
        assert!(c.close_packet_batch_for_contract(start, None, Some((1, false))));
        assert!(!c.close_packet_batch_for_contract(
            start + Duration::from_millis(60),
            None,
            Some((2, false))
        ));
        c.note_successful_ordinary_service(176);
        assert_eq!(c.ordinary_service_credit_ms, 55);
        let debt = c.next.unwrap().0;
        let quiet = c.next_packet.unwrap().0;
        assert!(c.close_packet_batch_for_contract(
            start + Duration::from_millis(60),
            None,
            Some((2, false))
        ));
        assert_eq!(c.next.unwrap().0, debt);
        assert_eq!(c.next_packet.unwrap().0, quiet);
        assert_eq!(c.ordinary_service_credit_ms, 0);
        assert!(c.extra_close_owed());
        // Counted physical acceptance of a failed prefix is still charged. It is
        // not a successful logical ordinary frame and cannot fund/repay the bank.
        c.committed(start + Duration::from_millis(70), None, 5);
        c.note_successful_ordinary_service(0);
        assert_eq!(c.ordinary_service_credit_ms, 0);
        assert!(c.extra_close_owed());
        assert!(!c.close_packet_batch_for_contract(
            start + Duration::from_millis(80),
            None,
            Some((3, false))
        ));
        assert!(c.next.unwrap().0 > debt);
    }
}

#[cfg(test)]
mod funded_gap_scope_tests {
    use super::*;
    #[test]
    fn unsupported_idle_gaps_never_expand_the_literal_55ms_bank() {
        for gap in [0u16, 56, 1000] {
            let wall = Instant::now();
            let mut c = Capacity::new(64_000, 35, 16);
            c.packet_gap_ms = gap;
            assert!(c.close_packet_batch_for_contract(wall, Some(0), Some((1, false))));
            c.note_successful_ordinary_service(4096);
            assert_eq!(c.ordinary_service_credit_ms, 55);
            assert!(
                !c.close_packet_batch_for_contract(wall, Some(1), Some((2, false))),
                "gap={gap} must retain original close policy"
            );
            assert_eq!(c.ordinary_service_credit_ms, 55);
            assert!(!c.extra_close_owed());
        }
    }
}

#[cfg(test)]
mod late_sibling_prototype_tests {
    use super::*;
    fn prefix(first_len: usize, accepted: usize, success: bool) -> (Capacity, Instant) {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, Some(30000), 21);
        cap.drained_virtual(30001927);
        assert!(cap.ready_for_command(wall, Some(30001), 1, first_len, true));
        cap.committed_command(wall, Some(30001), (1, first_len), true, accepted, success);
        cap.drained_virtual(30006712);
        cap.close_packet_batch_for_contract(wall, Some(30001), Some((1, false)));
        (cap, wall)
    }
    #[test]
    fn captured117_after_quiet_matches_queued_pair_debt() {
        let (mut cap, w) = prefix(55, 55, true);
        assert!(!cap.ready_for_command(w, Some(30061), 2, 62, true));
        assert!(cap.ready_for_command(w, Some(30062), 2, 62, true));
        assert!(!cap.ready_for(w, Some(30062), true));
        cap.committed_command(w, Some(30062), (2, 62), true, 62, true);
        assert_eq!(cap.next.unwrap().1, Some(30156));
        assert!(cap.late_command_len == 0);
        for now in [30062, 30100, 30155] {
            assert!(!cap.ready_for_command(w, Some(now), 3, 1, true));
        }
        assert!(cap.ready(w, Some(30156)));
    }
    #[test]
    fn same_epoch_retry_and_noncanonical_metadata_do_not_extend() {
        let (cap, w) = prefix(55, 55, true);
        assert!(!cap.ready_for_command(w, Some(30062), 1, 62, true));
        assert!(!cap.ready_for_command(w, Some(30062), 2, 62, false));
        let mut c = Capacity::new(64000, 15, 16);
        c.committed(w, Some(0), 21);
        c.committed_command(w, Some(1), (9, 55), false, 55, true);
        assert!(c.late_command_len == 0);
    }
    #[test]
    fn first_partial_or_flush_error_never_licenses() {
        for (n, ok) in [(1, false), (54, true), (55, false)] {
            let (c, w) = prefix(55, n, ok);
            assert!(c.late_command_len == 0);
            assert_eq!(
                c.ready_for_command(w, Some(30062), 2, 62, true),
                c.ready_for(w, Some(30062), true)
            );
        }
    }
    #[test]
    fn partial_second_consumes_slot_and_actual_debt() {
        for n in [1, 31, 61] {
            let (mut c, w) = prefix(55, 55, true);
            c.committed_command(w, Some(30062), (2, 62), true, n, false);
            assert!(c.late_command_len == 0);
            let next = c.next.unwrap().1.unwrap();
            assert_eq!(next, 30091 + ((n as u64 + 16) * 8000).div_ceil(9600));
            assert!(!c.ready_for_command(w, Some(next - 1), 3, 1, true));
        }
    }
    #[test]
    fn zero_prefix_error_keeps_epoch_without_sliding() {
        let (mut c, w) = prefix(55, 55, true);
        let debt = c.next.unwrap().1;
        c.committed_command(w, Some(30062), (2, 62), true, 0, false);
        assert_eq!(c.next.unwrap().1, debt);
        assert_eq!(c.late_command_id, 1);
        assert!(c.ready_for_command(w, Some(30062), 2, 62, true));
    }
    #[test]
    fn strict_total_wire_byte_and_frame_bounds() {
        let (c, w) = prefix(55, 55, true);
        assert!(c.ready_for_command(w, Some(30062), 2, 73, true));
        assert!(!c.ready_for_command(w, Some(30062), 2, 74, true));
        assert!(!c.ready_for_command(w, Some(30062), 2, 0, true));
        let (c, w) = prefix(129, 129, true);
        assert!(c.late_command_len == 0);
        assert!(!c.ready_for_command(w, Some(30062), 2, 1, true));
    }
    #[test]
    fn already_queued_pair_has_no_third_slot() {
        let w = Instant::now();
        let mut c = Capacity::new(64000, 15, 16);
        c.committed(w, Some(30000), 21);
        c.committed_command_batch(w, Some(30001), [55, 62], 117);
        assert!(c.late_command_len == 0);
        assert!(!c.ready_for_command(w, Some(30062), 3, 1, true));
    }
    #[test]
    fn noncommand_commit_share_or_clock_domain_change_cannot_extend() {
        let (mut c, w) = prefix(55, 55, true);
        c.committed(w, Some(30062), 1);
        assert!(c.late_command_len == 0);
        let (mut c, w) = prefix(55, 55, true);
        c.apply_recovery_share(Some(35), w, Some(30002));
        assert!(c.late_command_len == 0);
        let (c, w) = prefix(55, 55, true);
        assert!(!c.ready_for_command(w + Duration::from_millis(62), None, 2, 62, true));
    }
    #[test]
    fn wall_only_loan_respects_full_quiet() {
        let w = Instant::now();
        let mut c = Capacity::new(64000, 15, 16);
        c.committed(w, None, 21);
        assert!(c.ready_for_command(w + Duration::from_millis(1), None, 1, 55, true));
        c.committed_command(w + Duration::from_millis(1), None, (1, 55), true, 55, true);
        c.close_packet_batch_for_contract(w + Duration::from_millis(1), None, Some((1, false)));
        c.drained(w + Duration::from_millis(7));
        assert!(!c.ready_for_command(w + Duration::from_millis(61), None, 2, 62, true));
        assert!(c.ready_for_command(w + Duration::from_millis(62), None, 2, 62, true));
    }
}

#[cfg(test)]
mod command_batch_tail_tests {
    use super::*;
    fn pair() -> (Capacity, Instant) {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, Some(30000), 21);
        cap.committed_command_batch(wall, Some(30002), [63, 55], 118);
        cap.drained(wall + Duration::from_millis(13));
        cap.drained_virtual(30013000);
        assert!(cap.close_command_batch(wall, Some(30002), [1, 2]));
        cap.allow_command_batch_tail([1, 2], 118);
        (cap, wall)
    }
    #[test]
    fn late_single_relay_window_has_one_slot_and_needs_a_completed_close() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, Some(30000), 21);
        cap.committed_command(wall, Some(30002), (1, 55), true, 55, true);
        cap.drained_virtual(30007000);
        cap.allow_single_command_tail(1, 55);
        assert!(
            !cap.command_tail_open,
            "unpromoted IO cannot grant a continuation"
        );
        assert!(cap.close_packet_batch_for_contract(wall, Some(30002), Some((1, false))));
        cap.allow_single_command_tail(1, 55);
        assert!(!cap.ready_for_command(wall, Some(30006), 2, 62, true));
        assert!(cap.ready_for_command(wall, Some(30018), 2, 137, true));
        assert!(!cap.ready_for_command(wall, Some(30018), 2, 138, true));
        assert!(!cap.ready_for_command(wall, Some(30018), 1, 62, true));
        assert!(!cap.ready_for_command(wall, Some(30034), 2, 62, true));
        assert!(cap.committed_command(wall, Some(30018), (2, 62), true, 62, true));
        assert!(!cap.ready_for_command(wall, Some(30018), 3, 1, true));
        assert!(!cap.command_tail_open);
    }

    #[test]
    fn late_third_retains_per_frame_airtime_and_one_boundary() {
        let (mut cap, wall) = pair();
        let previous_debt = cap.next.unwrap().1.unwrap();
        let boundary = cap.last_forced_boundary;
        let credit = cap.ordinary_service_credit_ms;
        assert!(!cap.ready_for(wall, Some(30018), true));
        assert!(cap.ready_for_command(wall, Some(30018), 3, 55, true));
        assert!(cap.committed_command(wall, Some(30018), (3, 55), true, 55, true));
        assert_eq!(
            cap.next.unwrap().1,
            Some(previous_debt + (71u64 * 8000).div_ceil(9600))
        );
        assert_eq!(cap.last_forced_boundary, boundary);
        assert_eq!(cap.ordinary_service_credit_ms, credit);
        assert!(!cap.close_packet_batch_for_contract(wall, Some(30018), Some((3, false))));
        for now in [30018, 30025, 30039, 30068] {
            assert!(!cap.ready_for_command(wall, Some(now), 4, 1, true));
        }
    }
    #[test]
    fn tail_never_extends_ids_metadata_bounds_or_clock_domains() {
        let (cap, wall) = pair();
        for (id, bytes, canonical) in [
            (1, 55, true),
            (2, 55, true),
            (3, 0, true),
            (3, 75, true),
            (3, 55, false),
        ] {
            assert!(!cap.ready_for_command(wall, Some(30018), id, bytes, canonical));
        }
        assert!(cap.ready_for_command(wall, Some(30018), 3, 74, true));
        assert!(!cap.ready_for_command(wall, Some(30012), 3, 55, true));
        assert!(!cap.ready_for_command(wall, Some(30040), 3, 55, true));
        assert!(!cap.ready_for_command(wall, None, 3, 55, true));
    }
    #[test]
    fn partial_tail_consumes_slot_and_zero_prefix_keeps_original_expiry() {
        for accepted in [0, 1, 54, 55] {
            let (mut cap, wall) = pair();
            let debt = cap.next.unwrap().1.unwrap();
            assert_eq!(
                cap.committed_command(wall, Some(30018), (3, 55), true, accepted, false),
                accepted > 0
            );
            if accepted == 0 {
                assert_eq!(cap.next.unwrap().1, Some(debt));
                assert!(cap.ready_for_command(wall, Some(30039), 3, 55, true));
                assert!(!cap.ready_for_command(wall, Some(30040), 3, 55, true));
            } else {
                assert_eq!(
                    cap.next.unwrap().1,
                    Some(debt + ((accepted as u64 + 16) * 8000).div_ceil(9600))
                );
                assert!(!cap.ready_for_command(wall, Some(30018), 4, 1, true));
            }
        }
    }
    #[test]
    fn ordinary_write_or_share_change_invalidates_tail() {
        let (mut cap, wall) = pair();
        cap.committed(wall, Some(30018), 1);
        assert_eq!(cap.late_command_len, 0);
        let (mut cap, wall) = pair();
        cap.apply_recovery_share(Some(35), wall, Some(30018));
        assert_eq!(cap.late_command_len, 0);
    }
    #[test]
    fn wall_domain_window_starts_at_actual_drain_and_does_not_roll_forward() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, None, 21);
        cap.committed_command_batch(wall, None, [63, 55], 118);
        cap.drained(wall + Duration::from_millis(13));
        assert!(cap.close_command_batch(wall, None, [1, 2]));
        cap.allow_command_batch_tail([1, 2], 118);
        assert!(!cap.ready_for_command(wall + Duration::from_millis(12), None, 3, 55, true));
        assert!(cap.ready_for_command(wall + Duration::from_millis(13), None, 3, 55, true));
        assert!(cap.ready_for_command(wall + Duration::from_millis(39), None, 3, 55, true));
        assert!(!cap.ready_for_command(wall + Duration::from_millis(40), None, 3, 55, true));
        assert!(!cap.ready_for_command(wall + Duration::from_millis(18), Some(30018), 3, 55, true));
    }
}

#[cfg(test)]
mod completed_owner_pilot_tests {
    use super::*;
    #[test]
    fn legacy374_paid_owner_does_not_hold_fresh_command_until_650_minus155() {
        let wall = Instant::now();
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.committed(wall, Some(29_929), 374);
        cap.drained_virtual(29_962_000);
        cap.certify_completed_ordinary_owner(374, true);
        assert_eq!(cap.next_air_virtual_ms(), Some(30_579));
        assert!(!cap.ready_for(wall, Some(30_020), true));
        assert!(
            cap.ready_for_command(wall, Some(30_020), 0x3448f8465a7762b6, 55, true),
            "fresh command must use one completed ordinary owner, preserving all650ms debt"
        );
    }
}

#[cfg(test)]
#[path = "rfd_capacity/completed_owner_invariants.rs"]
mod completed_owner_invariants;

#[cfg(test)]
mod owner_loan_spent_history_tests {
    use super::*;
    fn paid_owner() -> (Capacity, Instant) {
        let wall = Instant::now();
        let mut c = Capacity::new(32_000, 15, 16);
        c.committed(wall, Some(29_929), 374);
        c.drained_virtual(29_962_000);
        c.certify_completed_ordinary_owner(374, true);
        (c, wall)
    }
    #[test]
    fn denied_close_does_not_refund_a_borrowed_command_contract() {
        let (mut c, w) = paid_owner();
        assert!(c.close_packet_batch_for_contract(w, Some(29_999), Some((99, false))));
        assert!(c.ready_for_command(w, Some(30_020), 1, 55, true));
        c.committed_command(w, Some(30_020), (1, 55), true, 55, true);
        assert!(c.replayed_command(1), "spent even without a forced close");
        assert!(!c.close_packet_batch_for_contract(w, Some(30_020), Some((1, false))));
        c.committed(w, Some(30_700), 374);
        c.certify_completed_ordinary_owner(374, true);
        assert!(
            !c.ready_for_command(w, Some(30_790), 1, 55, true),
            "same retry is not fresh after another ordinary owner"
        );
        assert!(c.ready_for_command(w, Some(30_790), 2, 55, true));
    }
    #[test]
    fn first_real_close_still_works_after_spent_loan_recording() {
        let (mut c, w) = paid_owner();
        c.committed_command(w, Some(30_020), (1, 55), true, 55, true);
        assert!(c.replayed_command(1));
        assert!(
            c.close_packet_batch_for_contract(w, Some(30_020), Some((1, false))),
            "air borrowing is not an already-used close permit"
        );
    }
    #[test]
    fn partial_batch_records_only_original_frames_actually_begun() {
        let (mut c, w) = paid_owner();
        c.committed_canonical_command_batch(w, Some(30_020), [55, 61], [1, 2], 1);
        assert!(c.replayed_command(1));
        assert!(!c.replayed_command(2));
        assert_eq!(c.next_air_virtual_ms(), Some(30_608));
    }
    #[test]
    fn receipt_spent_history_never_drops_another_owner_or_late_duplicate() {
        let (mut c, w) = paid_owner();
        c.close_packet_batch_for_contract(w, Some(29_999), Some((99, true)));
        assert!(c.ready_for_receipt(w, Some(30_020), 1, 63));
        c.committed_receipt(w, Some(30_020), 1, 63, 63, true);
        assert!(!c.close_packet_batch_for_contract(w, Some(30_020), Some((1, true))));
        c.committed(w, Some(30_800), 374);
        c.certify_completed_ordinary_owner(374, true);
        assert!(!c.completed_owner_control_ready(w, Some(30_890), 1, 63, true, true));
        assert!(
            c.ready_for_receipt(w, Some(31_450), 1, 63),
            "same ack_for is paced, not discarded"
        );
    }
}

#[cfg(test)]
mod completed_owner_quiet_phase_tests {
    use super::*;
    #[test]
    fn new_permit_requires_existing_stopbit_quiet_without_changing_155ms_path() {
        let w = Instant::now();
        let mut c = Capacity::new(32_000, 15, 16);
        c.committed(w, Some(29_929), 374);
        c.drained_virtual(29_962_000);
        c.certify_completed_ordinary_owner(374, true);
        assert!(
            c.packet_ready(w, Some(30_000)),
            "old within-burst rule remains"
        );
        assert!(!c.ready_for_command(w, Some(30_000), 1, 55, true));
        assert!(!c.ready_for_receipt(w, Some(30_016), 1, 63));
        assert!(c.ready_for_command(w, Some(30_017), 1, 55, true));
        assert!(c.ready_for_receipt(w, Some(30_017), 1, 63));
        assert!(
            !c.ready_for(w, Some(30_017), true),
            "generic155ms loan is unchanged"
        );
        assert_eq!(c.next_air_virtual_ms(), Some(30_579));
    }
    /// The station's own mesh frames (pairing, settings, position) keep the
    /// any-air rule: they open in the gap after any heard air, not only
    /// after AV-bay air. With one station write per AV-bay turn, its SDK
    /// frames took every turn, the pairing frame waited behind them, and
    /// pairing failed (fullnet turns-b3: "Pairing frame deferred by radio
    /// settings backpressure", one settings frame in 55 s). Port of 8192bb0.
    #[test]
    fn the_station_own_mesh_frames_open_after_any_air() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.note_heard_source(HeardSource::AvBay, (wall, Some(1000)));
        cap.committed(wall, Some(1030), 20);
        // The RRLS writes in the second gap.
        cap.note_air_rx((wall, Some(1120)));
        assert!(
            !cap.packet_ready(wall, Some(1150)),
            "SDK frames wait for the AV bay's next burst"
        );
        cap.set_turn_mesh_own(true);
        assert!(
            cap.packet_ready(wall, Some(1150)),
            "the station's own mesh frame takes the gap after the RRLS"
        );
        cap.set_turn_mesh_own(false);
        assert!(!cap.packet_ready(wall, Some(1150)));
    }
    /// A turn's write is bounded in bytes too: frames join it only while it
    /// holds less than 15% of the period at the UART rate (less one small
    /// frame). Started up to 30 ms into the write, a large frame took station
    /// writes to about 430 B (fullnet p95), ending on RF's next burst. Port of 52c5c3a.
    #[test]
    fn a_turn_write_is_bounded_in_bytes() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.committed(wall, Some(1030), 100);
        assert!(
            cap.packet_ready(wall, Some(1035)),
            "100 B: more frames may join"
        );
        cap.committed(wall, Some(1036), 200);
        assert!(
            !cap.packet_ready(wall, Some(1040)),
            "300 B of the 345 B share: the write is full"
        );
    }
    /// Only AV-bay air opens the station's turn: the RRLS's writes are heard
    /// air too, but they are not an AV-bay turn; with no AV-bay air for 1 s the
    /// station free-runs. Port of 1ab9ce2 / 185b3b9.
    #[test]
    fn the_station_turn_opens_on_av_bay_air_only() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.note_heard_source(HeardSource::AvBay, (wall, Some(1000)));
        assert!(cap.packet_ready(wall, Some(1030)));
        cap.committed(wall, Some(1030), 20);
        // The RRLS writes in the second gap (its frames are neither the AV
        // bay's nor ours).
        cap.note_air_rx((wall, Some(1120)));
        assert!(
            !cap.packet_ready(wall, Some(1160)),
            "the RRLS's write is not an AV-bay turn"
        );
        cap.note_air_rx((wall, Some(1240)));
        cap.note_heard_source(HeardSource::AvBay, (wall, Some(1240)));
        assert!(
            cap.packet_ready(wall, Some(1270)),
            "RF's next burst opens the turn"
        );
        // RF silent for 1 s while the RRLS keeps talking: free-run.
        cap.committed(wall, Some(1270), 20);
        for at in (1300..2300).step_by(50) {
            cap.note_air_rx((wall, Some(at)));
        }
        assert!(
            cap.packet_ready(wall, Some(2330)),
            "no AV-bay air for 1 s: the station free-runs"
        );
    }
}
