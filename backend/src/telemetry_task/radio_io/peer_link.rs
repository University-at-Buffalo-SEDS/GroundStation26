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
//! Commands are the exception: the generic worker drops the commands queued
//! while the peer is away (`away_drops`). The legacy and RX-priority workers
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
