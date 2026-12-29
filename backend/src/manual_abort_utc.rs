//! Optional application manual-Stop UTC. Uncertainty always retains legacy authority.
//! The existing SDK clock call may wait on SDK internals; it runs only after
//! retained intent ownership and outside every intent/cache/history/GSE mutex.
use crate::{
    launch_history::ManualUtcKey,
    manual_abort_intent::{Claim, WirePolicy},
    state::AppState,
};
use sedsnet::router::Router;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast};

#[derive(Clone, Copy)]
struct Eligible {
    revision: u64,
    key: ManualUtcKey,
    nonces: [u64; 3],
    router: usize,
    published: Instant,
}
#[derive(Default)]
pub(crate) struct Runtime {
    revision: AtomicU64,
    revoked: AtomicBool,
    reserving: AtomicBool,
    cache: Mutex<Option<Eligible>>,
    pub(crate) wake: Notify,
}
impl Runtime {
    pub(crate) fn reservation_pending(&self) -> bool {
        self.reserving.load(Ordering::Acquire)
    }
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    /// Sticky through failed/cancelled PREPARE; a late writer cannot undo it.
    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        let _ = self
            .revision
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1));
    }
    pub(crate) fn after_completed(&self) {
        // Called only by the actual coordinator AFTER durable publication ack.
        if self
            .revision
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_add(1))
            .is_err()
        {
            self.revoked.store(true, Ordering::Release);
            return;
        }
        self.revoked.store(false, Ordering::Release);
        self.wake.notify_one();
    }
}
fn key(state: &AppState) -> Option<ManualUtcKey> {
    if crate::rrls::is_rrls() || state.operator_admission_barrier.load(Ordering::Acquire) != 0 {
        return None;
    }
    let key = state.launch_history.try_lock().ok()?.manual_utc_key()?;
    (key.generation == state.automatic_generation.load(Ordering::Acquire)).then_some(key)
}
fn eligible(state: &AppState, router: &Router) -> Option<Eligible> {
    let runtime = &state.board_recovery.manual_utc;
    if runtime.is_revoked() || !crate::board_recovery::coordinator::manual_utc_idle(state) {
        return None;
    }
    let cached = (*runtime.cache.try_lock().ok()?)?;
    if cached.revision != runtime.revision.load(Ordering::Acquire)
        || cached.router != router as *const Router as usize
        || cached.published.elapsed() > Duration::from_secs(2)
        || key(state) != Some(cached.key)
        || crate::board_recovery::manual_utc_proof(state, cached.key) != Some(cached.nonces)
    {
        return None;
    }
    Some(cached)
}
/// One epoch's first attempted publication selects actual UTC once. All refused
/// retries reuse the same wire. Renewed epochs cannot inherit an old blocked sample.
#[cfg(test)]
pub(crate) fn publish_claim(
    state: &AppState,
    router: &Router,
    claim: &mut Claim,
) -> sedsnet::TelemetryResult<bool> {
    publish_claim_receipt(state, router, claim).map(|receipt| receipt.is_some())
}

/// Unconstructible outside this module; no receive callback can promote a packet
/// into the locally authorized manual publisher's successful SDK admission.
pub(crate) struct LocalStopAdmission {
    generation: u64,
    epoch: u64,
    wire: WirePolicy,
    router: usize,
    packet_id: u64,
    sender: String,
    timestamp: u64,
}
impl LocalStopAdmission {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
    pub(crate) fn wire(&self) -> WirePolicy {
        self.wire
    }
    /// This station's own original: the primary's, or an RRLS's while its
    /// takeover makes it the AV bay's station (it then writes the Aborted
    /// FLIGHT_STATE itself; RF and PB take an Abort only from that).
    fn is_primary_original(&self, state: &AppState, router: &Router) -> bool {
        let own_station = if crate::rrls::is_rrls() {
            crate::rrls::takeover_active()
                && state.canonical_network_sender_id(&self.sender) == "RRLS"
        } else {
            state.board_from_network_sender(&self.sender)
                == Some(crate::types::Board::GroundStation)
        };
        own_station
            && self.router == router as *const Router as usize
            && state
                .topology_router
                .get()
                .is_some_and(|owner| std::ptr::eq(owner.as_ref(), router))
            && self.timestamp
                == match self.wire {
                    WirePolicy::Untimed(header) => header.ms.max(0) as u64,
                    WirePolicy::KnownUtc(original) => original.ms as u64,
                }
    }
}
/// What a published Abort still has to record. Writing it may wait on a disk.
#[must_use]
pub(crate) struct Published {
    receipt: LocalStopAdmission,
    flush_error: Option<sedsnet::TelemetryError>,
    /// The Aborted FLIGHT_STATE of an Abort this station committed as its own.
    flight_state: Option<anyhow::Result<Option<sedsnet::packet::Packet>>>,
}
/// Only the independent LOCAL publisher uses this entry. The Claim stays alive
/// through commit/observations, so reset must wait for the real publisher owner.
///
/// Nothing here waits for a disk, a log, or a lock that is held across either:
/// the ABORT and the Aborted FLIGHT_STATE (RF's and PB's only Abort) leave,
/// and the station is Aborted, whatever else the station is waiting for.
/// An operator Abort as it went out: its packet id and, when SEDSnet
/// tracked it, the owners it froze (read right after the transmit).
pub(crate) struct PressSent {
    pub(crate) packet_id: u64,
    pub(crate) owners: Option<Vec<u64>>,
}

pub(crate) fn publish_local_claim_unrecorded(
    state: &Arc<AppState>,
    router: &Router,
    claim: &mut Claim,
    published: impl FnOnce(&Claim, &PressSent),
) -> sedsnet::TelemetryResult<Option<Published>> {
    let Some(receipt) = publish_claim_receipt(state, router, claim)? else {
        return Ok(None);
    };
    // Transmit only: received packets are the router worker's, and their
    // handlers wait on station state.
    let flush_error = crate::telemetry_task::dispatch_abort_tx(router).err();
    // Its owners as SEDSnet froze them, read right after the transmit and
    // before any acknowledgement can be taken in (the router worker takes
    // them in): a board that acknowledges at once is still seen leaving.
    let sent = PressSent {
        packet_id: receipt.packet_id,
        owners: router
            .export_reliable_pending_stats()
            .iter()
            .find(|row| row.packet_id == receipt.packet_id)
            .map(|row| row.pending_destinations.clone()),
    };
    let committed = receipt.is_primary_original(state, router)
        && crate::gse::commit_local_manual_stop(state, claim, &receipt);
    published(claim, &sent);
    let flight_state = committed.then(|| state.publish_local_manual_stop(router));
    if committed {
        let _ = crate::telemetry_task::dispatch_abort_tx(router);
        state.show_local_manual_stop();
    }
    Ok(Some(Published {
        receipt,
        flush_error,
        flight_state,
    }))
}
impl Published {
    /// Everything the station keeps or shows of this Abort.
    pub(crate) fn record(self, state: &Arc<AppState>) {
        if let Some(error) = self.flush_error {
            eprintln!("Manual Abort priority tx: {error:?}");
        }
        if let Some(flight_state) = self.flight_state {
            state.record_local_manual_stop(flight_state);
            log::debug!(
                "local Manual Stop host admission packet={} epoch={} source_utc={}",
                self.receipt.packet_id,
                self.receipt.epoch,
                self.receipt.timestamp
            );
        }
    }
}
#[cfg(test)]
pub(crate) fn publish_local_claim(
    state: &Arc<AppState>,
    router: &Router,
    claim: &mut Claim,
) -> sedsnet::TelemetryResult<bool> {
    let Some(published) = publish_local_claim_unrecorded(state, router, claim, |_, _| {})? else {
        return Ok(false);
    };
    published.record(state);
    Ok(true)
}
fn publish_claim_receipt(
    state: &AppState,
    router: &Router,
    claim: &mut Claim,
) -> sedsnet::TelemetryResult<Option<LocalStopAdmission>> {
    let generation = crate::gse::automatic_generation(state);
    let wire = if let Some(wire) = claim.frozen_wire() {
        // A copy of this press: the very wire (and header stamp) it was
        // first frozen with.
        wire
    } else {
        let proposed = if let Some(WirePolicy::Untimed(_)) = claim.wire() {
            // A secondary-origin Stop: untimed from its request on.
            WirePolicy::UNTIMED
        } else if let Some(before) = eligible(state, router) {
            // No new application lock is held over this existing SDK API.
            let sample = crate::system_clock::required_control_network_stamp(router).ok();
            let after = eligible(state, router);
            match (sample, after) {
                (Some(original), Some(after))
                    if before.revision == after.revision
                        && before.key == after.key
                        && original > after.key.boundary
                        && original <= after.key.ceiling
                        && original.ms > 0 =>
                {
                    WirePolicy::KnownUtc(original)
                }
                _ => WirePolicy::UNTIMED,
            }
        } else {
            WirePolicy::UNTIMED
        };
        // Sampled outside every intent lock, as the known original above.
        let header = match proposed {
            WirePolicy::Untimed(_) => untimed_header_sample(state, router),
            WirePolicy::KnownUtc(_) => None,
        };
        let Some(wire) = claim.freeze_wire(proposed, header) else {
            return Ok(None);
        };
        wire
    };
    let (packet_id, sender, timestamp) =
        crate::telemetry_task::queue_manual_abort_wire_receipted(router, wire)?;
    Ok(Some(LocalStopAdmission {
        generation,
        epoch: claim.epoch(),
        wire,
        router: router as *const Router as usize,
        packet_id,
        sender,
        timestamp,
    }))
}
/// The network stamp an untimed press's ABORT header may carry, read now
/// (A20: the boards key an untimed ABORT on its header stamp and retire a
/// copy stamped before a completed Reset, `source < floor`). `None` (the
/// header stays 0, which every board acts on in full) unless the stamp is
/// provably newer than every Reset a board can hold as its floor:
///
/// - network UTC with its epoch, read together, on a node whose time base is
///   not behind the network's (`newest_seen_epoch`); epochs only grow and a
///   node never steps back inside one, so on this station's clock it is
///   newer than every Reset this process stamped before;
/// - on a primary, newer than the Reset boundary its healthy journal
///   retains (a restart may come back on a host clock that went back);
/// - on an RRLS, which issues no Reset, only while it follows the network's
///   time (synced, not leading, not holding): its stamps are then in the
///   station's time base, whose Resets it is judged against.
///
/// Never waits: a busy journal gives `None`.
pub(crate) fn untimed_header_sample(
    state: &AppState,
    router: &Router,
) -> Option<crate::network_stamp::Stamp> {
    let stamp = crate::system_clock::required_control_network_stamp(router).ok()?;
    let rrls = crate::rrls::is_rrls();
    if !time_base_keys(&router.timesync_status()?, stamp, rrls) {
        return None;
    }
    if rrls {
        return Some(stamp);
    }
    let history = state.launch_history.try_lock().ok()?;
    // A journal that cannot be trusted proves nothing (the same health the
    // recovery boundary admission needs, `retained_boundary`).
    history.retained_manual_utc_ceiling().ok()?;
    let retained = history.recovery_pending_ref().map(|marker| marker.origin());
    retained
        .is_none_or(|boundary| stamp > boundary)
        .then_some(stamp)
}
/// Whether `stamp`, read on a router in `status`, is in the network's time
/// base: UTC, read in the router's current epoch, which is not behind any
/// epoch heard; on an RRLS also only while it follows (synced, neither
/// leading nor holding).
fn time_base_keys(
    status: &sedsnet::timesync::TimeSyncStatus,
    stamp: crate::network_stamp::Stamp,
    rrls: bool,
) -> bool {
    stamp.ms >= crate::network_stamp::UTC_2020_MS
        && status.epoch == stamp.epoch
        && status.newest_seen_epoch <= status.epoch
        && (!rrls || (!status.is_reference && !status.holding && status.state.is_synced()))
}
struct Reservation(Arc<AppState>);
impl Drop for Reservation {
    fn drop(&mut self) {
        self.0
            .board_recovery
            .manual_utc
            .reserving
            .store(false, Ordering::Release);
    }
}
pub(crate) async fn refresh(state: &Arc<AppState>, router: &Arc<Router>) {
    let runtime = &state.board_recovery.manual_utc;
    if runtime.is_revoked() || !crate::board_recovery::coordinator::manual_utc_idle(state) {
        return;
    }
    let revision = runtime.revision.load(Ordering::Acquire);
    let Some(original_key) = key(state) else {
        return;
    };
    let Some(nonces) = crate::board_recovery::manual_utc_proof(state, original_key) else {
        return;
    };
    if !crate::board_recovery::manual_utc_endpoints(state, router) {
        return;
    }
    if runtime
        .reserving
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let reservation = Reservation(state.clone());
    let generation = state.automatic_generation.load(Ordering::Acquire);
    let Some(claim) = crate::gse::claim_operator_dispatch(state, generation) else {
        return;
    };
    // A ceiling is an upper bound, NEVER an occurrence/packet timestamp.
    let Some(ceiling) = crate::system_clock::required_control_network_stamp(router)
        .ok()
        .map(|actual| {
            crate::network_stamp::Stamp::new(actual.epoch, actual.ms.saturating_add(2000))
        })
    else {
        return;
    };
    if runtime.is_revoked() || runtime.revision.load(Ordering::Acquire) != revision {
        return;
    }
    let receipt = {
        let mut history = state.launch_history.lock().unwrap();
        match history.reserve_manual_utc_ceiling(original_key, ceiling) {
            Ok(receipt) => receipt,
            Err(_) => return,
        }
    };
    let expected = receipt.key();
    // Owned async service retains the operator claim throughout real wait/readback.
    if !matches!(
        tokio::task::spawn_blocking(move || {
            let _reservation = reservation;
            let _claim = claim;
            receipt.wait_and_verify()
        })
        .await,
        Ok(Ok(()))
    ) {
        return;
    }
    if runtime.is_revoked()
        || runtime.revision.load(Ordering::Acquire) != revision
        || !crate::board_recovery::coordinator::manual_utc_idle(state)
        || key(state) != Some(expected)
        || crate::board_recovery::manual_utc_proof(state, expected) != Some(nonces)
    {
        return;
    }
    *runtime.cache.lock().unwrap() = Some(Eligible {
        revision,
        key: expected,
        nonces,
        router: Arc::as_ptr(router) as usize,
        published: Instant::now(),
    });
}
/// Existing dedicated QUERY completion only wakes this single bounded service;
/// ingress never writes disk or starts unbounded detached reservation tasks.
pub(crate) async fn service(
    state: Arc<AppState>,
    router: Arc<Router>,
    mut shutdown: broadcast::Receiver<()>,
) {
    loop {
        tokio::select! {biased;_ = shutdown.recv()=>return,_ = state.board_recovery.manual_utc.wake.notified()=>{}}
        refresh(&state, &router).await;
    }
}
/// Revoke before making a challenge. A cancelled waiter never resumes renewal.
/// Waiting/refusal here does not delay or suppress independent manual Stop.
pub(crate) async fn before_prepare(state: &Arc<AppState>) -> Result<(), &'static str> {
    let runtime = &state.board_recovery.manual_utc;
    runtime.revoke();
    let start = Instant::now();
    loop {
        // The ceiling clears when network UTC passes it; a slowed simulator
        // bay advances network UTC slower than wall time (simulator builds only).
        if start.elapsed() > crate::sim_freshness::wall(Duration::from_secs(5)) {
            return Err(
                "Manual UTC ceiling/prefix pending or clock rolled back; wait and prepare a new intent",
            );
        }
        if !runtime.reservation_pending() {
            let settled = state
                .launch_history
                .lock()
                .unwrap()
                .manual_writer_settled()
                .map_err(|_| "Manual UTC writer ownership unknown")?;
            if !settled {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            let bound = match retained_bound(state) {
                Ok(bound) => bound,
                // A busy owner is not a refusal: look again.
                Err(message) if message.ends_with("busy") => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
                Err(message) => return Err(message),
            };
            let router = state.topology_router.get().ok_or("Router unavailable")?;
            // Ordered as network stamps: after a step back the network clock
            // (in a newer epoch) is past every retained mark at once.
            let actual = crate::system_clock::required_control_network_stamp(router)
                .map_err(|_| "Network UTC unavailable")?;
            if actual > bound {
                return Ok(());
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
pub(crate) fn retained_bound(
    state: &AppState,
) -> Result<crate::network_stamp::Stamp, &'static str> {
    let ceiling = state
        .launch_history
        .try_lock()
        .map_err(|_| "Manual UTC journal busy")?
        .retained_manual_utc_ceiling()
        .map_err(|_| "Manual UTC journal unavailable")?;
    let attempted = state
        .manual_abort_intent
        .try_known_highwater()
        .ok_or("Manual Stop owner busy")?;
    Ok(ceiling.max(attempted))
}

#[cfg(test)]
mod local_stop_sdk_tests {
    include!("local_stop_sdk_tests.rs");
}
#[cfg(test)]
mod rrls_takeover_abort_tests {
    include!("rrls_takeover_abort_tests.rs");
}
#[cfg(test)]
mod untimed_abort_stamp_tests {
    include!("untimed_abort_stamp_tests.rs");
}
