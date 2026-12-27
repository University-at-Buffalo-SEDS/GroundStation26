//! Commands queued for a side while its peer is away (umbilical unplugged).
//!
//! Frames queued while the Pico-Fi peer is away used to wait, with no expiry,
//! and go out on its return, possibly minutes later. VB and AB accept a plain
//! VALVE_COMMAND newer than their abort/recovery cutoff, so a stale valve
//! command could act on reconnect. The generic worker now drops the commands
//! among the frames it moves off the queue while the peer is away (see
//! `classify`), and once per absence the commands already moved while the
//! peer was there but not yet written. No copy queued while the umbilical was
//! away is written. The router may still retry a command within its retry
//! span (about 5 s: 400 ms x 12); such a retry is a fresh copy. A frame
//! moved after the transport reports the peer back is written as before, so
//! a command queued at the return goes out.
//!
//! What is dropped and what is kept is decided per frame, once, when the
//! worker moves it off the queue. Only CRC-valid canonical frames are ever
//! dropped: a side-transport (SDT) frame may install or use the side's
//! header templates, and removing one would desynchronize the peer's
//! dictionary. Copies of a command sent over another side (the radio) are
//! untouched.
//!
//! Heartbeats, time sync and discovery announcements queued while the peer
//! is away expire the same way (`expires_while_away`), silently: the router
//! replaces each with the next copy, and their owners would otherwise fill
//! the side's 4096-owner list in about an hour (rows 391, 426). ABORT and
//! the Abort's FLIGHT_STATE=15 are kept, but a newer copy of the same kind
//! queued while the peer is away replaces the one held: the return writes
//! only the newest operator ABORT, the newest automatic ABORT and the newest
//! FLIGHT_STATE=15 of each sender. An automatic ABORT never replaces an
//! operator one, and a copy never replaces another sender's (a relayed
//! board ABORT stays held beside the station's own). At most
//! `MAX_HELD_RELAYED_SENDERS` unknown senders are held per kind; past that
//! the oldest held unknown-sender frame of the kind is dropped, journaled
//! and warned about with the other away drops. Known senders (the
//! station's GS and RRLS, every board and its aliases) are never dropped
//! and do not count.
//!
//! Each report is one journal line; when it includes actuating commands
//! (valve, actuator, flight), also one operator notification naming only
//! those, each as operator or automatic.

use super::*;

/// Commands dropped while the peer is away. Each entry: wire type, whether
/// the operator is notified (actuating), and how the payload is read.
const DROPPED_KINDS: &[(&str, Rule)] = &[
    ("VALVE_COMMAND", Rule::Actuating),
    ("ACTUATOR_COMMAND", Rule::Actuating),
    ("FLIGHT_COMMAND", Rule::Actuating),
    // Drive SET (byte 1 = 1). The drive and motion QUERY forms (byte 1 = 0)
    // are read-only and kept. A dropped SET is followed by the tracked-change
    // re-send (`actuator_plumbing::set_resend`), which runs the drive-change
    // gates again before it sends.
    ("AB_FILL_DRIVE_SETTINGS", Rule::OpByteOne),
    // RECOVER / RESYNC / RESET_ANY (byte 1 = 1, 2, 3). The read-only QUERY
    // (byte 1 = 0) is kept. The recovery coordinator reports its own result.
    ("BOARD_RECOVERY_REQUEST", Rule::OpByteOne),
    // The station re-sends the desired DAC command about once a second as a
    // lease keepalive; a dropped one is logged, never shown to the operator.
    ("DAQ_DAC_COMMAND", Rule::LogOnly),
    ("DAQ_SD_RETRY", Rule::LogOnly),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// One command byte (bit 7: automatic origin); notified.
    Actuating,
    /// Read-only when payload byte 1 is 0 (kept, not counted); logged.
    OpByteOne,
    /// Always dropped; logged.
    LogOnly,
}

// Launch-class commands (FLIGHT_COMMAND Launch, VALVE_COMMAND Sequence,
// ACTUATOR_COMMAND IgniterSequence) are dropped like the others, tagged or
// not (Rylan, msg373): an unplugged umbilical means the link was severed, and
// a launch command must not fire late after that. ABORT is still sent.

// Automatic (0x80-tagged) overpressure commands are dropped like the others
// (msg373): the Valve Board runs overpressure protection itself (850 psi
// relief, 950 psi pilot window and Abort) and reaches the Actuator Board over
// the fill CAN bus, so the station's automatic copies are duplicates
// (ValveBoard26 Core/Src/overpressure.c). The tag still names the origin in
// the report.
const AUTOMATIC_TAG: u8 = 0x80;

/// While the peer stays away, drops are reported at most this often.
pub(super) const AWAY_DROP_REPORT_MS: u64 = 10_000;

/// Who queued a dropped command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Origin {
    Operator,
    Automatic,
    /// Not shown to the operator (keepalives, settings, recovery, SD retry).
    LogOnly,
}

/// A queued frame that is dropped while the peer is away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Dropped {
    pub(super) kind: &'static str,
    pub(super) origin: Origin,
    pub(super) packet_id: Option<u64>,
}

/// Whether a queued frame is dropped while the peer is away, and as what.
/// None keeps it: ABORT, FLIGHT_STATE and the other station network
/// variables, receipts, read-only queries (heartbeats, time sync and
/// discovery announcements expire instead: `expires_while_away`),
/// SDT frames, frames
/// failing their CRC and everything else.
pub(super) fn classify(payload: &[u8]) -> Option<Dropped> {
    static KINDS: OnceLock<Vec<(sedsnet::config::DataType, &'static str, Rule)>> = OnceLock::new();
    if sedsnet::side_peek::is_side_transport_frame(payload) {
        return None;
    }
    let ty = serialize::peek_frame_info(payload).ok()?.envelope.ty;
    let &(_, kind, rule) = KINDS
        .get_or_init(|| {
            DROPPED_KINDS
                .iter()
                .map(|(name, rule)| (crate::telemetry_schema::data_type(name), *name, *rule))
                .collect()
        })
        .iter()
        .find(|(known, _, _)| *known == ty)?;
    let packet = serialize::unpack_packet(payload).ok()?;
    let body = packet.payload();
    let origin = match rule {
        Rule::Actuating => {
            let byte = body.first().copied().unwrap_or(0);
            let automatic = byte & AUTOMATIC_TAG != 0;
            if automatic {
                Origin::Automatic
            } else {
                Origin::Operator
            }
        }
        Rule::OpByteOne => {
            if body.get(1).copied().unwrap_or(0) == 0 {
                return None;
            }
            Origin::LogOnly
        }
        Rule::LogOnly => Origin::LogOnly,
    };
    Some(Dropped {
        kind,
        origin,
        packet_id: Some(packet.packet_id()),
    })
}

/// The router's best-effort housekeeping for the side: heartbeats, time sync
/// and discovery announcements. Each is replaced by the next copy, so one
/// queued while the peer is away expires and releases its owner (rows 391,
/// 426): a long absence cannot fill the side's owner list. Not reported.
/// Only CRC-valid canonical frames; SDT frames are kept (see above).
pub(super) fn expires_while_away(payload: &[u8]) -> bool {
    use sedsnet::config::DataType;
    if sedsnet::side_peek::is_side_transport_frame(payload) {
        return false;
    }
    let Ok(info) = serialize::peek_frame_info(payload) else {
        return false;
    };
    let ty = info.envelope.ty;
    matches!(
        ty,
        DataType::TimeSyncAnnounce
            | DataType::TimeSyncRequest
            | DataType::TimeSyncResponse
            | DataType::DiscoveryAnnounce
    ) || ty == crate::telemetry_schema::data_type("HEARTBEAT")
}

/// An Abort's frames that a newer copy of the same kind replaces while the
/// peer is away: the operator ABORT, the automatic ABORT and the Abort's
/// FLIGHT_STATE=15. Each is held for the return, but only the newest of each
/// kind (rows 391, 426): re-sends during a long absence do not stack. An
/// automatic ABORT (`SEDS_AUTO_ABORT_V1:`) never replaces an operator one:
/// only automatic ABORTs can be retired (`abort_retirement`), and a retired
/// copy is dropped at the return, so the operator ABORT must stay held.
/// A copy replaces only copies from the same sender: a relayed ABORT (for
/// example the Valve Board's own overpressure ABORT) and the station's
/// retirable automatic ABORT are different commands, and retiring the
/// station's copy must not leave the relayed one unsent.
/// CRC-valid canonical frames only; the SDK sends both types canonical.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Replaced {
    OperatorAbort,
    AutomaticAbort,
    AbortState,
}

/// Unknown senders held per kind while the peer is away. Forged radio
/// senders could otherwise hold one frame each without bound; the real
/// network has seven boards besides the station, all known. Past this the
/// oldest held frame of an unknown sender of the kind is dropped for the
/// newest. Known senders (`known_sender`) are never dropped and do not count.
pub(super) const MAX_HELD_RELAYED_SENDERS: usize = 16;

/// The senders whose held frames are never dropped for others, by wire
/// address: the station's own (the primary's and the RRLS's) and every
/// board's, aliases included (`Board::from_sender_id`: GW, DAQB).
fn known_sender(address: u32) -> bool {
    static KNOWN: OnceLock<Vec<u32>> = OnceLock::new();
    KNOWN
        .get_or_init(|| {
            crate::types::Board::ALL
                .iter()
                .map(|board| board.sender_id())
                .chain(["RRLS", "GW", "DAQB"])
                .map(sedsnet::packet::sender_address_u32)
                .collect()
        })
        .contains(&address)
}

/// A held frame of `kind` from an unknown sender.
fn unknown_of(bytes: &[u8], kind: Replaced) -> Option<u32> {
    replaced_kind(bytes)
        .filter(|(held, sender)| *held == kind && !known_sender(*sender))
        .map(|(_, sender)| sender)
}

impl Replaced {
    fn label(self) -> &'static str {
        match self {
            Self::OperatorAbort => "operator ABORT",
            Self::AutomaticAbort => "automatic ABORT",
            Self::AbortState => "FLIGHT_STATE=15",
        }
    }
}

/// The frame's replacement key: its kind and its sender's wire address
/// (`sedsnet::packet::sender_address_u32`, the identity the packet id uses).
fn replaced_kind(payload: &[u8]) -> Option<(Replaced, u32)> {
    if sedsnet::side_peek::is_side_transport_frame(payload) {
        return None;
    }
    let ty = serialize::peek_frame_info(payload).ok()?.envelope.ty;
    let is_abort = ty == crate::telemetry_schema::data_type("ABORT");
    if !is_abort && !crate::comms::is_abort_flight_state(payload) {
        return None;
    }
    let packet = serialize::unpack_packet(payload).ok()?;
    let kind = if !is_abort {
        Replaced::AbortState
    } else if packet.payload().starts_with(b"SEDS_AUTO_ABORT_V1:") {
        Replaced::AutomaticAbort
    } else {
        Replaced::OperatorAbort
    };
    Some((kind, sedsnet::packet::sender_address_u32(packet.sender())))
}

/// Commands dropped since the last report: copies and distinct packets per
/// kind and origin (end-to-end retries of one command share its packet id).
#[derive(Default)]
pub(super) struct AwayDrops {
    copies: BTreeMap<(Origin, &'static str), usize>,
    packets: BTreeMap<(Origin, &'static str), std::collections::BTreeSet<u64>>,
    /// Held frames of unknown senders dropped by the sender cap, per kind
    /// and sender wire address.
    capped: BTreeMap<(&'static str, u32), usize>,
    first_at_ms: Option<u64>,
}

/// Test record of every drop report: worker, journal line, notification.
#[cfg(test)]
pub(super) static DROP_REPORTS: Mutex<Vec<(String, String, Option<String>)>> =
    Mutex::new(Vec::new());

const GUARANTEE: &str = "no copy queued while the umbilical was away is written; \
     the router may still retry a command within its retry span (about 5 s)";

impl AwayDrops {
    pub(super) fn note(&mut self, dropped: Dropped) {
        let key = (dropped.origin, dropped.kind);
        *self.copies.entry(key).or_default() += 1;
        if let Some(id) = dropped.packet_id {
            self.packets.entry(key).or_default().insert(id);
        }
        self.first_at_ms
            .get_or_insert_with(get_current_timestamp_ms);
    }

    /// A held frame of an unknown sender dropped by the sender cap
    /// (`MAX_HELD_RELAYED_SENDERS`).
    pub(super) fn note_capped(&mut self, kind: &'static str, sender: u32) {
        *self.capped.entry((kind, sender)).or_default() += 1;
        self.first_at_ms
            .get_or_insert_with(get_current_timestamp_ms);
    }

    /// The cap's part of the report: the journal text (kind and sender
    /// address of each drop, at most eight senders named) and whether an
    /// operator ABORT was among them.
    fn capped_lines(&self) -> Option<(String, usize, bool)> {
        if self.capped.is_empty() {
            return None;
        }
        let total: usize = self.capped.values().sum();
        let mut named: Vec<String> = self
            .capped
            .iter()
            .take(8)
            .map(|((kind, sender), n)| format!("{kind} from sender {sender:#010x} x{n}"))
            .collect();
        if self.capped.len() > 8 {
            named.push(format!("{} more senders", self.capped.len() - 8));
        }
        let operator = self
            .capped
            .keys()
            .any(|(kind, _)| *kind == "operator ABORT");
        Some((named.join(", "), total, operator))
    }

    fn commands(&self, key: &(Origin, &'static str)) -> usize {
        self.packets.get(key).map_or(0, |ids| ids.len()).max(1)
    }

    fn list(&self, keep: impl Fn(Origin) -> bool) -> (usize, String) {
        let mut total = 0;
        let mut parts = Vec::new();
        for key in self.copies.keys().filter(|(origin, _)| keep(*origin)) {
            let n = self.commands(key);
            total += n;
            parts.push(match key.0 {
                Origin::Operator => format!("{} x{n} operator", key.1),
                Origin::Automatic => format!("{} x{n} automatic", key.1),
                Origin::LogOnly => format!("{} x{n}", key.1),
            });
        }
        (total, parts.join(", "))
    }

    /// The journal line and, when actuating commands were dropped, the
    /// operator notification. None when nothing was dropped.
    pub(super) fn lines(&self, worker: &str, returned: bool) -> Option<(String, Option<String>)> {
        self.first_at_ms?;
        let (total, all) = self.list(|_| true);
        let copies: usize = self.copies.values().sum();
        let (actuating, named) = self.list(|origin| origin != Origin::LogOnly);
        let noun = |n: usize| if n == 1 { "command" } else { "commands" };
        let retries = if copies > total {
            format!(", {copies} copies with retries")
        } else {
            String::new()
        };
        let still = if returned { "" } else { " (still away)" };
        let capped = self.capped_lines();
        let mut journal = if copies > 0 {
            format!(
                "{worker} peer away{still}: dropped {total} queued {} ({all}{retries}); {GUARANTEE}",
                noun(total)
            )
        } else {
            format!("{worker} peer away{still}")
        };
        if let Some((named, n, _)) = &capped {
            journal.push_str(&format!(
                "; sender cap: more than {MAX_HELD_RELAYED_SENDERS} unknown senders queued \
                 Abort frames, dropped the oldest {n} held ({named})"
            ));
        }
        let mut notification = (actuating > 0).then(|| {
            format!(
                "Umbilical away{still}: dropped {actuating} queued {} ({named}). \
                 No copy queued while the umbilical was away is written; the router may \
                 still retry a command within its retry span (about 5 s). Check the board \
                 state and command again if still wanted.",
                noun(actuating)
            )
        });
        if let Some((_, n, operator)) = capped {
            let which = if operator {
                ", operator ABORTs among them"
            } else {
                ""
            };
            let warning = format!(
                "Umbilical away{still}: Abort frames from more than \
                 {MAX_HELD_RELAYED_SENDERS} unknown radio senders were queued for the \
                 umbilical (possible forged traffic); the oldest {n} were dropped{which}. \
                 The station's and the boards' own Abort frames are kept. No command or \
                 state was changed."
            );
            notification = Some(match notification {
                Some(drops) => format!("{drops} {warning}"),
                None => warning,
            });
        }
        Some((journal, notification))
    }

    /// Report everything dropped since the last report: on the pass that
    /// sees the peer return, or while it stays away once the oldest
    /// unreported drop is AWAY_DROP_REPORT_MS old.
    pub(super) fn report(&mut self, worker: &str, state: &AppState, returned: bool) {
        self.report_at(worker, state, returned, get_current_timestamp_ms());
    }

    pub(super) fn report_at(
        &mut self,
        worker: &str,
        state: &AppState,
        returned: bool,
        now_ms: u64,
    ) {
        let Some(first_at_ms) = self.first_at_ms else {
            return;
        };
        if !returned && now_ms.saturating_sub(first_at_ms) < AWAY_DROP_REPORT_MS {
            return;
        }
        let Some((journal, notification)) = self.lines(worker, returned) else {
            return;
        };
        eprintln!("{journal}");
        if let Some(message) = &notification {
            crate::web::emit_notification_warning(state, message.clone());
        }
        #[cfg(test)]
        DROP_REPORTS
            .lock()
            .unwrap()
            .push((worker.to_string(), journal, notification));
        *self = Self::default();
    }
}

fn release(
    budget: Option<&TxQueueBudget>,
    activity: Option<&TransportTxActivity>,
    priority: u8,
    bytes: &[u8],
) {
    if let Some(budget) = budget {
        budget.complete(priority, bytes);
    }
    if let Some(activity) = activity {
        activity.complete_frame(bytes);
    }
}

impl WireBacklog {
    /// Move every queued frame into the backlog. When `still_away()` (read
    /// after the move) says the peer is still away, the commands among the
    /// moved frames are dropped, the housekeeping frames expire, and a moved
    /// ABORT or FLIGHT_STATE=15 replaces the held one of its kind (operator
    /// ABORT, automatic ABORT, FLIGHT_STATE=15), their owners released
    /// as a retired write's are. Each frame is classified once, here.
    /// False: queue closed.
    pub(super) fn move_queue_while_away(
        &mut self,
        receiver: &mut mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
        still_away: impl FnOnce() -> bool,
        budget: Option<&TxQueueBudget>,
        activity: Option<&TransportTxActivity>,
        drops: &mut AwayDrops,
    ) -> bool {
        let mut moved = Vec::new();
        let open = loop {
            match receiver.try_recv() {
                Ok(frame) => moved.push(frame),
                Err(mpsc::error::TryRecvError::Empty) => break true,
                Err(mpsc::error::TryRecvError::Disconnected) => break false,
            }
        };
        // A frame moved after the transport reports the peer back is fresh.
        let filter = !moved.is_empty() && still_away();
        for (priority, bytes) in moved {
            if filter && expires_while_away(&bytes) {
                release(budget, activity, priority, &bytes);
                continue;
            }
            match filter.then(|| classify(&bytes)).flatten() {
                Some(dropped) => {
                    release(budget, activity, priority, &bytes);
                    drops.note(dropped);
                }
                None => {
                    if let Some(key) = filter.then(|| replaced_kind(&bytes)).flatten() {
                        self.release_replaced(key, budget, activity);
                        if !known_sender(key.1) {
                            self.cap_unknown_senders(key.0, budget, activity, drops);
                        }
                    }
                    self.push(priority, bytes, false)
                }
            }
        }
        open
    }

    /// Release the held frames of `kind` from the same sender: a newer copy
    /// replaces them.
    fn release_replaced(
        &mut self,
        kind: (Replaced, u32),
        budget: Option<&TxQueueBudget>,
        activity: Option<&TransportTxActivity>,
    ) {
        self.retain_held(|priority, bytes| {
            if replaced_kind(bytes) != Some(kind) {
                return true;
            }
            release(budget, activity, priority, bytes);
            false
        });
    }

    /// Before a frame of `kind` from an unknown sender is held: drop the
    /// oldest held unknown-sender frames of the kind until at most
    /// `MAX_HELD_RELAYED_SENDERS - 1` remain (one per sender, as
    /// `release_replaced` leaves them), and note each for the report. Frames
    /// of one kind share a lane, in arrival order, so the first found is the
    /// oldest (`retain_held`).
    fn cap_unknown_senders(
        &mut self,
        kind: Replaced,
        budget: Option<&TxQueueBudget>,
        activity: Option<&TransportTxActivity>,
        drops: &mut AwayDrops,
    ) {
        let mut held = 0usize;
        self.retain_held(|_, bytes| {
            held += usize::from(unknown_of(bytes, kind).is_some());
            true
        });
        let mut excess = (held + 1).saturating_sub(MAX_HELD_RELAYED_SENDERS);
        if excess == 0 {
            return;
        }
        self.retain_held(|priority, bytes| {
            let Some(sender) = unknown_of(bytes, kind).filter(|_| excess > 0) else {
                return true;
            };
            excess -= 1;
            release(budget, activity, priority, bytes);
            drops.note_capped(kind.label(), sender);
            false
        });
    }

    /// Visit every held frame, lane by lane; `keep` false removes it. Each
    /// lane keeps arrival order, and the router gives one data type one
    /// priority, so the frames of one kind sit in one lane in arrival order:
    /// the first of a kind visited is its oldest.
    fn retain_held(&mut self, mut keep: impl FnMut(u8, &[u8]) -> bool) {
        self.ordered.retain(|(p, b)| keep(*p, b));
        self.routing.retain(|(p, b)| keep(*p, b));
        self.receipts.retain(|(p, b)| keep(*p, b));
        self.priorities.retain(|p, q| {
            q.retain(|b| keep(*p, b));
            !q.is_empty()
        });
    }

    /// Packet ids of the operator ABORTs held in the backlog (written on the
    /// peer's return, after their row may have run out of retries): the
    /// operator Abort re-send counts such a write as those boards' copy.
    pub(super) fn held_operator_aborts(&self) -> Vec<u64> {
        let operator = |bytes: &Vec<u8>| {
            matches!(replaced_kind(bytes), Some((Replaced::OperatorAbort, _)))
                .then(|| serialize::unpack_packet(bytes).ok().map(|p| p.packet_id()))
                .flatten()
        };
        self.ordered
            .iter()
            .chain(self.routing.iter())
            .chain(self.receipts.iter())
            .map(|(_, b)| b)
            .chain(self.priorities.values().flatten())
            .filter_map(operator)
            .collect()
    }

    /// Drop the commands already in the backlog (moved while the peer was
    /// there, not yet written), and expire its housekeeping frames: once, on
    /// the first pass of an absence. Everything else keeps its place.
    pub(super) fn drop_queued_commands(
        &mut self,
        budget: Option<&TxQueueBudget>,
        activity: Option<&TransportTxActivity>,
        drops: &mut AwayDrops,
    ) {
        let mut keep = |priority: u8, bytes: &[u8]| {
            if expires_while_away(bytes) {
                release(budget, activity, priority, bytes);
                return false;
            }
            let Some(dropped) = classify(bytes) else {
                return true;
            };
            release(budget, activity, priority, bytes);
            drops.note(dropped);
            false
        };
        self.ordered.retain(|(p, b)| keep(*p, b));
        self.routing.retain(|(p, b)| keep(*p, b));
        self.receipts.retain(|(p, b)| keep(*p, b));
        self.priorities.retain(|p, q| {
            q.retain(|b| keep(*p, b));
            !q.is_empty()
        });
    }
}
