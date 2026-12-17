//! Peer presence for transports that report it (Pico-Fi TCP, the umbilical).
//!
//! While the peer is away the TX workers attempt no writes: every queued frame
//! stays queued and, once the peer is back, drains with the same priority
//! order as before (the generic worker moves the whole channel into its
//! backlog while away and on the first pass back). Producers
//! see no difference: what they enqueue is accepted or refused exactly as
//! before (for example "side owner tracking busy" at the owner cap). One line
//! is logged per change of presence instead of a failed write every retry gap.
//!
//! Operator commands are the exception (`DROPPED_WHILE_AWAY`): the generic
//! worker drops every queued copy while the peer is away and on that first
//! pass back, so a command is never written minutes late when the cable goes
//! back in. ABORT is kept. Each report is one journal line and one operator
//! notification with the count and kinds (`AwayDrops::report`). Nothing
//! changes while the peer is connected. The legacy and RX-priority workers
//! (no side uses them in the station) only hold frames, as before.

use super::*;
use crate::ignition_pair::observer::SideWatcher;

#[derive(Default)]
pub(super) struct PeerLinkWatch {
    connected: Option<bool>,
    changed_at_ms: u64,
}

/// Test record of every logged change, by worker name.
#[cfg(test)]
pub(super) static LOGGED_CHANGES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

fn is_not_connected(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotConnected)
}

impl PeerLinkWatch {
    /// Whether a write may be attempted now. True for transports without a
    /// presence signal. A change to "away" is reported to the side observer
    /// once, as the first failed write used to be.
    pub(super) fn allows_write(
        &mut self,
        worker: &str,
        comms: &dyn CommsDevice,
        observer: &SideWatcher,
    ) -> bool {
        let Some(connected) = comms.peer_connected() else {
            return true;
        };
        if self.observe(worker, connected) && !connected {
            observer.send_error(&std::io::Error::from(std::io::ErrorKind::NotConnected));
        }
        connected
    }

    /// A write refused with "not connected" while the transport now reports
    /// the peer away (it left between the check and the write) is a change of
    /// presence, logged once here; the caller skips its repeated-error log.
    /// Any other failure keeps the caller's rate-limited log. The caller has
    /// already reported the failed write to the observer.
    pub(super) fn absorbs_send_error(
        &mut self,
        worker: &str,
        comms: &dyn CommsDevice,
        error: &(dyn std::error::Error + Send + Sync + 'static),
    ) -> bool {
        if !is_not_connected(error) || comms.peer_connected() != Some(false) {
            return false;
        }
        self.observe(worker, false);
        true
    }

    /// Record the presence; log and return true only when it changed.
    pub(super) fn observe(&mut self, worker: &str, connected: bool) -> bool {
        if self.connected == Some(connected) {
            return false;
        }
        let now_ms = get_current_timestamp_ms();
        let away_s = (self.connected == Some(false))
            .then(|| now_ms.saturating_sub(self.changed_at_ms) / 1000);
        if connected {
            match away_s {
                Some(s) => eprintln!("{worker} peer connected after {s} s away: writes resumed"),
                None => eprintln!("{worker} peer connected: writes enabled"),
            }
        } else {
            eprintln!(
                "{worker} peer not connected: writes paused, queued frames held until it returns"
            );
        }
        self.connected = Some(connected);
        self.changed_at_ms = now_ms;
        #[cfg(test)]
        LOGGED_CHANGES
            .lock()
            .unwrap()
            .push((worker.to_string(), connected));
        true
    }
}

/// One-shot operator commands that are never delivered late. While the peer
/// is away, and on the pass that sees it return, every queued copy of these
/// is dropped instead of being written when the cable goes back in: a valve,
/// actuator or flight command pressed minutes earlier must not act then (VB
/// and AB accept a plain VALVE_COMMAND newer than their abort/recovery
/// cutoff). These are the schema's priority-200 command class plus the DAQ
/// SD retry (240), all addressed actions, not state.
///
/// Never dropped: ABORT (a late Abort still drives toward the safe state),
/// FLIGHT_STATE and the other station network variables (AV_BAY_UNDERGLOW,
/// FLIGHT_BUZZER, DAQ calibrations, inputs, log clock and MCP reference: the
/// latest value, queued in order behind any older one), heartbeats, time
/// sync, receipts, discovery and every other frame. Copies of a command sent
/// over another side (the radio) are untouched: this is per side.
pub(super) const DROPPED_WHILE_AWAY: &[&str] = &[
    "VALVE_COMMAND",
    "ACTUATOR_COMMAND",
    "FLIGHT_COMMAND",
    "AB_FILL_DRIVE_SETTINGS",
    "BOARD_RECOVERY_REQUEST",
    "DAQ_DAC_COMMAND",
    "DAQ_SD_RETRY",
];

/// While the peer stays away, drops are reported at most this often.
pub(super) const AWAY_DROP_REPORT_MS: u64 = 10_000;

/// The command kind of a queued frame that is dropped while the peer is away.
/// Only a CRC-valid canonical frame is ever dropped: a side-transport (SDT)
/// frame may install or use the side's header templates, and removing one
/// would desynchronize the peer's dictionary, so SDT frames are always kept
/// (of the kinds above only DAQ_DAC_COMMAND, which is not reliable, can be
/// templated; the DAQ holds its output for one second without a refresh).
pub(super) fn queued_command_kind(payload: &[u8]) -> Option<&'static str> {
    static KINDS: OnceLock<Vec<(sedsnet::config::DataType, &'static str)>> = OnceLock::new();
    if sedsnet::side_peek::is_side_transport_frame(payload) || is_abort_frame(payload) {
        return None;
    }
    let ty = serialize::peek_frame_info(payload).ok()?.envelope.ty;
    KINDS
        .get_or_init(|| {
            DROPPED_WHILE_AWAY
                .iter()
                .map(|name| (crate::telemetry_schema::data_type(name), *name))
                .collect()
        })
        .iter()
        .find(|(kind, _)| *kind == ty)
        .map(|(_, name)| *name)
}

/// Commands dropped since the last report: copies and distinct packets per
/// kind (end-to-end retries of one command share its packet id).
#[derive(Default)]
pub(super) struct AwayDrops {
    copies: BTreeMap<&'static str, usize>,
    packets: BTreeMap<&'static str, std::collections::BTreeSet<u64>>,
    unidentified: BTreeMap<&'static str, usize>,
    first_at_ms: Option<u64>,
}

/// Test record of every drop report line, by worker name.
#[cfg(test)]
pub(super) static DROP_REPORTS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

impl AwayDrops {
    fn note(&mut self, kind: &'static str, payload: &[u8]) {
        *self.copies.entry(kind).or_default() += 1;
        match serialize::unpack_packet(payload) {
            Ok(packet) => {
                self.packets
                    .entry(kind)
                    .or_default()
                    .insert(packet.packet_id());
            }
            Err(_) => *self.unidentified.entry(kind).or_default() += 1,
        }
        self.first_at_ms
            .get_or_insert_with(get_current_timestamp_ms);
    }

    fn commands(&self, kind: &str) -> usize {
        self.packets.get(kind).map_or(0, |ids| ids.len())
            + self.unidentified.get(kind).copied().unwrap_or(0)
    }

    /// The report line, or None when nothing was dropped.
    pub(super) fn line(&self, worker: &str, returned: bool) -> Option<String> {
        self.first_at_ms?;
        let commands: usize = self.copies.keys().map(|kind| self.commands(kind)).sum();
        let copies: usize = self.copies.values().sum();
        let kinds = self
            .copies
            .keys()
            .map(|kind| format!("{kind} x{}", self.commands(kind)))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if commands == 1 { "command" } else { "commands" };
        let retries = if copies > commands {
            format!(", {copies} copies with retries")
        } else {
            String::new()
        };
        let when = if returned {
            "not sent on its return"
        } else {
            "not sent; the peer is still away"
        };
        Some(format!(
            "{worker} peer away: dropped {commands} queued {noun} ({kinds}{retries}), {when}"
        ))
    }

    /// One journal line and one operator notification for everything dropped
    /// since the last report: on the pass that sees the peer return, or while
    /// it stays away once the oldest unreported drop is AWAY_DROP_REPORT_MS old.
    pub(super) fn report(&mut self, worker: &str, state: &AppState, returned: bool) {
        let Some(first_at_ms) = self.first_at_ms else {
            return;
        };
        if !returned && get_current_timestamp_ms().saturating_sub(first_at_ms) < AWAY_DROP_REPORT_MS
        {
            return;
        }
        let Some(line) = self.line(worker, returned) else {
            return;
        };
        eprintln!("{line}");
        #[cfg(test)]
        DROP_REPORTS
            .lock()
            .unwrap()
            .push((worker.to_string(), line.clone()));
        crate::web::emit_notification_warning(
            state,
            format!("{line}. Check the board state and command again if still wanted."),
        );
        *self = Self::default();
    }
}

impl WireBacklog {
    /// Drop every queued command (see DROPPED_WHILE_AWAY) and release its
    /// owners, as a retired write is released. Everything else keeps its
    /// place, so what remains goes out in the same priority order as before.
    pub(super) fn drop_queued_commands(
        &mut self,
        budget: Option<&TxQueueBudget>,
        activity: Option<&TransportTxActivity>,
        drops: &mut AwayDrops,
    ) {
        let mut keep = |priority: u8, bytes: &[u8]| {
            let Some(kind) = queued_command_kind(bytes) else {
                return true;
            };
            if let Some(budget) = budget {
                budget.complete(priority, bytes);
            }
            if let Some(activity) = activity {
                activity.complete_frame(bytes);
            }
            drops.note(kind, bytes);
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
