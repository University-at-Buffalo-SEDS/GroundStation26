//! Capacity backpressure before UART offload, independent of modem MAC/turns.
//! Retain the next frame in its priority queue until one bounded airtime share
//! has drained. Bounded write batches also leave a serial packet boundary.
//! No AUX, GRANT, receive windows, accumulated idle credit or blocking sleep.
use std::time::{Duration, Instant};

#[path = "rfd_capacity/batches_and_pacing.rs"]
mod batches_and_pacing;
#[path = "rfd_capacity/turns_and_admission.rs"]
mod turns_and_admission;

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
    /// Whose numbered gap slots this link writes in while the turn grid is
    /// locked (slot_grid): the station's direct link, or a standby RRLS.
    /// None (relaying, takeover, another period, slots not enabled): the
    /// heard-gap rules.
    slot_owner: Option<super::slot_grid::SlotOwner>,
    /// The air this link's writes in its window of the current turn hold.
    slot_cursor: super::slot_grid::WindowCursor,
    /// The station heard no RRLS for RRLS_ABSENT_HOLD_MS and owes no Abort:
    /// its window may run on into the RRLS's slot (slot_grid::window).
    slot_alone: bool,
    /// The station owes an Abort it has not yet written this turn: until the
    /// Abort's latest start no other frame takes the window ahead of it.
    slot_abort_first: bool,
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
        if let Some(open) = self.slot_gate(wall, virtual_ms) {
            return open;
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
    /// Whether the slot rules decide for the frame being admitted: the grid
    /// is locked and this link writes in slots (a standby RRLS only for its
    /// own frames and mesh control; relayed data keeps its pacing). Then
    /// Some(open): this link's window is open now, a frame still fits in it,
    /// and no owed Abort comes first (slot_grid).
    pub(crate) fn slot_gate(&self, wall: Instant, virtual_ms: Option<u64>) -> Option<bool> {
        use super::slot_grid::SlotOwner;
        if !self.slot_rules_apply() {
            return None;
        }
        let (turn, phase, window) = self.slot_window(wall, virtual_ms)?;
        let abort_first = self.slot_abort_first
            && window.owner == SlotOwner::Station
            && phase <= super::slot_grid::turn_plan().plan.abort_latest_open_ms;
        Some(!abort_first && self.slot_cursor.fits(turn, phase, 1, window))
    }
    /// The slot rules govern this link's ordinary frames (see slot_gate).
    fn slot_rules_apply(&self) -> bool {
        use super::slot_grid::SlotOwner;
        match self.slot_owner {
            None => false,
            Some(SlotOwner::Station) => !self.standby && !self.relaying,
            Some(SlotOwner::Rrls) => self.standby && (self.sense || self.control_only),
        }
    }
    /// This link's window in the current turn (turn, ms into it, window), on
    /// the locked grid.
    pub(super) fn slot_window(
        &self,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<(u64, u64, super::slot_grid::Window)> {
        let owner = self.slot_owner?;
        let local = super::slot_grid::local_ms(wall, virtual_ms);
        let (turn, phase) = super::slot_grid::grid_now(local)?;
        Some((
            turn,
            phase,
            super::slot_grid::window(owner, turn, self.slot_alone),
        ))
    }
    /// An Abort-critical write may go now: this link's window is open and the
    /// Abort (station: the Abort pair; RRLS: its ABORT) still ends on air by
    /// the deadline that keeps the other ground node's air clear, behind
    /// whatever this link already wrote this turn.
    pub(crate) fn safety_slot_open(&self, wall: Instant, virtual_ms: Option<u64>) -> bool {
        self.safety_slot_open_for(None, wall, virtual_ms)
    }
    /// `safety_slot_open` for an Abort-critical write of `bytes` (UART
    /// framed). Link version 2 admits it by its actual size: it may go while
    /// its own bytes still end by the shared deadline (for a real 183 B pair
    /// until 139 ms, not only until the 248 B budget's 125 ms). Version 1,
    /// and a write whose size is not known (None), use the budget. A write
    /// too large to end by the shared deadline even from the window's
    /// opening is never held for ever (a manual ABORT always goes through):
    /// it is admitted by the budget, early in the window, and runs late as
    /// on version 1 (the writer logs it, `slot_write_impossible`).
    pub(crate) fn safety_slot_open_for(
        &self,
        bytes: Option<u64>,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        use super::slot_grid::{Window, abort_bytes, shared_deadline_ms, turn_plan};
        if self.slot_gate(wall, virtual_ms).is_none() {
            return false;
        }
        self.slot_window(wall, virtual_ms)
            .is_some_and(|(turn, phase, window)| {
                let safety = Window {
                    deadline_ms: shared_deadline_ms(window.owner),
                    ..window
                };
                let plan = turn_plan();
                let size = match bytes {
                    Some(bytes)
                        if plan.actual_size_admission
                            && bytes <= plan.largest_write(window.owner, true, false) =>
                    {
                        bytes
                    }
                    _ => abort_bytes(window.owner),
                };
                self.slot_cursor.fits(turn, phase, size, safety)
            })
    }
    /// Link version 2: a write of `bytes` (UART framed) that no window of
    /// this link can ever carry, even started at its opening into an idle
    /// modem: Some((owner, the most it can carry)). Such a write is refused
    /// and logged instead of running past its deadline (row A4). An
    /// Abort-critical write (`safety`) must end by the shared deadline; one
    /// that cannot is never refused but sent late (`safety_slot_open_for`).
    /// None under version 1 (its oversize exception) or outside the slot
    /// rules or off the locked grid.
    pub(crate) fn slot_write_impossible(
        &self,
        bytes: u64,
        safety: bool,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<(super::slot_grid::SlotOwner, u64)> {
        let plan = super::slot_grid::turn_plan();
        if !plan.actual_size_admission || !self.slot_rules_apply() {
            return None;
        }
        let (_, _, window) = self.slot_window(wall, virtual_ms)?;
        let owner = window.owner;
        let largest = plan.largest_write(owner, safety, self.slot_alone && !safety);
        (bytes > largest).then_some((owner, largest))
    }
    /// An Abort-carrying write larger than any window of this link may start
    /// now, late (link version 2; a manual ABORT always goes through): at
    /// the window's opening into an idle modem with no Abort owed, as
    /// version 1's oversize exception. True when the slot rules do not apply.
    pub(crate) fn late_abort_write_may_start(
        &self,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        use super::slot_grid::WRITE_LATENCY_MS;
        let Some(open) = self.slot_gate(wall, virtual_ms) else {
            return true;
        };
        let Some((turn, phase, window)) = self.slot_window(wall, virtual_ms) else {
            return true;
        };
        open && phase <= window.open_ms + WRITE_LATENCY_MS
            && self.slot_cursor.idle(turn)
            && !self.slot_abort_first
    }
    /// A write of `bytes` started now fits this link's window (true when the
    /// slot rules do not apply). Link version 1: a write larger than the
    /// whole window may start at the window's opening, into an idle modem
    /// and with no Abort owed: it runs past the deadline, as such writes did
    /// before the grid, rather than wait forever. Version 2 removes that
    /// exception: such a write never fits (the writer refuses it,
    /// `slot_write_impossible`).
    pub(crate) fn slot_write_fits(
        &self,
        bytes: u64,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        use super::slot_grid::{WRITE_LATENCY_MS, window_capacity};
        let Some(open) = self.slot_gate(wall, virtual_ms) else {
            return true;
        };
        let Some((turn, phase, window)) = self.slot_window(wall, virtual_ms) else {
            return true;
        };
        if !open {
            return false;
        }
        if self.slot_cursor.fits(turn, phase, bytes, window) {
            return true;
        }
        !super::slot_grid::turn_plan().actual_size_admission
            && bytes > window_capacity(window)
            && phase <= window.open_ms + WRITE_LATENCY_MS
            && self.slot_cursor.idle(turn)
            && !self.slot_abort_first
    }
    /// Whether a write of `total` bytes whose own frames are `base` bytes
    /// (the rest: FEC repairs behind them, radio_fec) may go now: the slot
    /// rules apply to the station's link, no Abort is owed ahead of it, the
    /// whole write ends on air by the window's deadline (no oversize
    /// exception), and the repairs do not close the station's safety slot:
    /// if the Abort pair still fitted behind the frames alone, it still fits
    /// behind frames and repairs.
    pub(crate) fn repair_fits(
        &self,
        base: u64,
        total: u64,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        use super::slot_grid::{SlotOwner, Window, abort_bytes, shared_deadline_ms};
        if self.slot_owner != Some(SlotOwner::Station)
            || !self.slot_rules_apply()
            || self.slot_abort_first
            || self.bypass
        {
            return false;
        }
        let Some((turn, phase, window)) = self.slot_window(wall, virtual_ms) else {
            return false;
        };
        if phase < window.open_ms || !self.slot_cursor.fits(turn, phase, total, window) {
            return false;
        }
        let shared = shared_deadline_ms(window.owner);
        let safety = Window {
            deadline_ms: shared,
            ..window
        };
        let abort_fits_behind = |bytes: u64| {
            let mut cursor = self.slot_cursor;
            if bytes > 0 {
                cursor.note(turn, phase * 1000, bytes, shared);
            }
            cursor.fits(turn, phase, abort_bytes(window.owner), safety)
        };
        !abort_fits_behind(base) || abort_fits_behind(total)
    }
    /// The turn whose window is at its end now: the station's slot rules
    /// apply, no Abort is owed ahead, and a write of `bytes` checked now is
    /// within `lead_ms` of the latest check at which it still ends by the
    /// window's deadline. The writer closes overdue FEC blocks then.
    pub(crate) fn window_end_turn(
        &self,
        bytes: u64,
        lead_ms: u64,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> Option<u64> {
        use super::slot_grid::{SlotOwner, write_span_us};
        if self.slot_owner != Some(SlotOwner::Station)
            || !self.slot_rules_apply()
            || self.slot_abort_first
        {
            return None;
        }
        let (turn, phase, window) = self.slot_window(wall, virtual_ms)?;
        let latest_check_ms = (window.deadline_ms * 1000).checked_sub(write_span_us(bytes))? / 1000;
        (phase >= window.open_ms && phase + lead_ms >= latest_check_ms && phase <= latest_check_ms)
            .then_some(turn)
    }
    /// Records a write of `bytes` at `wall` in this link's window (any write
    /// on the locked grid: the Abort too).
    pub(super) fn note_slot_write(&mut self, wall: Instant, virtual_ms: Option<u64>, bytes: u64) {
        if let Some((turn, phase, window)) = self.slot_window(wall, virtual_ms)
            && phase >= window.open_ms
        {
            self.slot_cursor.note(
                turn,
                phase * 1000,
                bytes,
                super::slot_grid::shared_deadline_ms(window.owner),
            );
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
