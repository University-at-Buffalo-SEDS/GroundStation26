//! Re-send a retained operator Abort while a board has not read it back.
//!
//! Before PILOT opens: ABORT is an unordered reliable SDK packet with a 4.8 s delivery window
//! (400 ms x 12, crate::reliable_delivery_span). If the radio cannot carry it for that long, the SDK retires
//! it silently. RF's own modem check, for one, holds the radio for up to 16 s
//! with the modem in command mode, and nothing on the air reaches RF then. FC
//! and PB used to latch such an Abort only when a later recovery query reached
//! them. Now, while the operator Abort is retained and a present AV-bay board
//! this mode tracks does not yet read Aborted, the station sends the ABORT
//! again when the last one ran out of retries before that board acknowledged
//! it (one at a time; a fresh packet ID, the original wire and stamp). An
//! ABORT the AV bay acknowledged is never re-sent because its readback is
//! late: every copy re-latches the umbilical boards and costs radio air. It stops when every such board reads Aborted,
//! when the station leaves Aborted (Clear or Reset all), when a recovery is
//! prepared or running, or on a newer operator Abort (which re-arms it).
//! Re-sending an Abort only ever moves a board toward the safe state.
//!
//! The SDK sends ABORT only along fresh discovery routes (30 s TTL), and only
//! discovery frames refresh a route. After a radio outage longer than that,
//! the radio route is gone until the AV bay is rediscovered, even while its
//! telemetry is arriving again. An Abort sent in that window goes to the
//! umbilical side only (or nowhere), never owes an AV-bay board, and so was
//! never re-sent (rrls_takeover, Abort 0.4 s after hand-back). Now every send
//! is checked: unless a pending copy names an AV-bay board within 500 ms, the
//! station asks for topology and sends it again (at most once a second) while
//! an AV-bay route exists, until one does. This holds while the AV bay is
//! unheard too.
//!
//! Every operator press also gets at most one further send per board that
//! never got it (`once_per_board`), tracked by delivery: a board that left
//! one of this press's own pending ABORTs (its owners read right after the
//! transmit, before any acknowledgement), or reads Aborted, is done. The
//! ground boards (AB, VB, GW, DAQ) get it in every state, every board once
//! PILOT is open. PB takes an Abort only from FLIGHT_STATE, so its copy is
//! the Aborted FLIGHT_STATE, counted only when actually sent. A board heard
//! again after being away gets one readback round first; an operator ABORT
//! its side held while it was away and wrote on the return (radio_io
//! away_drops reports it) is its copy. A send whose retries ran out before
//! the board acknowledged goes once more, never again. A board no ABORT is
//! addressed to for 30 s of continuous known presence, or every send to
//! which went nowhere, is given up; time away, a busy presence read and an
//! RRLS (no local presence) never count, and a board heard again after
//! being away starts fresh. The station's own "Launch only partly
//! delivered" Abort is tagged automatic (`mark_automatic`, Rylan msg472):
//! repeated as a press before PILOT, nothing after it.
//!
//! Once PILOT is open (crate::abort_after_pilot) nothing above repeats: an
//! earlier press stops its repeats and keeps only that one further send per
//! board, the Aborted FLIGHT_STATE follows only such a send (or is PB's
//! copy), and nothing is written straight onto the radio. Rylan: "manual
//! abort should always get sent to all boards in any state", "a manual
//! abort should always go through, auto abort should not trigger after
//! launch".
use crate::manual_abort_intent::WirePolicy;
use sedsnet::router::Router;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

/// AV-bay boards (BOARDS mask) whose copy of this station's own Aborted
/// FLIGHT_STATE ran out of retries before they acknowledged it. Exhausting
/// once never ends its delivery: the re-send below sends the station's own
/// Aborted value again until each such board acknowledges it or reads
/// Aborted, the station leaves Aborted (Reset), or a newer own write
/// supersedes it. PB takes an Abort only from FLIGHT_STATE.
static FLIGHT_STATE_UNACKED: AtomicU8 = AtomicU8::new(0);

/// The station's radio writer, bypassing routing (set by main where the
/// rocket_comms side is created; tests set their own).
type RadioInjector = Box<dyn Fn(Vec<u8>) -> bool + Send + Sync>;
static RADIO_INJECTOR: Mutex<Option<RadioInjector>> = Mutex::new(None);
pub(crate) fn set_radio_injector(injector: Option<RadioInjector>) {
    *RADIO_INJECTOR.lock().unwrap() = injector;
}
/// How often an Abort with an AV-bay board lacking a route is written
/// straight onto the radio, and topology asked for.
const UNROUTED_INJECT_MS: u64 = 1_000;

/// Write the operator ABORT, then the station's own Aborted FLIGHT_STATE (same
/// packet), straight onto the radio side, bypassing routing: with no route to
/// a board the SDK puts the ABORT on no radio frame (R3-C: 5.6 s). RF relays
/// it by its own routes (FC over CAN) and applies the FLIGHT_STATE. Returns
/// whether anything was written.
pub(crate) fn inject_abort_on_radio(router: &Router, wire: WirePolicy) -> bool {
    let guard = RADIO_INJECTOR.lock().unwrap();
    let Some(inject) = guard.as_ref() else {
        return false;
    };
    let mut wrote = false;
    if let Ok(packet) = crate::telemetry_task::manual_abort_packet(router, wire) {
        wrote |= inject(sedsnet::wire_format::pack_packet(&packet).to_vec());
    }
    if let Some(own) = router
        .own_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .filter(|own| own.payload() == [crate::types::NetworkFlightState::Aborted as u8])
    {
        wrote |= inject(sedsnet::wire_format::pack_packet(&own).to_vec());
    }
    wrote
}

fn board_mask(router: &Router, owners: &[u64]) -> u8 {
    owners.iter().fold(0u8, |mask, owner| {
        crate::board_recovery::coordinator::pending_destination_board(router, *owner)
            .and_then(|board| crate::board_abort::BOARDS.iter().position(|b| *b == board))
            .map_or(mask, |i| mask | (1 << i))
    })
}

/// Ordered FLIGHT_STATE writes that ran out of retries (packet ID, owners
/// still pending), from the router worker. Records the AV-bay boards that
/// never acknowledged this station's own Aborted value.
pub(crate) fn note_flight_state_exhausted(router: &Router, gone: &[(u64, Vec<u64>)]) {
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let Some(own) = router.own_network_variable(ty) else {
        return;
    };
    if own.payload() != [crate::types::NetworkFlightState::Aborted as u8] {
        return;
    }
    let boards = gone
        .iter()
        .filter(|(id, _)| *id == own.packet_id())
        .fold(0u8, |mask, (_, owners)| mask | board_mask(router, owners))
        & AV_BAY_MASK;
    if boards != 0 {
        FLIGHT_STATE_UNACKED.fetch_or(boards, Ordering::AcqRel);
        log::warn!(
            "Aborted FLIGHT_STATE ran out of retries before {} acknowledged it; it will be sent again",
            board_names(boards)
        );
    }
}

/// An older own FLIGHT_STATE write still pending in the ordered stream holds
/// the station's Aborted write behind it on every side: after landing at 50 %
/// radio loss an unacknowledged write held the Aborted one from GB and the DAQ
/// (on wired links) for 7 s, until it ran out of retries. The Aborted value
/// supersedes every earlier one (boards order writes by stamp and drop older
/// ones), so the older writes are completed.
fn retire_superseded_flight_state(router: &Router, aborted: u64) {
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    for row in router.export_reliable_pending_stats() {
        if row.data_type == ty
            && row.packet_id != aborted
            && router.complete_reliable(row.packet_id).is_ok()
        {
            log::info!(
                "older FLIGHT_STATE write {} completed: the Aborted write supersedes it",
                row.packet_id
            );
        }
    }
}

fn board_names(mask: u8) -> String {
    crate::board_abort::BOARDS
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, board)| board.sender_id())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub(crate) fn flight_state_unacked_for_test() -> u8 {
    FLIGHT_STATE_UNACKED.load(Ordering::Acquire)
}

/// The station's own FLIGHT_STATE write, when it is Aborted.
pub(crate) fn own_aborted_flight_state(router: &Router) -> Option<u64> {
    router
        .own_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .filter(|own| own.payload() == [crate::types::NetworkFlightState::Aborted as u8])
        .map(|own| own.packet_id())
}

/// RF, FC and PB in `board_abort::BOARDS` order.
const AV_BAY_MASK: u8 = 0b111;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Armed {
    epoch: u64,
    wire: WirePolicy,
    /// Recovery activity seen when armed; any other activity stops re-sending.
    recovery: Option<String>,
    last_sent_ms: Option<u64>,
    resends: u32,
    /// Resumed after a bounced recovery: take the next observed recovery
    /// identity as the baseline instead of treating it as a new recovery.
    adopt_recovery: bool,
    /// The ABORT in flight as last seen: (AV-bay boards it still owed, its
    /// retries). Only an ABORT that ran out of retries with an owed AV-bay
    /// board still pending is sent again.
    in_flight: Option<(u8, u32)>,
    /// No ABORT is known to have been routed toward the AV bay: no pending
    /// ABORT has named an AV-bay board since the last send.
    unrouted: bool,
    /// The last send is being checked: since when (None until the first pass
    /// after it). It counts as routed once a pending ABORT names an AV-bay
    /// board or an AV-bay side transmitted an ABORT since `mark`.
    verify: Option<Option<u64>>,
    mark: SendMark,
    /// An unrouted Abort was re-sent: once it reaches the AV bay, send the
    /// Aborted FLIGHT_STATE again too (PB takes an Abort only from it).
    flight_state_owed: bool,
    last_topology_request_ms: Option<u64>,
    unrouted_reported: bool,
    /// AV-bay boards (BOARDS mask) without a route of their own when the
    /// Abort was sent (an umbilical route to FC says nothing about RF or PB).
    /// Each is sent the ABORT and the Aborted FLIGHT_STATE again once it is
    /// routed. Owners cannot show it: the SDK tracks at most four ABORT owners
    /// (the umbilical boards fill them) and PB is behind RF's segment.
    unaddressed: u8,
    /// When the station's own Aborted FLIGHT_STATE was last sent (the first
    /// pass after the Abort, then each re-send).
    flight_state_sent_ms: Option<u64>,
    /// When the ABORT (and the Aborted FLIGHT_STATE) were last written
    /// straight onto the radio for a board without a route.
    injected_ms: Option<u64>,
    /// Pressed while PILOT is open, or pressed before and still owed when
    /// PILOT opened (crate::abort_after_pilot): no repeats, only the one
    /// further delivery per board of `once_per_board`. No raw radio copy,
    /// no sticky or gap copies.
    post_pilot: bool,
    /// The packet ids of this press's own ABORTs (the press and every send
    /// of this re-send); other ABORTs (automatic ones) are never read as an
    /// acknowledgement of it.
    own_ids: std::collections::VecDeque<u64>,
    /// This press's own ABORTs still pending, as last seen: (packet id,
    /// owners still pending as a BOARDS mask, retries).
    own_rows: Vec<(u64, u8, u32)>,
    /// Boards known to have the ABORT: they left one of this press's own
    /// pending ABORTs while it was still pending, or it completed before
    /// running out of retries.
    acked: u8,
    /// Boards that had their one further delivery.
    extra_sent: u8,
    /// Boards seen away (in scope, not heard) since the press.
    away: u8,
    /// When the press was first seen by `step`.
    armed_ms: Option<u64>,
    /// The further send to these boards is being checked (since when): it
    /// counts for a board once one of this press's own pending ABORTs names
    /// it, it acknowledged one of them, or it reads Aborted. A board the
    /// send was not addressed to (SEDSnet froze its owners without it) is
    /// still owed its copy.
    extra_verify: Option<(u8, u64)>,
    /// Per board (BOARDS order): further sends that went nowhere toward it
    /// (its copy owed again); capped at `NOWHERE_MAX`.
    nowhere: [u8; 7],
    /// Per board: since when it is present and owed its copy but no ABORT
    /// would be addressed to it; given up after `UNADDRESSABLE_GIVE_UP_MS`.
    unaddressable_since: [Option<u64>; 7],
    /// Per board: when it was heard again after being away (None while
    /// away or never away).
    returned_ms: [Option<u64>; 7],
    /// Boards whose copy was given up (never addressable while present, or
    /// every send went nowhere toward them); cleared when the board is heard
    /// again after being away.
    given_up: u8,
    /// Per own ABORT (packet id): the boards its row named when first read.
    named_at_send: Vec<(u64, u8)>,
    /// Boards still named by one of this press's own ABORTs when it ran out
    /// of retries (SEDSnet gave up on them).
    ran_out: u8,
    /// Boards whose one further delivery was sent again: the send named
    /// them, SEDSnet's retries ran out, and they were heard again after
    /// being away. Never more than once.
    redelivered: u8,
    /// When PB's Aborted FLIGHT_STATE copy was last refused (retried at
    /// most once a second).
    pb_refused_ms: Option<u64>,
    /// When PB's copy was first refused (cleared by a send).
    pb_refused_since: Option<u64>,
    /// A station-generated Stop (the Launch only partly delivered), not an
    /// operator press: repeated as one before PILOT, dropped when PILOT
    /// opens (no further copy, no FLIGHT_STATE exemption).
    automatic: bool,
}

/// What became of PB's Aborted FLIGHT_STATE copy.
#[derive(Debug, PartialEq, Eq)]
enum PbSend {
    Sent,
    /// A FLIGHT_STATE row is pending (queued after this pass looked): tried
    /// again, at most once a second, once it clears.
    Retry,
    /// The send was refused: tried again at most once a second, for at most
    /// `PB_REFUSED_GIVE_UP_MS`.
    Refused(String),
    /// No Aborted value of the station's to send.
    Nothing,
}

/// PB's Aborted FLIGHT_STATE copy refused this long since the first refusal
/// is given up: the same bound as a board no ABORT is addressed to. About
/// 30 tries at once a second outlast a briefly busy SDK core or a full
/// queue; a refusal that lasts this long is not transient, and the press
/// must end.
const PB_REFUSED_GIVE_UP_MS: u64 = 30_000;

#[cfg(test)]
thread_local! {
    /// Tests: refuse PB's FLIGHT_STATE send as the SDK would.
    pub(crate) static PB_REFUSE_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// `result` of `resend_operator_aborted_flight_state`: its Ok(false) also
/// means a FLIGHT_STATE row is pending, read again here.
fn pb_send_outcome(router: &Router, result: anyhow::Result<bool>) -> PbSend {
    match result {
        Ok(true) => PbSend::Sent,
        Ok(false) => {
            let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
            if router
                .export_reliable_pending_stats()
                .iter()
                .any(|row| row.data_type == ty)
            {
                PbSend::Retry
            } else {
                PbSend::Nothing
            }
        }
        Err(error) => PbSend::Refused(error.to_string()),
    }
}

/// AB, VB, GW and DAQ in `board_abort::BOARDS` order.
const GROUND_MASK: u8 = 0b111_1000;
/// Every board in `board_abort::BOARDS`.
const ALL_BOARDS_MASK: u8 = AV_BAY_MASK | GROUND_MASK;

#[derive(Default)]
pub(crate) struct AbortResend {
    armed: Mutex<Option<Armed>>,
    /// Held while a recovery is being prepared; restored if it resets nothing.
    suspended: Mutex<Option<Armed>>,
    /// The current Launch attempt's PILOT evidence.
    pub(crate) pilot: crate::abort_after_pilot::PilotWatch,
    /// The Aborted FLIGHT_STATE write of the last operator press: PB's only
    /// path to that Abort, never completed when PILOT opens.
    kept_flight_state: Mutex<Option<u64>>,
    /// Operator ABORTs a side held while its peer was away and wrote on the
    /// peer's return (radio_io away_drops): (side id, packet ids).
    held_written: Mutex<Vec<(usize, Vec<u64>)>>,
}

/// What the caller observed this pass.
pub(crate) struct Observation {
    pub now_ms: u64,
    pub epoch: u64,
    pub station_aborted: bool,
    pub recovery: Option<String>,
    /// AV-bay boards (BOARDS mask) present, in scope and not reading Aborted.
    pub owed: u8,
    /// In-scope boards (BOARDS mask) not heard recently and not reading Aborted.
    pub unheard: u8,
    /// PILOT is open (crate::abort_after_pilot): nothing is repeated.
    pub pilot_due: bool,
    /// Presence was read this pass. False on an RRLS (no local board
    /// presence) or a busy status table: then every board reads present,
    /// and nothing is concluded from presence (no return, no give-up).
    pub presence_known: bool,
}

/// A present AV-bay board still not reading Aborted this long after the last
/// Aborted FLIGHT_STATE was sent is sent it again: one whole delivery span
/// (a segment proxy's own retries behind its receipt) plus an AV-bay readback
/// round (abort_confirm asks every 2 s for 20 s after the Abort).
fn readback_resend_ms() -> u64 {
    crate::reliable_delivery_span().as_millis() as u64 + 2_000
}

/// How often a held Abort asks for topology while the AV bay has no route.
const TOPOLOGY_REQUEST_MS: u64 = 2_000;
/// A send whose pending ABORT names no AV-bay board within this long went
/// only to the umbilical (or nowhere). Radio delivery takes longer than one
/// 100 ms pass, so a routed copy is seen pending at least once.
const ROUTE_VERIFY_MS: u64 = 500;
/// This press's own ABORT packet ids kept for matching pending rows: sends
/// are at least 1 s apart and a row lives at most SEDSnet's 4.8 s span.
const OWN_IDS_MAX: usize = 8;
/// Further sends per board that may go nowhere toward it before its copy
/// is given up.
const NOWHERE_MAX: u8 = 2;
/// A present board owed its copy that no ABORT would be addressed to for
/// this long (a discovery route's lifetime) is given up.
const UNADDRESSABLE_GIVE_UP_MS: u64 = 30_000;
/// A board heard again after being away is given one readback round (the
/// umbilical readback asks again within 3 s) to read back Aborted (an ABORT held for it on its side is written on its
/// return) before its one copy is sent.
const RETURN_SETTLE_MS: u64 = 3_000;
/// PB in `board_abort::BOARDS` order: it takes an Abort only from the
/// Aborted FLIGHT_STATE, so its one copy is that, not an ABORT.
const PB_MASK: u8 = 0b100;
/// Least interval between sends of an Abort the AV bay has not been routed.
const UNROUTED_RESEND_MS: u64 = 1_000;

/// Sides with a fresh discovery route whose direct announcer is an AV-bay
/// board. Only the announcer counts: a side's topology also carries boards
/// reflected back from elsewhere (the umbilical lists the AV bay).
fn av_bay_sides(router: &Router) -> Vec<String> {
    let ttl = sedsnet::discovery::DISCOVERY_ROUTE_TTL_MS;
    let av_bay = |sender: &str| {
        crate::board_abort::BOARDS[..3]
            .iter()
            .any(|board| board.sender_id() == sender)
    };
    router
        .export_topology()
        .routes
        .into_iter()
        .filter(|route| {
            route.age_ms <= ttl
                && route
                    .announcers
                    .iter()
                    .any(|peer| peer.age_ms <= ttl && av_bay(&peer.sender_id))
        })
        .map(|route| route.side_name)
        .collect()
}

/// Whether the router has a fresh discovery route to the AV bay. Without one
/// the SDK cannot put an ABORT on the radio. A hint only: whether a send went
/// toward the AV bay is read back from the SDK (see `SendMark`).
pub(crate) fn av_bay_abort_route(router: &Router) -> bool {
    !av_bay_sides(router).is_empty()
}

/// ABORT transmissions per side before a send, and whether the AV bay had a
/// route then.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SendMark {
    av_bay_routed: bool,
    abort_tx: Vec<(String, u64)>,
    /// AV-bay boards (BOARDS mask) with a route of their own then.
    routed_boards: u8,
}

fn abort_tx_by_side(router: &Router) -> Vec<(String, u64)> {
    let abort = crate::telemetry_schema::data_type("ABORT");
    router
        .export_runtime_stats()
        .sides
        .into_iter()
        .map(|side| {
            let sent = side
                .data_types
                .iter()
                .filter(|ty| ty.data_type == abort)
                .map(|ty| ty.tx_packets.saturating_add(ty.tx_retries))
                .sum();
            (side.side_name, sent)
        })
        .collect()
}

impl SendMark {
    pub(crate) fn av_bay_routed(&self) -> bool {
        self.av_bay_routed
    }
}

/// Taken just before an operator Abort is sent.
pub(crate) fn send_mark(router: &Router) -> SendMark {
    SendMark {
        av_bay_routed: av_bay_abort_route(router),
        abort_tx: abort_tx_by_side(router),
        routed_boards: routed_av_bay_boards(router),
    }
}

#[cfg(test)]
pub(crate) fn send_mark_routed_for_test() -> SendMark {
    SendMark {
        av_bay_routed: true,
        routed_boards: AV_BAY_MASK,
        ..SendMark::default()
    }
}

/// AV-bay boards (BOARDS mask) the router has a fresh discovery route to,
/// judged per board: the board announces itself on a side, or a fresh
/// AV-bay announcer lists it behind it. FC reachable over the umbilical does
/// not make RF or PB reachable (fullnet C-fix3: an Abort at hand-back went
/// to FC only, and RF and PB never got its Aborted FLIGHT_STATE).
pub(crate) fn routed_av_bay_boards(router: &Router) -> u8 {
    let ttl = sedsnet::discovery::DISCOVERY_ROUTE_TTL_MS;
    let index = |sender: &str| {
        crate::board_abort::BOARDS[..3]
            .iter()
            .position(|board| board.sender_id() == sender)
    };
    router
        .export_topology()
        .routes
        .iter()
        .filter(|route| route.age_ms <= ttl)
        .fold(0u8, |mask, route| {
            route
                .announcers
                .iter()
                .filter(|peer| peer.age_ms <= ttl)
                .fold(mask, |mask, peer| {
                    let Some(own) = index(&peer.sender_id) else {
                        return mask;
                    };
                    peer.routers
                        .iter()
                        .filter_map(|node| index(&node.sender_id))
                        .fold(mask | (1 << own), |mask, i| mask | (1 << i))
                })
        })
}

/// Whether a side that reaches the AV bay transmitted an ABORT since `mark`.
fn sent_toward_av_bay(router: &Router, mark: &SendMark) -> bool {
    let sides = av_bay_sides(router);
    abort_tx_by_side(router).into_iter().any(|(side, sent)| {
        sides.contains(&side)
            && sent
                > mark
                    .abort_tx
                    .iter()
                    .find(|(name, _)| *name == side)
                    .map_or(0, |(_, n)| *n)
    })
}

/// Boards (BOARDS mask) an ABORT queued now would be addressed to: SEDSnet
/// freezes a reliable ABORT's owners from the detailed topology of fresh
/// announcers (the boards that list an ABORT endpoint), which arrives
/// after a board's first discovery announce.
fn abort_addressable_boards(router: &Router) -> u8 {
    let ttl = sedsnet::discovery::DISCOVERY_ROUTE_TTL_MS;
    let endpoints = crate::telemetry_task::ABORT_ENDPOINTS.map(crate::telemetry_schema::endpoint);
    router
        .export_topology()
        .routes
        .iter()
        .filter(|route| route.age_ms <= ttl)
        .flat_map(|route| route.announcers.iter().filter(|peer| peer.age_ms <= ttl))
        .flat_map(|peer| peer.routers.iter())
        .filter(|node| {
            node.reachable_endpoints
                .iter()
                .any(|endpoint| endpoints.contains(endpoint))
        })
        .filter_map(|node| {
            crate::board_abort::BOARDS
                .iter()
                .position(|board| board.sender_id() == node.sender_id)
        })
        .fold(0u8, |mask, i| mask | (1 << i))
}

impl AbortResend {
    /// The re-send of a station whose launch journal restored `restored_lock`
    /// (its lock start): that lock is no Launch attempt of this process.
    pub(crate) fn with_restored_lock(restored_lock: std::time::Instant) -> Self {
        Self {
            pilot: crate::abort_after_pilot::PilotWatch::with_restored_lock(restored_lock),
            ..Self::default()
        }
    }
    /// The SDK accepted the operator Abort `epoch` with `wire`; `mark` was
    /// taken just before it was sent.
    pub(crate) fn arm(
        &self,
        epoch: u64,
        wire: WirePolicy,
        recovery: Option<String>,
        mark: SendMark,
    ) {
        // PILOT is open: the press is still delivered to every board (once
        // more to a board that never got it), and nothing repeats it.
        let post_pilot = crate::abort_after_pilot::ended();
        if post_pilot {
            log::info!(
                "operator Abort sent: PILOT is open, so each board gets it once and it is not repeated"
            );
        } else {
            crate::comms::set_abort_sticky_owed(true);
        }
        *self.armed.lock().unwrap() = Some(Armed {
            epoch,
            wire,
            recovery,
            last_sent_ms: None,
            resends: 0,
            adopt_recovery: false,
            in_flight: None,
            unrouted: !mark.av_bay_routed,
            verify: Some(None),
            // After PILOT the Aborted FLIGHT_STATE follows only a further
            // send to the AV bay (`once_per_board`).
            flight_state_owed: !mark.av_bay_routed && !post_pilot,
            unaddressed: AV_BAY_MASK & !mark.routed_boards,
            flight_state_sent_ms: None,
            mark,
            last_topology_request_ms: None,
            unrouted_reported: false,
            injected_ms: None,
            post_pilot,
            own_ids: std::collections::VecDeque::new(),
            own_rows: Vec::new(),
            acked: 0,
            extra_sent: 0,
            away: 0,
            armed_ms: None,
            extra_verify: None,
            nowhere: [0; 7],
            unaddressable_since: [None; 7],
            returned_ms: [None; 7],
            given_up: 0,
            named_at_send: Vec::new(),
            ran_out: 0,
            redelivered: 0,
            pb_refused_ms: None,
            pb_refused_since: None,
            automatic: false,
        });
    }
    /// A recovery is being prepared: stop re-sending at once, before the
    /// coordinator drains in-flight ABORTs and takes its fresh queries, so no
    /// later copy can move a board's abort epoch under the prepared intent.
    pub(crate) fn disarm(&self, why: &str) {
        crate::comms::set_abort_gap_flight_state(None);
        crate::comms::set_abort_sticky_owed(false);
        let taken = self.armed.lock().unwrap().take();
        if let Some(armed) = taken {
            if armed.resends > 0 {
                log::info!(
                    "operator Abort re-send paused after {} re-send(s): {why}",
                    armed.resends
                );
            }
            *self.suspended.lock().unwrap() = Some(armed);
        }
    }
    /// PILOT is open: stop the repeats of an earlier press for good, also of
    /// one a recovery paused, and drop the radio's owed Aborted FLIGHT_STATE
    /// and sticky ABORT copies. The press itself is never dropped (Rylan:
    /// "manual abort should always get sent to all boards in any state", "a
    /// manual abort should always go through"): it becomes a post-PILOT
    /// press, so a board that never got it gets it once more, with no
    /// repeats. A paused press becomes one too, and resumes as one if the
    /// recovery resets nothing.
    pub(crate) fn end_after_pilot(&self) {
        crate::comms::set_abort_gap_flight_state(None);
        crate::comms::set_abort_sticky_owed(false);
        FLIGHT_STATE_UNACKED.store(0, Ordering::Release);
        let to_post_pilot = |press: &mut Armed| {
            if !press.post_pilot {
                press.post_pilot = true;
                press.in_flight = None;
                press.flight_state_owed = false;
                log::warn!(
                    "operator Abort repeats stopped after {} re-send(s): PILOT is open; \
                     a board that never got it gets it once more",
                    press.resends
                );
            }
        };
        // A station-generated Stop gets nothing after PILOT: dropped.
        for slot in [&self.suspended, &self.armed] {
            let mut slot = slot.lock().unwrap();
            if slot.as_ref().is_some_and(|press| press.automatic) {
                log::warn!("station Abort repeats stopped: PILOT is open, no further copy");
                *slot = None;
            }
            if let Some(press) = slot.as_mut() {
                to_post_pilot(press);
            }
        }
    }
    /// The Abort `epoch` was raised by the station itself (the Launch only
    /// partly delivered, Rylan msg472): before PILOT it is repeated as an
    /// operator press is; once PILOT is open it gets nothing more.
    pub(crate) fn mark_automatic(&self, epoch: u64) {
        let mut guard = self.armed.lock().unwrap();
        if let Some(armed) = guard.as_mut()
            && armed.epoch == epoch
        {
            armed.automatic = true;
            if armed.post_pilot {
                log::info!("station Abort sent: PILOT is open, so it gets no further copy");
                *guard = None;
            }
        }
    }
    /// Keep `id` (the Aborted FLIGHT_STATE write of an operator press) from
    /// being completed when PILOT opens.
    pub(crate) fn keep_flight_state(&self, id: Option<u64>) {
        if id.is_some() {
            *self.kept_flight_state.lock().unwrap() = id;
        }
    }
    pub(crate) fn kept_flight_state(&self) -> Option<u64> {
        *self.kept_flight_state.lock().unwrap()
    }
    /// The operator Abort `epoch` went out as `sent`: its own pending row is
    /// the only one read as acknowledging it, from the owners SEDSnet froze
    /// (read right after the transmit, before any acknowledgement).
    pub(crate) fn note_press_packet(
        &self,
        epoch: u64,
        router: &Router,
        sent: &crate::manual_abort_utc::PressSent,
    ) {
        if let Some(armed) = self.armed.lock().unwrap().as_mut()
            && armed.epoch == epoch
        {
            let first = sent
                .owners
                .as_ref()
                .map(|owners| board_mask(router, owners));
            Self::own_abort(armed, router, sent.packet_id, first);
        }
    }
    /// A side held these operator ABORTs while its peer was away and is
    /// writing them now that the peer is back (radio_io away_drops). One of
    /// this press's own is the copy of the boards it named on that side.
    pub(crate) fn note_held_aborts_written(&self, side_id: usize, packet_ids: Vec<u64>) {
        if !packet_ids.is_empty() {
            self.held_written
                .lock()
                .unwrap()
                .push((side_id, packet_ids));
        }
    }
    /// The recovery that paused the re-send reset no board: resume it. A
    /// newer operator Abort armed meanwhile is kept instead. The next pass
    /// stops it again if the station has left Aborted or the boards read back.
    pub(crate) fn resume(&self) {
        let Some(mut armed) = self.suspended.lock().unwrap().take() else {
            return;
        };
        let mut current = self.armed.lock().unwrap();
        if current.is_none() {
            // The recovery identity seen then is gone; adopt the current one.
            armed.recovery = None;
            armed.adopt_recovery = true;
            log::info!("operator Abort re-send resumed: the recovery reset no board");
            *current = Some(armed);
        }
    }
    /// Re-sends so far for the current operator Abort, while still active.
    pub(crate) fn active_resends(&self) -> Option<u32> {
        self.armed
            .lock()
            .unwrap()
            .as_ref()
            .map(|armed| armed.resends)
    }
    /// One pass. Sends at most one ABORT, only when none is in flight and at
    /// least one retry interval after the last. Returns the boards still owed
    /// when it sent.
    pub(crate) fn step(&self, router: &Router, seen: Observation) -> Option<u8> {
        let mut guard = self.armed.lock().unwrap();
        let armed = guard.as_mut()?;
        let owed = seen.owed & AV_BAY_MASK;
        if armed.adopt_recovery {
            armed.recovery = seen.recovery.clone();
            armed.adopt_recovery = false;
        }
        let unheard = seen.unheard & AV_BAY_MASK;
        // Every pass, also the one that turns it into a post-PILOT press,
        // so acknowledgements seen before PILOT carry over.
        Self::track_acks(armed, router);
        let held = std::mem::take(&mut *self.held_written.lock().unwrap());
        Self::credit_held(armed, router, held);
        if seen.pilot_due && !armed.post_pilot {
            drop(guard);
            self.end_after_pilot();
            return None;
        }
        let armed_ms = *armed.armed_ms.get_or_insert(seen.now_ms);
        // The one further delivery: every board after PILOT, the ground
        // boards (which only SEDSnet delivers to otherwise) in every state.
        let once_mask = if armed.post_pilot {
            ALL_BOARDS_MASK
        } else {
            GROUND_MASK
        };
        Self::note_presence(armed, &seen, once_mask);
        let once_pending = Self::once_pending(armed, &seen, once_mask);
        let stopped =
            seen.epoch != armed.epoch || !seen.station_aborted || seen.recovery != armed.recovery;
        if !stopped && owed | unheard == 0 && !armed.post_pilot && once_pending != 0 {
            // Every AV-bay board reads Aborted; a ground board is still owed
            // its one further delivery: no more AV-bay repeats or copies.
            FLIGHT_STATE_UNACKED.store(0, Ordering::Release);
            crate::comms::set_abort_gap_flight_state(None);
            crate::comms::set_abort_sticky_owed(false);
            return Self::once_per_board(armed, router, &seen, GROUND_MASK, armed_ms);
        }
        if stopped
            || (owed | unheard == 0 && once_pending == 0 && armed.extra_verify.is_none())
            || (armed.post_pilot
                && once_pending == 0
                && !armed.flight_state_owed
                && armed.extra_verify.is_none())
        {
            if armed.resends > 0 {
                log::info!(
                    "operator Abort re-send stopped after {} re-send(s): {}",
                    armed.resends,
                    if owed == 0 {
                        "every AV-bay board reads Aborted"
                    } else {
                        "recovery started or the station left Aborted"
                    }
                );
            }
            *guard = None;
            FLIGHT_STATE_UNACKED.store(0, Ordering::Release);
            crate::comms::set_abort_gap_flight_state(None);
            crate::comms::set_abort_sticky_owed(false);
            return None;
        }
        if armed.post_pilot {
            let sent = Self::once_per_board(armed, router, &seen, ALL_BOARDS_MASK, armed_ms);
            self.keep_flight_state(own_aborted_flight_state(router));
            return sent;
        }
        if let Some(sent) = Self::once_per_board(armed, router, &seen, GROUND_MASK, armed_ms) {
            return Some(sent);
        }
        // The station's own Aborted FLIGHT_STATE rides every ABORT gap copy
        // while it is owed: still pending in the SDK, or a board does not read
        // Aborted yet (owed | unheard is non-zero here).
        // Not yet confirmed: the radio's ABORT copies stay sticky (every
        // safety slot, no time cap) until every AV-bay board reads Aborted.
        crate::comms::set_abort_sticky_owed(true);
        let own = router
            .own_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .filter(|own| own.payload() == [crate::types::NetworkFlightState::Aborted as u8]);
        if let Some(own) = own.as_ref() {
            retire_superseded_flight_state(router, own.packet_id());
        }
        crate::comms::set_abort_gap_flight_state(own.as_ref().map(|own| own.packet_id()));
        let sent = Self::step_abort(armed, router, &seen, owed, unheard);
        // After any ABORT copy of this pass, so the FLIGHT_STATE queues behind
        // it: the Aborted FLIGHT_STATE an owed board never acknowledged (it
        // ran out of retries; also the case when the exhausted ABORT was just
        // re-sent), or the one held while the Abort had no AV-bay route. A
        // board that acknowledged it is not owed it again.
        let unacked = FLIGHT_STATE_UNACKED.load(Ordering::Acquire) & AV_BAY_MASK;
        let lost = unacked & (owed | unheard);
        // Readback is the end-to-end check. A segment proxy (RF, FC) now
        // acknowledges the write as soon as it accepts it and owns delivery
        // behind it, so a board it never reached (PB) shows no exhaustion
        // here: a present board still not reading Aborted one delivery span
        // plus a readback round after the last send is sent it again.
        let sent_at = *armed.flight_state_sent_ms.get_or_insert(seen.now_ms);
        let unconfirmed = if seen.now_ms.saturating_sub(sent_at) >= readback_resend_ms() {
            owed
        } else {
            0
        };
        if (armed.flight_state_owed || lost != 0 || unconfirmed != 0) && !armed.unrouted {
            match crate::network_variables::resend_aborted_flight_state(router) {
                Ok(true) => {
                    armed.flight_state_owed = false;
                    armed.flight_state_sent_ms = Some(seen.now_ms);
                    FLIGHT_STATE_UNACKED.fetch_and(!unacked, Ordering::AcqRel);
                    if lost != 0 {
                        log::warn!(
                            "Aborted FLIGHT_STATE re-sent: {} never acknowledged it",
                            board_names(lost)
                        );
                    } else if unconfirmed != 0 {
                        log::warn!(
                            "Aborted FLIGHT_STATE re-sent: {} still does not read Aborted",
                            board_names(unconfirmed)
                        );
                    } else {
                        log::warn!(
                            "Aborted FLIGHT_STATE re-sent: the AV bay is routed again after the operator Abort was held"
                        );
                    }
                }
                Ok(false) => {}
                Err(error) => log::warn!("Aborted FLIGHT_STATE re-send refused: {error}"),
            }
        }
        sent
    }

    /// This press's own ABORT `packet_id` was sent: track its pending row.
    /// `first` is its owners as SEDSnet froze them when the caller read them
    /// right after the transmit; otherwise the row as it stands now is its
    /// first snapshot. A board that acknowledges before the next pass is
    /// then still seen leaving the row.
    ///
    /// Known window (Mac L2): the owners are read just after the transmit,
    /// and the router takes acknowledgements on other threads, so one that
    /// lands in between is missed: that board reads as never acknowledged.
    /// Its readback (or, without one, the bounded further send: once, plus
    /// at most `NOWHERE_MAX` sends that went nowhere) then decides. It is
    /// not closed here: SEDSnet reports no owners at transmit, and the
    /// boards an ABORT would be addressed to are no stand-in (SEDSnet keeps
    /// at most four ABORT owners), so crediting them could mark a board
    /// that never got the ABORT as having it.
    fn own_abort(armed: &mut Armed, router: &Router, packet_id: u64, first: Option<u8>) {
        armed.own_ids.push_back(packet_id);
        while armed.own_ids.len() > OWN_IDS_MAX {
            if let Some(old) = armed.own_ids.pop_front() {
                armed.own_rows.retain(|(id, _, _)| *id != old);
                armed.named_at_send.retain(|(id, _)| *id != old);
            }
        }
        Self::track_acks(armed, router);
        if let Some(boards) = first
            && !armed.own_rows.iter().any(|(id, _, _)| *id == packet_id)
        {
            // Already gone again: its owners acknowledged it (next pass).
            armed.own_rows.push((packet_id, boards, 0));
        }
        let named = armed
            .own_rows
            .iter()
            .find(|(id, _, _)| *id == packet_id)
            .map_or(0, |(_, boards, _)| *boards);
        armed.named_at_send.push((packet_id, named));
    }

    /// Credit held operator ABORTs written on a side's return: for each of
    /// this press's own, the boards it named that the side reaches (its
    /// discovery routes, fresh or not) have their copy. Nothing else is
    /// credited: a board not shown behind that side is still owed.
    // Every board the side's routes list is credited, stale routes included:
    // only the umbilical worker reports peer presence and holds frames, and
    // what it lists (GW and the ground boards behind it) is wired to it.
    fn credit_held(armed: &mut Armed, router: &Router, held: Vec<(usize, Vec<u64>)>) {
        for (side_id, ids) in held {
            let named = armed
                .named_at_send
                .iter()
                .filter(|(id, _)| ids.contains(id))
                .fold(0u8, |m, (_, boards)| m | boards);
            if named == 0 {
                continue;
            }
            let index = |sender: &str| {
                crate::board_abort::BOARDS
                    .iter()
                    .position(|board| board.sender_id() == sender)
            };
            let behind = router
                .export_topology()
                .routes
                .iter()
                .filter(|route| route.side_id == side_id)
                .flat_map(|route| route.announcers.iter())
                .flat_map(|peer| {
                    std::iter::once(peer.sender_id.as_str())
                        .chain(peer.routers.iter().map(|node| node.sender_id.as_str()))
                })
                .filter_map(index)
                .fold(0u8, |m, i| m | (1 << i));
            let credited = named & behind & !armed.acked;
            if credited != 0 {
                armed.extra_sent |= credited;
                armed.ran_out &= !credited;
                log::info!(
                    "operator Abort held while {} was away was written on its return: its copy",
                    board_names(credited)
                );
            }
        }
    }

    /// Acknowledgements of this press, from its own pending ABORTs only: a
    /// board that left one of them while it is still pending acknowledged
    /// it; one that completed before running out of retries was
    /// acknowledged by every owner it still had. A row that ran out is
    /// removed whole, so its owners are not taken as acknowledged, and
    /// another ABORT's rows (an automatic Abort, a re-queue frozen without
    /// an away board) say nothing about this one.
    fn track_acks(armed: &mut Armed, router: &Router) {
        let max_retries = sedsnet::config::runtime_tuning_config().reliable_max_retries;
        let now: Vec<(u64, u8, u32)> = router
            .export_reliable_pending_stats()
            .iter()
            .filter(|row| armed.own_ids.contains(&row.packet_id))
            .map(|row| {
                (
                    row.packet_id,
                    board_mask(router, &row.pending_destinations),
                    row.retries,
                )
            })
            .collect();
        for (id, before, retries) in &armed.own_rows {
            match now.iter().find(|(now_id, _, _)| now_id == id) {
                Some((_, boards, _)) => armed.acked |= before & !boards,
                None if retries.saturating_add(3) < max_retries => armed.acked |= before,
                // Ran out: SEDSnet gave up on the boards still named.
                None => armed.ran_out |= before & !armed.acked,
            }
        }
        armed.own_rows = now;
    }

    /// Boards in `mask` still owed the one further delivery: in scope, not
    /// reading Aborted, not known to have the ABORT, and not yet sent it
    /// again, or sent it with SEDSnet still delivering it (a run-out
    /// re-delivers it once).
    fn once_pending(armed: &Armed, seen: &Observation, mask: u8) -> u8 {
        let own_named = armed.own_rows.iter().fold(0u8, |m, (_, b, _)| m | b);
        let delivering = armed.extra_sent & !armed.redelivered & own_named;
        (seen.owed | seen.unheard)
            & mask
            & !armed.acked
            & (!armed.extra_sent | delivering)
            & !armed.given_up
    }

    /// Presence and delivery bookkeeping for the boards in `mask`, before
    /// `step` decides whether anything is still owed. Presence unknown (an
    /// RRLS, a busy status table): every board reads present, so no away,
    /// return or give-up is concluded from it.
    fn note_presence(armed: &mut Armed, seen: &Observation, mask: u8) {
        let bits = |m: u8| (0..7usize).filter(move |i| m & (1 << i) != 0);
        for i in bits(mask).filter(|_| seen.presence_known) {
            let bit = 1u8 << i;
            if seen.unheard & bit != 0 {
                armed.away |= bit;
                armed.returned_ms[i] = None;
                armed.nowhere[i] = 0;
                armed.unaddressable_since[i] = None;
            } else if armed.away & bit != 0 && armed.returned_ms[i].is_none() {
                // Heard again: a fresh start for this board's bounds.
                armed.returned_ms[i] = Some(seen.now_ms);
                armed.given_up &= !bit;
            }
        }
        // The further send named the board but SEDSnet gave up before it
        // acknowledged: it is owed once more (sent when it is heard and
        // ready), never again (Rylan: resend only after SEDSnet gave up or
        // the board was away; stop at the ack).
        // Not PB: its copy is the Aborted FLIGHT_STATE, at most one per
        // press; an ABORT row that named it says nothing about that.
        let redo =
            armed.ran_out & armed.extra_sent & !armed.acked & !armed.redelivered & mask & !PB_MASK;
        if redo != 0 {
            armed.extra_sent &= !redo;
            armed.redelivered |= redo;
            log::warn!(
                "operator Abort to {} ran out of retries: owed once more",
                board_names(redo)
            );
        }
        armed.ran_out &= !redo;
    }

    /// The one further delivery of an operator ABORT, per board in `mask`:
    /// after PILOT every board, in every state the ground boards. Tracks
    /// delivery, not route: a board that acknowledged one of this press's
    /// own ABORTs or reads Aborted is done. A board still owed it with no
    /// pending ABORT naming it (the last one ran out of retries, never named
    /// it, or it was away) gets one more send once an ABORT would be
    /// addressed to it (SEDSnet's detailed topology lists it with an ABORT
    /// endpoint): one readback round after it is heard again from away,
    /// else one delivery span plus a readback round after the last send.
    /// PB takes an Abort only from FLIGHT_STATE: its one copy is the
    /// Aborted FLIGHT_STATE. After PILOT that FLIGHT_STATE also follows a
    /// further ABORT send to RF or FC once. Bounded: a board no ABORT is
    /// ever addressed to while present, or every send to which went
    /// nowhere, is given up.
    fn once_per_board(
        armed: &mut Armed,
        router: &Router,
        seen: &Observation,
        mask: u8,
        armed_ms: u64,
    ) -> Option<u8> {
        let abort = crate::telemetry_schema::data_type("ABORT");
        let flight_state = crate::telemetry_schema::data_type("FLIGHT_STATE");
        let pending = router.export_reliable_pending_stats();
        // Boards any pending ABORT still names (this press's or another):
        // SEDSnet is still delivering to them.
        let named_now = pending
            .iter()
            .filter(|row| row.data_type == abort)
            .fold(0u8, |m, row| {
                m | board_mask(router, &row.pending_destinations)
            });
        let flight_state_pending = pending.iter().any(|row| row.data_type == flight_state);
        let own_named = armed.own_rows.iter().fold(0u8, |m, (_, b, _)| m | b);
        let bits = |m: u8| (0..7usize).filter(move |i| m & (1 << i) != 0);
        if let Some((boards, since)) = armed.extra_verify.take() {
            // Only this press's own evidence: one of its rows names the
            // board, the board acknowledged one of them, or it reads Aborted.
            // Another ABORT on the same side (a retry, an automatic Abort)
            // says nothing about whether this send was addressed to it.
            let reached = boards & (own_named | armed.acked | !(seen.owed | seen.unheard));
            let left = boards & !reached;
            if left != 0 {
                if seen.now_ms.saturating_sub(since) >= ROUTE_VERIFY_MS {
                    for i in bits(left) {
                        armed.nowhere[i] = armed.nowhere[i].saturating_add(1);
                        if armed.nowhere[i] > NOWHERE_MAX {
                            armed.given_up |= 1 << i;
                        } else {
                            armed.extra_sent &= !(1 << i);
                        }
                    }
                    log::warn!(
                        "operator Abort went nowhere toward {}: still owed once",
                        board_names(left & !armed.given_up)
                    );
                } else {
                    armed.extra_verify = Some((left, since));
                    return None;
                }
            }
        }
        let since = armed.last_sent_ms.unwrap_or(armed_ms);
        let settled = seen.now_ms.saturating_sub(since) >= readback_resend_ms();
        let returned = bits(armed.away)
            .filter(|i| {
                armed.returned_ms[*i]
                    .is_some_and(|at| seen.now_ms.saturating_sub(at) >= RETURN_SETTLE_MS)
            })
            .fold(0u8, |m, i| m | (1 << i));
        // A board back from away waits out its readback round on either
        // path (an ABORT held for it is written on its return).
        let settling = armed.away & !returned;
        let ready = |owed: u8| {
            if settled {
                owed & !settling
            } else {
                owed & returned
            }
        };
        let pb_spaced = armed
            .pb_refused_ms
            .is_none_or(|at| seen.now_ms.saturating_sub(at) >= UNROUTED_RESEND_MS);
        if armed.post_pilot && !flight_state_pending && armed.own_rows.is_empty() && pb_spaced {
            // PB's one copy, and the follow-up of a further ABORT to RF or FC.
            let pb = ready(
                seen.owed & mask & PB_MASK & !armed.acked & !armed.extra_sent & !armed.given_up,
            );
            if armed.flight_state_owed || pb != 0 {
                #[cfg(test)]
                let refuse = PB_REFUSE_FOR_TEST.with(|refuse| refuse.get());
                #[cfg(not(test))]
                let refuse = false;
                let result = if refuse {
                    Err(anyhow::anyhow!("refused (test)"))
                } else {
                    crate::network_variables::resend_operator_aborted_flight_state(router)
                };
                match pb_send_outcome(router, result) {
                    PbSend::Sent => {
                        armed.pb_refused_since = None;
                        armed.flight_state_owed = false;
                        // Only a FLIGHT_STATE actually sent is PB's copy.
                        armed.extra_sent |= pb;
                        log::info!("Aborted FLIGHT_STATE sent once after the post-PILOT Abort");
                        if pb != 0 {
                            return Some(pb);
                        }
                    }
                    PbSend::Nothing => {
                        // No Aborted value of this station's to send (none is
                        // pending): nothing can be PB's copy.
                        armed.flight_state_owed = false;
                        if pb != 0 {
                            armed.given_up |= pb;
                            log::error!(
                                "Aborted FLIGHT_STATE not sent to PB: the station holds no Aborted value to send"
                            );
                        }
                    }
                    PbSend::Retry => armed.pb_refused_ms = Some(seen.now_ms),
                    PbSend::Refused(error) => {
                        armed.pb_refused_ms = Some(seen.now_ms);
                        let since = *armed.pb_refused_since.get_or_insert_with(|| {
                            log::warn!("Aborted FLIGHT_STATE send refused: {error}; retrying");
                            seen.now_ms
                        });
                        if seen.now_ms.saturating_sub(since) >= PB_REFUSED_GIVE_UP_MS {
                            armed.flight_state_owed = false;
                            armed.given_up |= pb;
                            log::error!(
                                "Aborted FLIGHT_STATE refused for 30 s ({error}): PB's copy given up"
                            );
                        } else {
                            log::debug!("Aborted FLIGHT_STATE send refused again: {error}");
                        }
                    }
                }
            }
        }
        let owed = seen.owed
            & mask
            & !PB_MASK
            & !armed.acked
            & !armed.extra_sent
            & !armed.given_up
            & !named_now;
        // A board an ABORT would not be addressed to yet is not sent its one
        // copy; one that stays so for 30 s of continuous known presence is
        // given up (never while presence is unknown or the board is away).
        let reachable = abort_addressable_boards(router);
        for i in bits(mask) {
            let bit = 1u8 << i;
            if owed & bit == 0 || reachable & bit != 0 || !seen.presence_known {
                armed.unaddressable_since[i] = None;
            } else {
                let from = *armed.unaddressable_since[i].get_or_insert(seen.now_ms);
                if seen.now_ms.saturating_sub(from) >= UNADDRESSABLE_GIVE_UP_MS {
                    armed.given_up |= 1 << i;
                    log::error!(
                        "operator Abort not sent again to {}: no ABORT can be addressed to it",
                        board_names(1 << i)
                    );
                }
            }
        }
        let due = ready(owed) & reachable & !armed.given_up;
        if due == 0
            || armed
                .last_sent_ms
                .is_some_and(|last| seen.now_ms.saturating_sub(last) < UNROUTED_RESEND_MS)
        {
            return None;
        }
        match crate::telemetry_task::queue_manual_abort_wire_receipted(router, armed.wire) {
            Ok((packet_id, _, _)) => {
                // Transmit now, so its row (owners frozen) is read before an
                // acknowledgement can be taken in.
                if let Err(error) = crate::telemetry_task::dispatch_abort_tx(router) {
                    log::warn!("operator Abort transmit: {error:?}");
                }
                Self::own_abort(armed, router, packet_id, None);
                armed.extra_sent |= due;
                // Only this send's own run-out counts toward a re-delivery.
                armed.ran_out &= !due;
                armed.extra_verify = Some((due, seen.now_ms));
                armed.resends = armed.resends.saturating_add(1);
                armed.last_sent_ms = Some(seen.now_ms);
                if armed.post_pilot && due & AV_BAY_MASK != 0 {
                    armed.flight_state_owed = true;
                }
                log::warn!(
                    "operator Abort sent once more to {}: it never got it (no repeats after that)",
                    board_names(due)
                );
                Some(due)
            }
            Err(error) => {
                log::warn!("operator Abort send refused: {error}");
                None
            }
        }
    }

    /// The ABORT part of `step`.
    fn step_abort(
        armed: &mut Armed,
        router: &Router,
        seen: &Observation,
        owed: u8,
        unheard: u8,
    ) -> Option<u8> {
        // An Abort is never held for want of a route: an owed AV-bay board
        // without one gets the ABORT and the Aborted FLIGHT_STATE straight on
        // the radio now and every UNROUTED_INJECT_MS, and topology is asked
        // for; the routed re-send below carries on as before.
        let without_route = (owed | unheard)
            & (armed.unaddressed | if armed.unrouted { AV_BAY_MASK } else { 0 })
            & !routed_av_bay_boards(router);
        if without_route != 0
            && armed
                .injected_ms
                .is_none_or(|last| seen.now_ms.saturating_sub(last) >= UNROUTED_INJECT_MS)
        {
            armed.injected_ms = Some(seen.now_ms);
            if inject_abort_on_radio(router, armed.wire) {
                log::warn!(
                    "operator Abort written onto the radio for {} (no route of its own)",
                    board_names(without_route)
                );
            }
            if let Err(error) = router.request_topology() {
                log::warn!("operator Abort topology request refused: {error}");
            }
        }
        let abort = crate::telemetry_schema::data_type("ABORT");
        let rows = router.export_reliable_pending_stats();
        let abort_rows: Vec<(u8, u32)> = rows
            .iter()
            .filter(|row| row.data_type == abort)
            .map(|row| {
                (
                    board_mask(router, &row.pending_destinations) & AV_BAY_MASK,
                    row.retries,
                )
            })
            .collect();
        let pending = abort_rows
            .iter()
            .copied()
            .max_by_key(|(_, retries)| *retries);
        if let Some(sent) =
            Self::send_to_unaddressed(armed, router, seen, owed | unheard, &abort_rows)
        {
            return Some(sent);
        }
        // Did the last send go toward the AV bay? The SDK sends ABORT only
        // along fresh discovery routes and, among several candidate sides,
        // may pick just one; a pending ABORT that names an AV-bay board, or an
        // ABORT transmitted on a side that reaches the AV bay, is the proof.
        if abort_rows.iter().any(|(boards, _)| *boards != 0)
            || (armed.verify.is_some() && sent_toward_av_bay(router, &armed.mark))
        {
            armed.unrouted = false;
            armed.unrouted_reported = false;
            armed.verify = None;
        } else if let Some(since) = armed.verify {
            match since {
                None => armed.verify = Some(Some(seen.now_ms)),
                Some(since) if seen.now_ms.saturating_sub(since) >= ROUTE_VERIFY_MS => {
                    armed.unrouted = true;
                    armed.verify = None;
                }
                Some(_) => {}
            }
        }
        if armed.unrouted && pending.is_none_or(|(boards, _)| boards == 0) {
            // Covers an unheard AV bay too: its route comes back first.
            if let Some(sent) = Self::send_when_routed(armed, router, seen, owed | unheard) {
                return sent;
            }
        }
        if owed == 0 {
            return None;
        }
        if let Some(row) = pending {
            armed.in_flight = Some(row);
            return None;
        }
        // No ABORT in flight. Send again only if the last one ran out of
        // retries while an AV-bay board that still owes the Abort had not
        // acknowledged it. One the AV bay acknowledged is never re-sent:
        // a late readback is not a lost Abort.
        let max_retries = sedsnet::config::runtime_tuning_config().reliable_max_retries;
        let exhausted = armed.in_flight.take().is_some_and(|(boards, retries)| {
            boards & owed != 0 && retries.saturating_add(3) >= max_retries
        });
        if !exhausted {
            return None;
        }
        let retry_ms = u64::from(
            sedsnet::config::runtime_tuning_config()
                .reliable_retransmit_ms
                .max(1),
        );
        if armed
            .last_sent_ms
            .is_some_and(|last| seen.now_ms.saturating_sub(last) < retry_ms)
        {
            return None;
        }
        match crate::telemetry_task::queue_manual_abort_wire_receipted(router, armed.wire) {
            Ok((packet_id, _, _)) => {
                Self::own_abort(armed, router, packet_id, None);
                armed.resends = armed.resends.saturating_add(1);
                armed.last_sent_ms = Some(seen.now_ms);
                log::warn!(
                    "operator Abort re-sent ({}): the last ABORT ran out of retries before {} acknowledged it",
                    armed.resends,
                    board_names(owed)
                );
                Some(owed)
            }
            Err(error) => {
                log::warn!("operator Abort re-send refused: {error}");
                None
            }
        }
    }
    /// An owed AV-bay board the Abort was never addressed to (no route of its
    /// own when it was sent): once it is routed, send the ABORT again and the
    /// Aborted FLIGHT_STATE after it. It ends like every other re-send: the
    /// board reads Aborted, the station leaves Aborted, or a newer Abort.
    fn send_to_unaddressed(
        armed: &mut Armed,
        router: &Router,
        seen: &Observation,
        owed: u8,
        abort_rows: &[(u8, u32)],
    ) -> Option<u8> {
        // A board a pending ABORT names was addressed after all.
        armed.unaddressed &= !abort_rows
            .iter()
            .fold(0u8, |mask, (boards, _)| mask | boards);
        let ready = armed.unaddressed & owed & routed_av_bay_boards(router);
        if ready == 0
            || armed
                .last_sent_ms
                .is_some_and(|last| seen.now_ms.saturating_sub(last) < UNROUTED_RESEND_MS)
        {
            return None;
        }
        match crate::telemetry_task::queue_manual_abort_wire_receipted(router, armed.wire) {
            Ok((packet_id, _, _)) => {
                Self::own_abort(armed, router, packet_id, None);
                armed.unaddressed &= !ready;
                armed.flight_state_owed = true;
                armed.in_flight = None;
                armed.resends = armed.resends.saturating_add(1);
                armed.last_sent_ms = Some(seen.now_ms);
                log::warn!(
                    "operator Abort re-sent ({}): {} had no route when it was sent and is routed now",
                    armed.resends,
                    board_names(ready)
                );
                Some(ready)
            }
            Err(error) => {
                log::warn!("operator Abort re-send refused: {error}");
                None
            }
        }
    }

    /// No ABORT is on its way to an owed AV-bay board, and none is known to
    /// have been routed there. Send one as soon as the router has an AV-bay
    /// route; until then ask for topology so the route comes back sooner, and
    /// return None so the ordinary exhausted-retry rule still applies.
    fn send_when_routed(
        armed: &mut Armed,
        router: &Router,
        seen: &Observation,
        owed: u8,
    ) -> Option<Option<u8>> {
        if !av_bay_abort_route(router) {
            if armed
                .last_topology_request_ms
                .is_none_or(|last| seen.now_ms.saturating_sub(last) >= TOPOLOGY_REQUEST_MS)
            {
                armed.last_topology_request_ms = Some(seen.now_ms);
                if let Err(error) = router.request_topology() {
                    log::warn!("operator Abort topology request refused: {error}");
                }
            }
            if !armed.unrouted_reported {
                armed.unrouted_reported = true;
                log::error!(
                    "operator Abort has no route to the AV bay (no fresh discovery route); \
                     holding it and sending it again once the AV bay is rediscovered"
                );
            }
            return None;
        }
        if armed.verify.is_some()
            || armed
                .last_sent_ms
                .is_some_and(|last| seen.now_ms.saturating_sub(last) < UNROUTED_RESEND_MS)
        {
            return Some(None);
        }
        let mark = send_mark(router);
        match crate::telemetry_task::queue_manual_abort_wire_receipted(router, armed.wire) {
            Ok((packet_id, _, _)) => {
                Self::own_abort(armed, router, packet_id, None);
                // Still unrouted until the SDK shows it went toward the AV bay.
                armed.mark = mark;
                armed.verify = Some(None);
                armed.flight_state_owed = true;
                armed.in_flight = None;
                armed.resends = armed.resends.saturating_add(1);
                armed.last_sent_ms = Some(seen.now_ms);
                log::warn!(
                    "operator Abort re-sent ({}): the AV bay has a route and has not been sent this Abort",
                    armed.resends
                );
                Some(Some(owed))
            }
            Err(error) => {
                log::warn!("operator Abort re-send refused: {error}");
                Some(None)
            }
        }
    }
}

/// Station-side observation for `step`.
pub(crate) fn observe(state: &crate::state::AppState, now_ms: u64) -> Option<Observation> {
    let recovery = crate::board_recovery::coordinator::recovery_activity(state)?;
    let aborted = state.board_abort.masks().0;
    let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
    let known = crate::board_abort::known_present_mask(state);
    let present = known.unwrap_or(u8::MAX);
    Some(Observation {
        now_ms,
        epoch: state.manual_abort_intent.epoch(),
        station_aborted: state.local_flight_state_snapshot() == crate::types::FlightState::Aborted,
        recovery,
        owed: scope & present & !aborted,
        unheard: scope & !present & !aborted,
        pilot_due: crate::abort_after_pilot::ended(),
        presence_known: known.is_some(),
    })
}

/// The primary re-sends its operator Abort; an RRLS only while its takeover
/// owns the AV bay (a listening RRLS's Abort is the primary's to deliver).
pub(crate) fn service_runs() -> bool {
    !crate::rrls::is_rrls() || crate::rrls::takeover_active()
}

pub(crate) async fn service(
    state: std::sync::Arc<crate::state::AppState>,
    router: std::sync::Arc<Router>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let start = std::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.recv() => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        // Also on a listening RRLS: its repeat of the primary's ABORT stops too.
        crate::abort_after_pilot::watch(&state, &router);
        if !service_runs() || state.abort_resend.active_resends().is_none() {
            continue;
        }
        let now_ms =
            crate::simulation_clock_ms().unwrap_or_else(|| start.elapsed().as_millis() as u64);
        if let Some(seen) = observe(&state, now_ms) {
            state.abort_resend.step(&router, seen);
        }
    }
}

#[cfg(test)]
#[path = "manual_abort_resend_tests.rs"]
mod tests;
