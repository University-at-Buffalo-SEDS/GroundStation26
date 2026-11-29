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
mod tests {
    use super::*;
    /// Air turn-taking (profile turn_period_ms): two ASYNC modems transmitting
    /// at once lose both packets, so the station writes in the gap after the
    /// AV bay's transmission, once per AV-bay turn, and free-runs when the AV
    /// bay is silent. ABORT is never held.
    #[test]
    fn station_writes_once_in_the_gap_after_av_bay_air() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        assert!(cap.turn_gated());
        // No AV-bay air heard yet: free-run at normal pacing (packet gap).
        assert!(cap.ready(wall, Some(1000)));
        cap.committed(wall, Some(1000), 40);
        assert!(
            !cap.packet_ready(wall, Some(1040)),
            "after the 30 ms burst the packet gap applies"
        );
        assert!(
            cap.ready(wall, Some(1100)),
            "no turn to wait for while RF is silent"
        );
        cap.committed(wall, Some(1500), 40);
        // AV-bay air last heard at 1650: held until 20 ms of quiet.
        cap.note_air_rx((wall, Some(1650)));
        assert!(
            !cap.ready(wall, Some(1660)),
            "the AV bay is still transmitting"
        );
        assert!(
            cap.ready(wall, Some(1670)),
            "its turn ended: the gap is ours"
        );
        cap.committed(wall, Some(1670), 40);
        assert!(!cap.ready(wall, Some(1800)), "one write per AV-bay turn");
        cap.note_air_rx((wall, Some(1850)));
        assert!(!cap.ready(wall, Some(1860)));
        assert!(cap.ready(wall, Some(1870)));
        cap.committed(wall, Some(1870), 40);
        assert!(!cap.ready(wall, Some(1950)));
        cap.set_turn_bypass(true);
        assert!(
            cap.ready(wall, Some(1950)),
            "ABORT is never held for a turn"
        );
        cap.set_turn_bypass(false);
        // AV bay silent for over 1 s: free-run again.
        assert!(!cap.ready(wall, Some(2800)));
        assert!(cap.ready(wall, Some(2860)));
        assert!(cap.hold_detail(wall, Some(2860)).contains("turn_open=true"));
    }
    #[test]
    fn a_turn_write_ends_before_the_av_bay_next_turn() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        assert!(cap.ready(wall, Some(1020)));
        cap.committed(wall, Some(1020), 20);
        assert!(
            cap.packet_ready(wall, Some(1045)),
            "the turn's write continues for 15% of the period"
        );
        assert!(
            !cap.packet_ready(wall, Some(1055)),
            "and no longer: the AV bay turns every 200 ms"
        );
        // Without a turn period the profile burst applies unchanged.
        let mut plain = Capacity::new(64000, 100, 16);
        plain.committed(wall, Some(1020), 20);
        assert!(plain.packet_ready(wall, Some(1100)));
        assert!(!plain.turn_gated());
    }
    #[test]
    fn ordinary_frames_do_not_join_an_out_of_turn_burst() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        // The AV bay is mid-turn: HEALTH (or ABORT) goes out of turn.
        cap.note_air_rx((wall, Some(1000)));
        assert!(!cap.packet_ready(wall, Some(1005)));
        cap.set_turn_bypass(true);
        assert!(cap.packet_ready(wall, Some(1005)));
        cap.committed(wall, Some(1005), 20);
        assert!(
            cap.packet_ready(wall, Some(1010)),
            "further bypassing frames may follow"
        );
        cap.set_turn_bypass(false);
        assert!(
            !cap.packet_ready(wall, Some(1010)),
            "ordinary frames wait for the gap"
        );
        // Out of turn it does not use the turn: in the gap after the AV
        // bay's air, ordinary frames still get it.
        cap.note_air_rx((wall, Some(1012)));
        assert!(
            cap.packet_ready(wall, Some(1100)),
            "the out-of-turn write left the turn unused"
        );
        // Started in the station's own gap, it is the turn's write: ordinary
        // frames join its burst (no extra air packet) and the turn is used.
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.set_turn_bypass(true);
        cap.committed(wall, Some(1025), 20);
        cap.set_turn_bypass(false);
        assert!(
            cap.packet_ready(wall, Some(1030)),
            "ordinary frames ride the in-turn HEALTH"
        );
        assert!(
            !cap.packet_ready(wall, Some(1100)),
            "one write per AV-bay turn"
        );
        // While the AV bay is silent the station free-runs at normal pacing.
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.set_turn_bypass(true);
        cap.committed(wall, Some(5000), 20);
        cap.set_turn_bypass(false);
        assert!(cap.packet_ready(wall, Some(5100)));
        cap.committed(wall, Some(5100), 20);
        assert!(
            cap.packet_ready(wall, Some(5200)),
            "normal pacing: ready after the packet gap"
        );
    }
    /// Bench check R2-confirm: the station sent 6.95 air packets/s against about
    /// 5 (one write per AV-bay turn). HEALTH, mesh control written alone in
    /// the station's own gap, went out of turn, so the turn's frames could not
    /// join it and left 13-16 ms later as a second air packet (HEALTH alone
    /// 1.99/s). Started in the station's own gap, the turn's frames join its
    /// burst, and the first that joins spends the turn; alone it leaves the
    /// gap to the turn's write as before. Mid-turn it stays out of turn.
    #[test]
    fn ordinary_frames_join_a_health_started_in_the_station_own_gap() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.set_turn_control_only(true);
        cap.committed(wall, Some(1005), 20);
        cap.set_turn_control_only(false);
        assert!(
            !cap.packet_ready(wall, Some(1010)),
            "ordinary frames do not join a mid-turn HEALTH"
        );
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        assert!(cap.ready(wall, Some(1040)), "the gap is the station's");
        cap.set_turn_control_only(true);
        cap.committed(wall, Some(1040), 20);
        cap.set_turn_control_only(false);
        assert!(
            cap.packet_ready(wall, Some(1045)),
            "ordinary frames ride the in-turn HEALTH"
        );
        assert!(
            cap.packet_ready(wall, Some(1150)),
            "alone, HEALTH does not spend the turn: a later frame still gets the gap"
        );
        // A frame that joins it: one air packet, and the turn is used.
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.set_turn_control_only(true);
        cap.committed(wall, Some(1040), 20);
        cap.set_turn_control_only(false);
        assert!(cap.packet_ready(wall, Some(1045)));
        cap.committed(wall, Some(1045), 40);
        assert!(
            !cap.packet_ready(wall, Some(1150)),
            "one write per AV-bay turn"
        );
    }
    /// A standby RRLS's own frames (observe refresh, discovery) wait for
    /// 20 ms of quiet air, at most 200 ms; ABORT and relayed frames never wait.
    #[test]
    fn a_standby_rrls_sends_its_own_frames_in_quiet_air_within_a_bound() {
        let wall = Instant::now();
        let standby = || {
            let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
            cap.enable_turn_gate();
            cap.set_turn_standby(true);
            cap
        };
        let ask = |cap: &mut Capacity, at: u64, own: bool| {
            cap.set_turn_sense(own, wall, Some(at));
            cap.packet_ready(wall, Some(at))
        };
        // Silent: at once.
        let mut cap = standby();
        assert!(ask(&mut cap, 1000, true), "no air heard: send");
        // Chatty (GS or RF bytes every 5 ms): held, then sent at the bound.
        let mut cap = standby();
        let mut sent = None;
        for at in (1000..1400).step_by(5) {
            cap.note_air_rx((wall, Some(at)));
            if ask(&mut cap, at, true) {
                sent = Some(at);
                break;
            }
        }
        assert_eq!(
            sent,
            Some(1200),
            "own frame waits at most 200 ms on busy air"
        );
        // Air stops: sent 20 ms after the last byte.
        let mut cap = standby();
        cap.note_air_rx((wall, Some(1000)));
        assert!(!ask(&mut cap, 1010, true));
        assert!(ask(&mut cap, 1020, true), "20 ms of quiet air");
        // ABORT and relayed frames never wait in standby.
        let mut cap = standby();
        cap.note_air_rx((wall, Some(1000)));
        cap.set_turn_bypass(true);
        assert!(ask(&mut cap, 1001, true), "ABORT is never held");
        cap.set_turn_bypass(false);
        assert!(
            ask(&mut cap, 1001, false),
            "relayed frames keep the RRLS pacing"
        );
        // Takeover: full turn rules, not the bounded wait.
        let mut cap = standby();
        cap.set_turn_standby(false);
        for at in (1000..1400).step_by(5) {
            cap.note_air_rx((wall, Some(at)));
            assert!(
                !ask(&mut cap, at, true),
                "in takeover the AV bay's gap is awaited at {at}"
            );
        }
    }
    /// One RF burst can reach the station as several modem packets with
    /// output gaps up to 28 ms (faithful fullnet, S6 = 10 ms): the shipped
    /// profile's quiet time is three serial breaks, so the station does not
    /// open its turn inside RF's.
    #[test]
    fn the_quiet_time_spans_the_modem_packet_gaps_inside_one_burst() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16)
            .with_turn_period(200)
            .with_turn_quiet_from_serial_break(10);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        assert!(
            !cap.packet_ready(wall, Some(1028)),
            "a 28 ms gap inside RF's burst"
        );
        assert!(cap.packet_ready(wall, Some(1030)));
        // Never under the 20 ms default, and bounded.
        let short = Capacity::new(64000, 100, 16)
            .with_turn_period(200)
            .with_turn_quiet_from_serial_break(2);
        let long = Capacity::new(64000, 100, 16)
            .with_turn_period(200)
            .with_turn_quiet_from_serial_break(500);
        assert_eq!(short.turn.as_ref().unwrap().quiet_ms, 20);
        assert_eq!(long.turn.as_ref().unwrap().quiet_ms, 100);
    }
    /// A turn carries the station's queued frames together: per-frame
    /// airtime debt from the first frame must not end the turn (the fullnet
    /// station sent one frame per turn and starved heartbeats and time sync).
    /// Free-running, normal pacing applies again.
    #[test]
    fn a_turn_carries_several_frames_despite_pacing_debt() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        assert!(cap.ready(wall, Some(1025)));
        cap.committed(wall, Some(1025), 200);
        assert!(cap.ready(wall, Some(1030)), "the turn's burst continues");
        cap.committed(wall, Some(1030), 100);
        assert!(
            !cap.ready(wall, Some(1060)),
            "after the burst: the next AV-bay turn"
        );
        // Silent AV bay: free-run with the pacing debt.
        let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
        cap.enable_turn_gate();
        assert!(cap.ready(wall, Some(5000)));
        cap.committed(wall, Some(5000), 200);
        assert!(!cap.ready(wall, Some(5005)), "free-running, pacing applies");
    }
    /// With a full ordinary backlog, an ABORT, then the Abort-confirm query
    /// and the heartbeat all leave in the station's next turn.
    #[test]
    fn abort_query_and_heartbeat_leave_within_one_turn() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16).with_turn_period(200);
        cap.enable_turn_gate();
        // Busy: ordinary frames have been filling every turn.
        cap.note_air_rx((wall, Some(800)));
        cap.committed(wall, Some(820), 300);
        // The AV bay's next turn ends at 1000; ABORT arrives mid-turn and goes
        // at once, out of turn.
        cap.note_air_rx((wall, Some(990)));
        cap.set_turn_bypass(true);
        assert!(cap.ready(wall, Some(995)), "ABORT is never held");
        cap.committed(wall, Some(995), 40);
        cap.set_turn_bypass(false);
        // The station's gap: the query and the heartbeat share one burst.
        cap.note_air_rx((wall, Some(1000)));
        let mut sent = Vec::new();
        for (at, bytes) in [(1020u64, 60usize), (1024, 30)] {
            let mut t = at.max(sent.last().copied().unwrap_or(0));
            while !cap.ready(wall, Some(t)) {
                t += 1;
                assert!(t < 1200, "frame of {bytes} B held past the turn");
            }
            cap.committed(wall, Some(t), bytes);
            sent.push(t);
        }
        // After the ABORT's own packet gap, both in the same burst, well
        // before the AV bay's next turn at 1200.
        assert!(
            sent[1] - sent[0] < 30 && sent[1] < 1100,
            "both inside one turn's burst: {sent:?}"
        );
    }
    /// While the primary relies on an RRLS relay, the RRLS forwards RF's
    /// burst in the station's gap; the station free-runs at normal pacing
    /// instead of writing into that gap. The gate returns with the direct path.
    #[test]
    fn a_relaying_primary_free_runs() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        assert!(
            !cap.packet_ready(wall, Some(1005)),
            "direct: the AV bay's turn"
        );
        cap.set_turn_relaying(true);
        assert!(cap.packet_ready(wall, Some(1005)), "relaying: free-run");
        cap.committed(wall, Some(1005), 40);
        assert!(!cap.ready(wall, Some(1010)), "with normal pacing");
        cap.set_turn_relaying(false);
        cap.note_air_rx((wall, Some(1300)));
        assert!(
            !cap.packet_ready(wall, Some(1305)),
            "direct path back: turns again"
        );
    }
    #[test]
    fn the_gate_re_engages_at_the_first_av_bay_air_after_a_silence() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 100, 16).with_turn_period(200);
        cap.enable_turn_gate();
        cap.note_air_rx((wall, Some(1000)));
        cap.committed(wall, Some(1030), 20);
        // Silent for over 1 s: free-run at normal pacing.
        for at in [2100, 2200, 2300] {
            assert!(cap.packet_ready(wall, Some(at)), "free-run at {at}");
            cap.committed(wall, Some(at), 20);
        }
        // The first AV-bay byte: wait for its gap again, one write per turn.
        cap.note_air_rx((wall, Some(2390)));
        assert!(
            !cap.packet_ready(wall, Some(2400)),
            "the AV bay is back: its turn first"
        );
        assert!(cap.packet_ready(wall, Some(2410)));
        cap.committed(wall, Some(2410), 20);
        assert!(
            !cap.packet_ready(wall, Some(2500)),
            "one write per AV-bay turn again"
        );
    }
    #[test]
    fn the_declared_turn_cadence_is_part_of_the_recovery_tuple() {
        use crate::rrls::budget_negotiation::Profile;
        let mut cap = Capacity::new(30_000, 100, 16).with_turn_period(200);
        cap.packet_burst_ms = 250;
        cap.packet_gap_ms = 15;
        let tuple = Profile {
            baud: 115_200,
            usable_bps: 30_000,
            rf_share: 100,
            overhead: 16,
            burst_ms: 250,
            gap_ms: 15,
            flags: Profile::TURN_CADENCE,
        };
        assert!(cap.recovery_profile_matches(tuple));
        assert!(!cap.recovery_profile_matches(Profile { flags: 0, ..tuple }));
        let plain = Capacity { turn: None, ..cap };
        assert!(plain.recovery_profile_matches(Profile { flags: 0, ..tuple }));
        assert!(!plain.recovery_profile_matches(tuple));
    }
    #[test]
    fn replayed_commands_wait_for_the_real_quiet_boundary_before_ordinary_service() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 35, 16);
        cap.committed_command_batch(wall, Some(35088), [55, 61], 116);
        assert!(cap.close_command_batch(wall, Some(35088), [11, 12]));
        cap.committed(wall, Some(35210), 47);
        cap.committed(wall, Some(35233), 59);
        cap.committed(wall, Some(35294), 150);
        cap.drained_virtual(35307021);
        assert!(
            cap.ready_for(wall, Some(35344), true),
            "the fresh interactive loan remains available"
        );
        assert!(
            !cap.ready_for_command(wall, Some(35344), 11, 55, true),
            "a replay must not glue retries to the current ordinary packet"
        );
        assert!(
            !cap.ready_for_command(wall, Some(35360), 11, 55, true),
            "funded airtime alone does not prove modem idle"
        );
        assert!(cap.ready_for_command(wall, Some(35363), 11, 55, true));
        assert!(
            cap.ready_for_command(wall, Some(35344), 13, 55, true),
            "new command admission is unchanged"
        );
        assert!(
            cap.ready_for_receipt(wall, Some(35344), 11, 63),
            "a returning owner receipt retains its independent permit"
        );
        cap.committed_command(wall, Some(35363), (11, 55), true, 55, true);
        cap.drained_virtual(35367775);
        assert!(
            !cap.ready_for_command(wall, Some(35390), 12, 61, true),
            "a second replay cannot extend that new physical packet either"
        );
    }

    #[test]
    fn single_command_tail_keeps_the_unused_legacy_loan_after_the_quiet_gap() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, Some(1000), 21);
        cap.drained_virtual(1_001_824);
        assert!(cap.ready_for_command(wall, Some(1002), 1, 55, true));
        cap.committed_command(wall, Some(1002), (1, 55), true, 55, true);
        cap.drained_virtual(1_006_775);
        assert!(cap.close_packet_batch_for_contract(wall, Some(1002), Some((1, false))));
        cap.allow_single_command_tail(1, 55);
        assert!(cap.ready_for_command(wall, Some(1008), 2, 55, true));
        assert!(!cap.ready_for_command(wall, Some(1036), 2, 55, true));
        assert!(
            cap.ready_for_command(wall, Some(1063), 2, 55, true),
            "an unused short window must retain the original post-gap loan"
        );
        let boundary = cap.last_forced_boundary;
        assert!(cap.committed_command(wall, Some(1008), (2, 55), true, 55, true));
        assert_eq!(cap.last_forced_boundary, boundary);
        assert!(!cap.ready_for_command(wall, Some(1014), 3, 55, true));
    }

    #[test]
    fn receipt_tail_preserves_debt_slot_and_command_identity() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 15, 16);
        cap.committed(wall, Some(1000), 62);
        cap.drained_virtual(1_005_400);
        assert!(cap.close_packet_batch_for_contract(wall, Some(1000), Some((10, true))));
        cap.allow_single_receipt_tail(10, 62);
        let debt = cap.next;
        assert!(cap.ready_for_receipt(wall, Some(1006), 11, 62));
        assert!(!cap.ready_for_command(wall, Some(1006), 11, 55, true));
        // Different owners may acknowledge the same logical packet. Joining
        // this one existing packet gives duplicates no additional close credit.
        assert!(cap.ready_for_receipt(wall, Some(1006), 10, 62));
        assert!(!cap.ready_for_receipt(wall, Some(1006), 11, 131));
        assert!(!cap.ready_for_receipt(wall, Some(1033), 11, 62));
        assert!(!cap.committed_receipt(wall, Some(1006), 11, 62, 0, false));
        assert!(cap.ready_for_receipt(wall, Some(1006), 11, 62));
        assert!(cap.committed_receipt(wall, Some(1006), 11, 62, 1, false));
        assert!(!cap.ready_for_receipt(wall, Some(1007), 12, 62));
        assert!(cap.next.unwrap().1.unwrap() >= debt.unwrap().1.unwrap());
    }

    #[test]
    fn paired_receipt_and_command_share_one_existing_permit_with_distinct_dedup_bits() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        assert!(cap.close_packet_batch_for_contract(wall, Some(0), Some((1, false))));
        assert_eq!(
            cap.close_control_batch(wall, Some(60), [(1, false), (1, true)]),
            (true, true)
        );
        assert_eq!(cap.last_forced_boundary.unwrap().1, Some(60));
        assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(60));
        assert_eq!(
            cap.close_control_batch(wall, Some(100), [(2, true), (3, true)]),
            (false, false)
        );
        assert_eq!(
            cap.close_control_batch(wall, Some(216), [(1, false), (1, true)]),
            (false, false)
        );
        assert_eq!(
            cap.close_control_batch(wall, Some(216), [(2, true), (3, true)]),
            (true, true)
        );
        assert_eq!(
            cap.close_control_batch(wall, Some(400), [(2, true), (3, true)]),
            (false, false)
        );
    }

    #[test]
    fn diagnostic_packet_deadline_snapshot_keeps_exact_admission_state() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        assert_eq!(cap.next_packet_virtual_ms(), None);
        cap.committed(wall, Some(30080), 55);
        cap.drained_virtual(30_084_775);
        assert!(cap.close_packet_batch_for_contract(wall, Some(30080), Some((1, false))));
        assert_eq!(cap.next_packet_virtual_ms(), Some(30140));
        assert_eq!(cap.next_packet_virtual_ms(), Some(30140));
        assert!(!cap.ready(wall, Some(30139)));
        assert!(cap.ready(wall, Some(30140)));
        let mut physical = Capacity::new(64_000, 35, 16);
        physical.committed(wall, None, 55);
        assert_eq!(physical.next_packet_virtual_ms(), None);
    }

    #[test]
    fn already_queued_command_pair_uses_one_fully_charged_loan_and_one_close() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 15, 16);
        cap.committed(wall, Some(30000), 21);
        cap.drained_virtual(30_001_823);
        assert!(cap.ready_for(wall, Some(30001), true));
        cap.committed_command_batch(wall, Some(30001), [55, 61], 116);
        cap.drained_virtual(30_011_893);
        assert!(cap.close_command_batch(wall, Some(30001), [1, 2]));
        assert_eq!(cap.next.unwrap().1, Some(30156));
        assert!(cap.early_frame_outstanding);
        assert!(!cap.ready_for(wall, Some(30061), true));
        assert!(!cap.ready(wall, Some(30155)));
        assert!(cap.ready(wall, Some(30156)));
        assert!(!cap.close_packet_batch_for_contract(wall, Some(30200), Some((1, false))));
        assert!(!cap.close_packet_batch_for_contract(wall, Some(30200), Some((2, false))));
        assert!(
            cap.close_packet_batch_for_contract(wall, Some(30200), Some((2, true))),
            "receipt has independent first-return protection"
        );
    }

    #[test]
    fn partial_command_batch_keeps_per_frame_air_charges_without_rebating_overhead() {
        let wall = Instant::now();
        for accepted in [1, 54, 55, 56, 115, 116] {
            let mut batch = Capacity::new(64_000, 15, 16);
            batch.committed_command_batch(wall, Some(0), [55, 61], accepted);
            let mut original = Capacity::new(64_000, 15, 16);
            original.committed(wall, Some(0), accepted.min(55));
            if accepted > 55 {
                original.committed(wall, Some(0), accepted - 55);
            }
            assert_eq!(
                batch.next.unwrap().1,
                original.next.unwrap().1,
                "accepted={accepted}"
            );
        }
    }
    #[test]
    fn three_command_prefixes_charge_each_frame_and_share_only_one_close() {
        let wall = Instant::now();
        for accepted in [1, 62, 63, 64, 117, 118, 119, 172, 173] {
            let mut batch = Capacity::new(64_000, 15, 16);
            batch.committed_command_batch(wall, Some(0), [63, 55, 55], accepted);
            let mut reference = Capacity::new(64_000, 15, 16);
            let mut remaining = accepted;
            for length in [63, 55, 55] {
                let prefix = remaining.min(length);
                if prefix > 0 {
                    reference.committed(wall, Some(0), prefix);
                }
                remaining -= prefix;
            }
            assert_eq!(
                batch.next.unwrap().1,
                reference.next.unwrap().1,
                "accepted={accepted}"
            );
        }
        let mut cap = Capacity::new(64_000, 15, 16);
        cap.committed(wall, Some(30_000), 21);
        cap.committed_command_batch(wall, Some(30_001), [63, 55, 55], 173);
        assert!(cap.early_frame_outstanding);
        assert!(cap.close_command_batch(wall, Some(30_001), [1, 2, 3]));
        for id in [1, 2, 3] {
            assert!(!cap.close_packet_batch_for_contract(wall, Some(30_200), Some((id, false))));
        }
        assert!(!cap.ready_for(wall, Some(30_060), true));
    }

    #[test]
    fn accumulated_uart_stop_preserves_quiet_after_captured_75_and_55_byte_close() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        let mut wire = super::super::virtual_uart::WireDrain::default();
        for bytes in [75, 55] {
            assert!(wire.ready(9080));
            assert!(cap.ready_for(wall, Some(9080), bytes == 55));
            wire.committed(9080, bytes, 115_200);
            cap.committed(wall, Some(9080), bytes);
            cap.drained_virtual(wire.stop_us());
        }
        assert!(cap.close_packet_batch_for_contract(wall, Some(9080), Some((1, false))));
        assert_eq!(wire.stop_us(), 9_091_286);
        assert!(
            !cap.ready(wall, Some(9140)),
            "48.714ms silence would merge the command with the next modem packet"
        );
        assert!(!cap.ready(wall, Some(9146)));
        assert!(cap.ready(wall, Some(9147)));
        assert!(9_147_000 - wire.stop_us() >= 55_000);
    }

    #[test]
    fn several_queued_uart_frames_anchor_the_final_stop_without_idle_credit() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 100, 16);
        let mut wire = super::super::virtual_uart::WireDrain::default();
        for bytes in [50, 50, 55] {
            assert!(wire.ready(9080), "bounded10ms lookahead remains available");
            wire.committed(9080, bytes, 115_200);
            cap.committed(wall, Some(9080), bytes);
            cap.drained_virtual(wire.stop_us());
        }
        assert!(wire.stop_us() > 9_093_000);
        cap.close_packet_batch(wall, Some(9080));
        assert!(!cap.ready(wall, Some(9148)));
        assert!(cap.ready(wall, Some(9149)));
        wire.committed(60_000, 55, 115_200);
        cap.committed(wall, Some(60_000), 55);
        cap.drained_virtual(wire.stop_us());
        cap.close_packet_batch(wall, Some(60_000));
        assert!(!cap.ready(wall, Some(60_059)));
        assert!(
            cap.ready(wall, Some(60_060)),
            "idle time carries no queued wire debt"
        );
    }

    #[test]
    fn accumulated_uart_quiet_is_rounded_up_and_never_rewinds_or_forgives_debt() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 1, 16);
        cap.committed(wall, Some(100), 55);
        let debt = cap.next;
        cap.drained_virtual(120_001);
        cap.drained_virtual(110_000);
        assert_eq!(cap.next_packet.unwrap().1, Some(176));
        assert_eq!(cap.next, debt);
        assert!(
            !cap.ready(wall, Some(176)),
            "quiet does not forgive airtime debt"
        );
        let mut physical = Capacity::new(64_000, 35, 16);
        physical.committed(wall, None, 55);
        let before = physical.next_packet;
        physical.drained_virtual(1_000_000);
        assert_eq!(
            physical.next_packet, before,
            "physical tcdrain remains authoritative"
        );
    }

    #[test]
    fn logical_command_and_receipt_each_promote_once_while_retries_keep_batching() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        cap.committed(wall, Some(30120), 55);
        cap.close_packet_batch_for_contract(wall, Some(30120), Some((11, false)));
        let first = cap.last_forced_boundary;
        for now in [30420, 30690] {
            cap.committed(wall, Some(now), 55);
            cap.close_packet_batch_for_contract(wall, Some(now), Some((11, false)));
            assert_eq!(
                cap.last_forced_boundary, first,
                "retry retains normal batching"
            );
        }
        cap.committed(wall, Some(30750), 62);
        cap.close_packet_batch_for_contract(wall, Some(30750), Some((12, false)));
        assert_eq!(cap.last_forced_boundary.unwrap().1, Some(30750));
        cap.committed(wall, Some(30800), 63);
        cap.close_packet_batch_for_contract(wall, Some(30800), Some((11, true)));
        assert_eq!(
            cap.last_forced_boundary.unwrap().1,
            Some(30800),
            "command promotion must not consume the same contract's first receipt promotion"
        );
        let receipt = cap.last_forced_boundary;
        for now in [31370, 31660] {
            cap.committed(wall, Some(now), 63);
            cap.close_packet_batch_for_contract(wall, Some(now), Some((11, true)));
            assert_eq!(
                cap.last_forced_boundary, receipt,
                "a regenerated receipt nonce does not buy another logical promotion"
            );
        }
        assert_eq!(cap.promotion_contract_count, 2);
    }

    #[test]
    fn four_contract_history_is_bounded_and_denied_attempts_do_not_claim_it() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        cap.close_packet_batch_for_contract(wall, Some(0), Some((0, false)));
        cap.close_packet_batch_for_contract(wall, Some(1), Some((1, false)));
        assert_eq!(cap.promotion_contract_count, 1);
        for id in 1..=4 {
            cap.close_packet_batch_for_contract(wall, Some(id * 155), Some((id, false)));
        }
        assert_eq!(cap.promotion_contract_count, 4);
        assert!(!cap.promotion_contracts.contains(&0));
        cap.close_packet_batch_for_contract(wall, Some(775), Some((0, true)));
        assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(775));
        assert_eq!(cap.promotion_contract_count, 4);
        assert!(
            std::mem::size_of::<Capacity>() <= 256,
            "promotion metadata is fixed host state, never a new frame queue"
        );
    }
    #[test]
    fn captured_return_receipt_gets_a_boundary_after_the_uplink_command() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        cap.committed(wall, Some(9290), 62);
        cap.close_packet_batch(wall, Some(9290));
        assert!(cap.ready(wall, Some(9360)));
        cap.committed(wall, Some(9360), 63);
        cap.close_packet_batch_with_receipt(wall, Some(9360), Some(1));
        assert!(
            !cap.ready(wall, Some(9410)),
            "captured ordinary9410/retry9440 must not extend the return receipt's packet"
        );
        assert!(!cap.ready(wall, Some(9420)));
        assert!(cap.ready(wall, Some(9421)));
        cap.committed(wall, Some(9421), 42);
        cap.close_packet_batch(wall, Some(9421));
        assert!(
            cap.ready(wall, Some(9442)),
            "the receipt updates the global cooldown, so later commands keep normal batching"
        );
    }

    #[test]
    fn receipt_overrides_are_bounded_and_preserve_ordinary_progress_and_airtime() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        let mut boundaries = Vec::new();
        let mut ordinary = 0;
        for now in 0..2000 {
            let receipt = now % 3 == 0;
            if !cap.ready_for(wall, Some(now), true) {
                continue;
            }
            cap.committed(wall, Some(now), 42);
            let before = cap.last_forced_boundary;
            if now % 5 == 0 {
                ordinary += 1;
            } else {
                cap.close_packet_batch_with_receipt(wall, Some(now), receipt.then_some(now));
            }
            if before != cap.last_forced_boundary {
                boundaries.push(now);
            }
        }
        assert!(
            ordinary >= 5,
            "ordinary frames must continue to make progress"
        );
        for start in &boundaries {
            assert!(
                boundaries
                    .iter()
                    .filter(|at| **at >= *start && **at < *start + 155)
                    .count()
                    <= 2,
                "at most a command and a receipt boundary per rolling155ms: {boundaries:?}"
            );
        }
        let mut low = Capacity::new(64_000, 1, 16);
        low.committed(wall, Some(0), 42);
        low.close_packet_batch_with_receipt(wall, Some(0), Some(1));
        assert!(!low.ready_for(wall, Some(569), true));
        assert!(low.ready_for(wall, Some(570), true));
        low.committed(wall, Some(570), 42);
        low.close_packet_batch_with_receipt(wall, Some(570), Some(2));
        assert!(!low.ready_for(wall, Some(1295), true));
        assert!(
            low.ready(wall, Some(1450)),
            "receipt closing cannot forgive an unpaid loan"
        );
    }

    #[test]
    fn receipt_cooldown_survives_virtual_wall_and_backward_clock_changes() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        cap.committed(wall, Some(0), 42);
        cap.close_packet_batch(wall, Some(0));
        cap.committed(wall + Duration::from_millis(62), Some(62), 42);
        cap.close_packet_batch_with_receipt(wall + Duration::from_millis(62), Some(62), Some(1));
        let receipt = cap.last_receipt_boundary;
        cap.close_packet_batch_with_receipt(wall + Duration::from_millis(120), None, Some(1));
        assert_eq!(cap.last_receipt_boundary, receipt);
        cap.close_packet_batch(wall + Duration::from_millis(220), None);
        cap.close_packet_batch_with_receipt(wall + Duration::from_millis(230), Some(230), Some(2));
        assert_eq!(cap.last_receipt_boundary.unwrap().1, Some(230));
        let receipt = cap.last_receipt_boundary;
        cap.close_packet_batch_with_receipt(wall + Duration::from_millis(240), Some(200), Some(3));
        assert_eq!(
            cap.last_receipt_boundary, receipt,
            "backward time cannot create new credit"
        );
    }
    #[test]
    fn critical_head_can_borrow_one_bounded_lead_but_must_repay_all_airtime() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 15, 16);
        cap.committed(wall, Some(8990), 204); //192-byteSDT +8RR +4UART =>184ms debt.
        assert!(!cap.ready_for(wall + Duration::from_millis(10), Some(9000), true));
        assert!(!cap.ready_for(wall + Duration::from_millis(28), Some(9018), true));
        assert!(
            cap.ready_for(wall + Duration::from_millis(29), Some(9019), true),
            "critical head may take155ms finite lead instead of waiting behind the184ms bulk debt"
        );
        assert!(!cap.ready_for(wall + Duration::from_millis(29), Some(9019), false));
        cap.committed(wall + Duration::from_millis(29), Some(9019), 42);
        cap.close_packet_batch(wall + Duration::from_millis(29), Some(9019));
        assert!(
            !cap.ready_for(wall + Duration::from_millis(80), Some(9070), true),
            "second early frame is refused until the entire loan is repaid"
        );
        assert!(!cap.ready_for(wall + Duration::from_millis(232), Some(9222), true));
        assert!(!cap.ready(wall + Duration::from_millis(232), None));
        assert!(cap.ready(wall + Duration::from_millis(233), None));
        assert!(
            cap.ready(wall, Some(9223)),
            "184+49ms airtime is paid, not overwritten by the early send"
        );
    }
    #[test]
    fn critical_loan_respects_low_share_wire_quiet_and_clock_changes() {
        let wall = Instant::now();
        let mut low = Capacity::new(64_000, 1, 16);
        low.committed(wall, Some(0), 42); //725ms debt, not an immediate critical credit.
        assert!(!low.ready_for(wall, Some(569), true));
        assert!(low.ready_for(wall, Some(570), true));
        low.committed(wall + Duration::from_millis(570), Some(570), 42);
        assert!(!low.ready_for(wall, Some(1295), true));
        assert!(low.ready(wall, Some(1450)));

        let mut quiet = Capacity::new(64_000, 15, 16);
        quiet.packet_burst_ms = 0;
        quiet.committed(wall, Some(0), 42);
        assert!(!quiet.ready_for(wall, Some(58), true));
        assert!(quiet.ready_for(wall, Some(59), true));
        quiet.drained(wall + Duration::from_millis(100));
        assert!(!quiet.ready_for(wall + Duration::from_millis(154), None, true));
        assert!(quiet.ready_for(wall + Duration::from_millis(155), None, true));

        let mut mixed = Capacity::new(64_000, 15, 16);
        mixed.committed(wall, None, 204);
        assert!(mixed.ready_for(wall + Duration::from_millis(29), Some(9000), true));
        mixed.committed(wall + Duration::from_millis(29), Some(9000), 42);
        assert!(!mixed.ready(wall + Duration::from_millis(232), None));
        assert!(mixed.ready(wall + Duration::from_millis(233), None));
        assert!(!mixed.ready(wall, Some(9203)));
        assert!(
            mixed.ready(wall, Some(9204)),
            "translate remaining155ms wall debt before adding49ms new airtime"
        );
    }

    #[test]
    fn interactive_completion_ends_only_this_batch_without_forgiving_airtime_debt() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 35, 16);
        for now in [0, 21, 42, 63] {
            assert!(cap.ready(wall, Some(now)));
            cap.committed(wall, Some(now), 42);
        }
        cap.close_packet_batch(wall, Some(63));
        assert!(
            !cap.ready(wall, Some(84)),
            "later bulk must leave the critical frame's stopbit +55ms quiet gap"
        );
        assert!(!cap.ready(wall, Some(121)));
        assert!(cap.ready(wall, Some(122)));
        cap.committed(wall, Some(122), 42);
        cap.close_packet_batch(wall, Some(122));
        assert!(
            cap.ready(wall, Some(143)),
            "ordinary traffic resumes unchanged100ms batches"
        );
        cap.committed(wall, Some(143), 42);
        cap.close_packet_batch(wall, Some(143));
        assert!(cap.ready(wall, Some(218)));
        cap.committed(wall, Some(218), 42);
        cap.close_packet_batch(wall, Some(218));
        assert!(
            !cap.ready(wall, Some(239)),
            "a new normal155ms cycle can promote its next critical completion"
        );
        assert!(cap.ready(wall, Some(277)));
        let mut low_share = Capacity::new(64_000, 1, 16);
        low_share.committed(wall, Some(0), 42);
        low_share.close_packet_batch(wall, Some(0));
        assert!(
            !low_share.ready(wall, Some(724)),
            "closing a batch cannot release existing airtime debt"
        );
        assert!(low_share.ready(wall, Some(725)));
    }
    #[test]
    fn bounded_batches_keep_small_frame_throughput_without_starving_packet_flush() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 15, 16);
        for now in [0, 49, 98] {
            assert!(cap.ready(wall, Some(now)));
            cap.committed(wall, Some(now), 42);
        }
        // The airtime deadline alone is 147ms. The batch must now leave enough
        // silence for the last frame to finish and the modem to flush.
        assert!(!cap.ready(wall, Some(147)));
        assert!(!cap.ready(wall, Some(156)));
        assert!(cap.ready(wall, Some(157)));
        cap.committed(wall, Some(157), 42);
        assert!(cap.ready(wall, Some(206)));
        cap.committed(wall, Some(206), 42);
        assert!(!cap.ready(wall + Duration::from_secs(60), Some(206)));
    }

    #[test]
    fn short_frames_leave_a_real_packet_boundary_after_uart_completion() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 15, 16);
        cap.packet_burst_ms = 0; // Exercise the boundary itself without batching.
        cap.committed(wall, Some(0), 42);
        // The old 49ms capacity-only interval never left 50ms of UART silence.
        assert!(!cap.ready(wall, Some(58)));
        assert!(cap.ready(wall, Some(59)));
        cap.drained(wall + Duration::from_millis(100));
        assert!(!cap.ready(wall + Duration::from_millis(154), None));
        assert!(cap.ready(wall + Duration::from_millis(155), None));
        // Host scheduling cannot move a virtual-time packet boundary.
        assert!(cap.ready(wall, Some(59)));
        cap.uart_baud = 9_600;
        cap.committed(wall, Some(1_000), 42);
        assert!(!cap.ready(wall, Some(1_098)));
        assert!(cap.ready(wall, Some(1_099)));
    }

    #[test]
    fn changing_air_share_cannot_shorten_the_serial_idle_boundary() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64_000, 40, 16);
        cap.packet_burst_ms = 0;
        cap.committed(wall, Some(0), 42);
        cap.apply_recovery_share(Some(15), wall, Some(10));
        cap.apply_recovery_share(Some(35), wall, Some(20));
        assert!(!cap.ready(wall, Some(58)));
        assert!(cap.ready(wall, Some(59)));
    }

    #[test]
    fn active_relay_budget_changes_preserve_existing_debt_and_healthy_defaults() {
        let wall = Instant::now();
        let mut physical = Capacity::new(64_000, 25, 16);
        physical.committed(wall, None, 196);
        physical.apply_recovery_share(Some(15), wall + Duration::from_millis(10), None);
        assert!(!physical.ready(wall + Duration::from_millis(169), None));
        assert!(physical.ready(wall + Duration::from_millis(170), None));
        let mut primary = Capacity::new(64_000, 25, 16);
        primary.committed(wall, Some(0), 196);
        primary.apply_recovery_share(Some(15), wall + Duration::from_millis(10), Some(10));
        assert_eq!(primary.share_percent, 15);
        assert!(!primary.ready(wall + Duration::from_secs(60), Some(169)));
        assert!(primary.ready(wall, Some(170)));
        primary.apply_recovery_share(Some(35), wall + Duration::from_millis(20), Some(20));
        assert!(
            !primary.ready(wall, Some(169)),
            "an increase cannot erase a pending reservation"
        );
        primary.committed(wall, Some(170), 196);
        assert!(!primary.ready(wall, Some(245)));
        assert!(primary.ready(wall, Some(246)));
        primary.apply_recovery_share(None, wall, Some(200));
        assert_eq!(primary.share_percent, 25);
        assert!(!primary.ready(wall, Some(264)));
        assert!(primary.ready(wall, Some(265)));
        primary.apply_recovery_share(Some(35), wall, Some(10_000));
        primary.committed(wall, Some(10_000), 196);
        assert!(
            !primary.ready(wall, Some(10_075)),
            "idle accrues no offload burst"
        );
    }

    #[test]
    fn valid_explicit_user_share_remains_authoritative() {
        let wall = Instant::now();
        let mut configured = Capacity::new(64_000, 19, 16);
        configured.fixed_share = true;
        for requested in [Some(15), Some(35), None] {
            configured.apply_recovery_share(requested, wall, Some(0));
            assert_eq!(configured.share_percent, 19);
        }
        let mut ordinary = Capacity::new(64_000, 40, 16);
        ordinary.apply_recovery_share(None, wall, Some(0));
        assert_eq!(
            ordinary.share_percent, 40,
            "non-recovery healthy behavior is unchanged"
        );
    }

    #[test]
    fn frozen_virtual_time_and_idle_never_earn_extra_uart_burst_credit() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 40, 16);
        assert!(cap.ready(wall, Some(0)));
        cap.committed(wall, Some(0), 196);
        assert!(!cap.ready(wall + Duration::from_secs(60), Some(66)));
        assert!(cap.ready(wall, Some(67)));
        cap.committed(wall, Some(10000), 196);
        assert!(!cap.ready(wall, Some(10000)));
        assert!(!cap.ready(wall, Some(10066)));
        assert!(cap.ready(wall, Some(10067)));
    }
    #[test]
    fn uart_only_floods_finite_modem_but_capacity_keeps_command_in_host_queue() {
        let wall = Instant::now();
        let mut cap = Capacity::new(64000, 40, 16);
        // Shared-air receiver consumes2.8KiB/s of this sender's stream after
        // contention/overhead. UART-only115200 admission outruns that capacity.
        fn simulate(mut cap: Option<&mut Capacity>, wall: Instant) -> (usize, u64) {
            let mut modem = std::collections::VecDeque::<(u64, bool)>::new();
            let mut bulk = 1000usize;
            let mut command_pending = false;
            let mut command_sent = false;
            let mut peak = 0;
            let mut received = None;
            let mut uart_ready = 0;
            let mut air_ready = 0;
            for now in 0..2000u64 {
                if now == 500 {
                    command_pending = true;
                }
                if modem.front().is_some() && now >= air_ready {
                    let (_, command) = modem.pop_front().unwrap();
                    air_ready = now + 70;
                    if command && received.is_none() {
                        received = Some(now);
                    }
                }
                let ready = cap.as_ref().is_none_or(|c| c.ready(wall, Some(now)));
                if now >= uart_ready && ready && (bulk > 0 || command_pending) {
                    let command = command_pending && !command_sent;
                    modem.push_back((now, command));
                    if command {
                        command_pending = false;
                        command_sent = true;
                    } else {
                        bulk -= 1;
                    }
                    uart_ready = now + 18;
                    if let Some(cap) = cap.as_mut() {
                        cap.committed(wall, Some(now), 196);
                    }
                    peak = peak.max(modem.len() * 196);
                }
            }
            (peak, received.unwrap_or(2000).saturating_sub(500))
        }
        let flood = simulate(None, wall);
        let bounded = simulate(Some(&mut cap), wall);
        assert!(
            flood.0 > 4096 && flood.1 > 500,
            "negative control must reproduce modem backlog: {flood:?}"
        );
        assert!(
            bounded.0 <= 392 && bounded.1 <= 200,
            "keep commands before offload: {bounded:?}"
        );
    }
}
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
mod completed_owner_invariants {
    use super::*;
    fn owner() -> (Capacity, Instant) {
        let wall = Instant::now();
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.committed(wall, Some(29_929), 374);
        cap.drained_virtual(29_962_000);
        cap.certify_completed_ordinary_owner(374, true);
        (cap, wall)
    }
    #[test]
    fn full_exact_ordinary_certification_is_required() {
        let wall = Instant::now();
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.certify_completed_ordinary_owner(0, true);
        assert!(!cap.completed_ordinary_owner);
        cap.committed(wall, Some(29_929), 374);
        cap.certify_completed_ordinary_owner(374, false);
        assert!(
            !cap.completed_ordinary_owner,
            "drain error cannot certify full accepted bytes"
        );
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.committed(wall, Some(29_929), 8);
        assert!(
            !cap.completed_ordinary_owner,
            "partial/error cannot certify itself"
        );
        cap.certify_completed_ordinary_owner(374, true);
        assert!(!cap.completed_ordinary_owner, "wrong owner byte count");
        let (mut cap, wall) = owner();
        assert!(cap.completed_ordinary_owner);
        cap.committed(wall, Some(30_020), 1);
        assert!(!cap.completed_ordinary_owner);
        cap.certify_completed_ordinary_owner(374, true);
        assert!(
            !cap.completed_ordinary_owner,
            "stale completion cannot revive owner"
        );
    }
    #[test]
    fn fresh_control_consumes_one_owner_and_preserves_every_air_byte() {
        let (mut cap, wall) = owner();
        let before = cap.next_air_virtual_ms();
        assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
        assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
        assert_eq!(
            cap.next_air_virtual_ms(),
            before,
            "readiness is not consumption"
        );
        cap.committed_command(wall, Some(30_020), (1, 55), true, 55, true);
        assert_eq!(cap.next_air_virtual_ms(), Some(30_698));
        assert!(cap.early_frame_outstanding);
        assert!(!cap.completed_ordinary_owner);
        assert!(!cap.ready_for_command(wall, Some(30_020), 2, 55, true));
        assert!(!cap.ready(wall, Some(30_697)));
        assert!(cap.ready(wall, Some(30_698)));
    }
    #[test]
    fn existing_155ms_and_noncanonical_paths_do_not_gain_a_permit() {
        let (cap, wall) = owner();
        assert!(!cap.ready_for(wall, Some(30_020), true));
        assert!(!cap.ready_for_existing_command(wall, Some(30_020), 1, 55, true));
        assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, false));
        assert!(!cap.ready_for_command(wall, Some(30_020), 1, 193, true));
        assert!(!cap.ready_for_command(wall, Some(30_020), 1, 0, true));
    }
    #[test]
    fn queued_pair_is_one_permit_with_separate_original_overheads() {
        let (mut cap, wall) = owner();
        assert!(cap.ready_for_command_batch(wall, Some(30_020), &[1, 2], 116));
        cap.committed_canonical_command_batch(wall, Some(30_020), [55, 61], [1, 2], 116);
        assert_eq!(cap.next_air_virtual_ms(), Some(30_827));
        assert!(cap.close_command_batch(wall, Some(30_020), [1, 2]));
        assert!(cap.replayed_command(1) && cap.replayed_command(2));
        assert!(!cap.ready_for_command_batch(wall, Some(30_021), &[3, 4], 116));
    }
    #[test]
    fn prior_unpaid_loan_cannot_become_an_ordinary_owner() {
        let (mut cap, wall) = owner();
        cap.committed(wall, Some(30_020), 35);
        cap.certify_completed_ordinary_owner(35, true);
        assert!(!cap.completed_ordinary_owner);
        assert!(!cap.ready_for_command(wall, Some(30_021), 2, 55, true));
    }
    #[test]
    fn recent_command_and_receipt_history_still_prevents_fresh_reclassification() {
        let (mut cap, wall) = owner();
        assert!(cap.close_packet_batch_for_contract(wall, Some(29_930), Some((1, false))));
        assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, true));
        assert!(!cap.ready_for_command_batch(wall, Some(30_020), &[2, 1], 116));
        assert!(cap.ready_for_receipt(wall, Some(30_020), 1, 63));
        cap.close_packet_batch_for_contract(wall, Some(29_930), Some((1, true)));
        assert!(!cap.completed_owner_control_ready(wall, Some(30_020), 1, 63, true, true));
    }
    #[test]
    fn same_ack_for_multiowner_receipt_tail_is_charged_and_duplicates_eventually_send() {
        let (mut cap, wall) = owner();
        assert!(cap.ready_for_receipt(wall, Some(30_020), 7, 63));
        cap.committed_receipt(wall, Some(30_020), 7, 63, 63, true);
        assert!(cap.close_packet_batch_for_contract(wall, Some(30_020), Some((7, true))));
        cap.allow_single_receipt_tail(7, 63);
        assert!(
            cap.ready_for_receipt(wall, Some(30_026), 7, 62),
            "another owner of same command"
        );
        assert!(cap.committed_receipt(wall, Some(30_026), 7, 62, 62, true));
        assert_eq!(cap.next_air_virtual_ms(), Some(30_841));
        assert!(!cap.ready_for_receipt(wall, Some(30_027), 7, 62));
        assert!(
            cap.ready_for_receipt(wall, Some(30_841), 7, 62),
            "late duplicate is paced, never dropped"
        );
    }
    #[test]
    fn positive_partial_spends_owner_zero_refusal_does_not_refund_or_reissue_it() {
        let (mut cap, wall) = owner();
        assert!(!cap.committed_command(wall, Some(30_020), (1, 55), true, 0, false));
        assert!(cap.ready_for_command(wall, Some(30_020), 1, 55, true));
        cap.committed_command(wall, Some(30_020), (1, 55), true, 1, false);
        assert!(!cap.ready_for_command(wall, Some(30_020), 2, 55, true));
        assert!(!cap.completed_ordinary_owner);
        assert_eq!(cap.next_air_virtual_ms(), Some(30_608));
    }
    #[test]
    fn share_domain_backwards_and_overflow_do_not_mint_owner_credit() {
        let (mut cap, wall) = owner();
        assert!(!cap.completed_owner_control_ready(wall, Some(29_928), 1, 55, true, false));
        cap.apply_recovery_share(None, wall, None);
        assert!(!cap.completed_ordinary_owner);
        assert!(!cap.ready_for_command(wall, Some(30_020), 1, 55, true));
        let (mut cap, wall) = owner();
        cap.apply_recovery_share(Some(10), wall, Some(30_020));
        assert!(!cap.completed_ordinary_owner);
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.committed(wall, Some(u64::MAX - 20), 374);
        cap.certify_completed_ordinary_owner(374, true);
        assert!(
            !cap.completed_ordinary_owner,
            "saturated deadline cannot certify full owner cost"
        );
        let mut cap = Capacity::new(32_000, 15, 16);
        cap.committed(wall, Some(0), usize::from(u16::MAX) + 1);
        cap.certify_completed_ordinary_owner(usize::from(u16::MAX) + 1, true);
        assert!(
            !cap.completed_ordinary_owner,
            "unrepresentable size stays on old path"
        );
    }
}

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
