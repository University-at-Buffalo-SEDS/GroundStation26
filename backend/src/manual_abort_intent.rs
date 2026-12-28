//! Retained manual stop intent, independent of ordinary command/recording queues.
//! Acceptance transfers ownership to the SDK, not proof of physical actuation.
//! The reset supervisor must also wait for SDK and transport ownership to retire.
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};

/// Immutable application bytes and original UTC for one retained manual epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WirePolicy {
    Untimed,
    /// The original network stamp (epoch, timestamp) of the Stop.
    KnownUtc(crate::network_stamp::Stamp),
}

#[derive(Default)]
struct Pending {
    epoch: u64,
    pending: bool,
    publishing: Option<u64>,
    renewed_during_claim: bool,
    /// Published Aborts whose station records are still being written. They
    /// keep every admission fenced as a pending Abort does, and never keep a
    /// new Abort from being published.
    recording: usize,
    wire: Option<WirePolicy>,
    attempted_known_highwater: crate::network_stamp::Stamp,
    /// The epoch of the last station-generated Abort (`request_automatic`),
    /// if no newer request came after it.
    automatic_epoch: Option<u64>,
}
#[derive(Default)]
pub(crate) struct ManualAbortIntent {
    state: Mutex<Pending>,
    wake: Notify,
    /// `Pending::epoch` for readers that must not wait (`launch_lock`).
    presses: std::sync::atomic::AtomicU64,
}
impl ManualAbortIntent {
    /// Caller has already authorized this operator. Even epoch exhaustion must
    /// retain Stop; a supervisor must refuse reset when epoch == u64::MAX.
    pub(crate) fn request(&self) -> u64 {
        self.request_with_wire(None)
    }
    /// A Stop the station raises itself (the Launch only partly delivered):
    /// sent exactly as `request`, but not an operator press, so once PILOT
    /// is open it gets no further copy (crate::manual_abort_resend). A newer
    /// request of any kind supersedes the tag.
    pub(crate) fn request_automatic(&self) -> u64 {
        self.request_tagged(None, true)
    }
    /// Whether `epoch` is a station-generated Stop (`request_automatic`).
    pub(crate) fn is_automatic(&self, epoch: u64) -> bool {
        self.state.lock().unwrap().automatic_epoch == Some(epoch)
    }
    /// Test-only: request Stop on another thread while the caller keeps some
    /// contender parked (a held SDK clock or Core). A Stop that waited behind
    /// that contender never returns, because the contender is only released
    /// after this call; so returning at all proves the request did not wait,
    /// with no wall-clock budget a loaded host could overrun.
    #[cfg(test)]
    pub(crate) fn request_while_contended(self: &Arc<Self>) -> u64 {
        let intent = self.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(intent.request());
        });
        rx.recv_timeout(Duration::from_secs(60))
            .expect("Stop request waited behind the parked contender")
    }
    /// Secondary-origin Stop has no proven original UTC at this primary.
    /// Freeze legacy for this newly accepted epoch before any publisher runs.
    pub(crate) fn request_untimed(&self) -> u64 {
        self.request_with_wire(Some(WirePolicy::Untimed))
    }
    fn request_with_wire(&self, wire: Option<WirePolicy>) -> u64 {
        self.request_tagged(wire, false)
    }
    /// Tagged under the same lock as the epoch, before the publisher wakes.
    fn request_tagged(&self, wire: Option<WirePolicy>, automatic: bool) -> u64 {
        // A radio test that rejects the direct AV-bay link decides first how
        // this Abort leaves (lifted now when silent; radio_reject_test).
        crate::radio_reject_test::note_operator_abort();
        // A radio statistics read (modem command mode) gives the radio back
        // at once (comms::radio_link_stats).
        crate::comms::radio_link_stats::note_abort_requested();
        let epoch = {
            let mut state = self.state.lock().unwrap();
            state.epoch = state.epoch.saturating_add(1);
            self.presses
                .store(state.epoch, std::sync::atomic::Ordering::SeqCst);
            state.pending = true;
            state.wire = wire;
            state.automatic_epoch = automatic.then_some(state.epoch);
            state.renewed_during_claim |= state.publishing.is_some();
            state.epoch
        };
        self.wake.notify_one();
        epoch
    }
    pub(crate) fn try_known_highwater(&self) -> Option<crate::network_stamp::Stamp> {
        self.state
            .try_lock()
            .ok()
            .map(|state| state.attempted_known_highwater)
    }
    pub(crate) fn epoch(&self) -> u64 {
        self.state.lock().unwrap().epoch
    }
    /// The ABORT requests so far (`epoch`). Takes no lock.
    pub(crate) fn presses(&self) -> u64 {
        self.presses.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub(crate) fn pending_epoch(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        (state.pending || state.recording != 0).then_some(state.epoch)
    }
    /// Final launch linearization only. `admit` may enqueue prebuilt SDK
    /// packets; it must never flush, await, log, or take GSE/journal/DB locks.
    pub(crate) fn admit_if_unchanged<T>(&self, epoch: u64, admit: impl FnOnce() -> T) -> Option<T> {
        let state = self.state.lock().unwrap();
        if epoch == u64::MAX
            || state.epoch == u64::MAX
            || state.epoch != epoch
            || state.pending
            || state.recording != 0
            || state.publishing.is_some()
        {
            return None;
        }
        Some(admit())
    }
    /// Static relief directions may coexist with an already retained Stop.
    /// A newer Stop still invalidates the original request. No IO in `admit`.
    pub(crate) fn admit_safe_if_epoch_unchanged<T>(
        &self,
        epoch: u64,
        admit: impl FnOnce() -> T,
    ) -> Option<T> {
        let state = self.state.lock().unwrap();
        if epoch == u64::MAX || state.epoch != epoch {
            return None;
        }
        Some(admit())
    }
    #[cfg(test)]
    pub(crate) fn exhaust_epoch_for_test(&self) {
        let mut state = self.state.lock().unwrap();
        assert!(!state.pending && state.publishing.is_none());
        state.epoch = u64::MAX;
        self.presses
            .store(u64::MAX, std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn try_claim(self: &Arc<Self>) -> Option<Claim> {
        let mut state = self.state.lock().unwrap();
        if !state.pending || state.publishing.is_some() {
            return None;
        }
        let epoch = state.epoch;
        state.publishing = Some(epoch);
        state.renewed_during_claim = false;
        Some(Claim {
            owner: self.clone(),
            epoch,
            wire: state.wire,
            accepted: false,
        })
    }
}

pub(crate) struct Claim {
    owner: Arc<ManualAbortIntent>,
    epoch: u64,
    wire: Option<WirePolicy>,
    accepted: bool,
}
impl Claim {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
    pub(crate) fn wire(&self) -> Option<WirePolicy> {
        self.wire
    }
    /// Sampling happens BEFORE this short owner operation, never under its mutex.
    /// A renewed epoch invalidates an unselected old claim rather than borrowing
    /// its later sample for the new intent. A refused same epoch retains its wire.
    pub(crate) fn freeze_wire(&mut self, proposed: WirePolicy) -> Option<WirePolicy> {
        let mut state = self.owner.state.lock().unwrap();
        if state.epoch != self.epoch || state.renewed_during_claim {
            return None;
        }
        let proposed = if self.epoch == u64::MAX
            || matches!(proposed, WirePolicy::KnownUtc(stamp) if stamp.ms <= 0 || stamp.ms as u64 == u64::MAX)
        {
            WirePolicy::Untimed
        } else {
            proposed
        };
        let wire = *state.wire.get_or_insert(proposed);
        if let WirePolicy::KnownUtc(original) = wire {
            // Cover attempted ownership before the SDK call, including uncertain refusal.
            state.attempted_known_highwater = state.attempted_known_highwater.max(original);
        }
        self.wire = Some(wire);
        Some(wire)
    }
    /// Pure RAM finalizer for the very same still-publishing local intent.
    /// Caller owns DISPATCH first; never acquire DISPATCH inside this closure.
    pub(crate) fn with_current_publication<T>(
        &self,
        expected_owner: &Arc<ManualAbortIntent>,
        wire: WirePolicy,
        apply: impl FnOnce() -> T,
    ) -> Option<T> {
        if !Arc::ptr_eq(&self.owner, expected_owner) {
            return None;
        }
        let state = self.owner.state.lock().unwrap();
        if self.epoch == u64::MAX
            || state.epoch != self.epoch
            || state.publishing != Some(self.epoch)
            || !state.pending
            || state.renewed_during_claim
            || state.wire != Some(wire)
            || self.wire != Some(wire)
        {
            return None;
        }
        Some(apply())
    }
    /// Call only after SDK admission succeeds. A newer request remains pending.
    pub(crate) fn accepted(mut self) {
        self.accepted = true;
    }
    /// `accepted`, for an Abort whose station records are written after this
    /// claim is released: they may wait on a disk, the next Abort must not.
    pub(crate) fn accepted_recording_later(self) -> Recording {
        self.owner.state.lock().unwrap().recording += 1;
        let recording = Recording(self.owner.clone());
        self.accepted();
        recording
    }
}
/// An Abort published and not yet fully recorded by this station.
pub(crate) struct Recording(Arc<ManualAbortIntent>);
impl Drop for Recording {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().recording -= 1;
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        {
            let mut state = self.owner.state.lock().unwrap();
            debug_assert_eq!(state.publishing, Some(self.epoch));
            state.publishing = None;
            if self.accepted && state.epoch == self.epoch && !state.renewed_during_claim {
                state.pending = false;
            }
        }
        self.owner.wake.notify_one();
    }
}

/// Spawn separately from the ordinary command worker. `admit` must transfer
/// to SDK ownership before optional UI/database/GSE bookkeeping; it executes
/// without an intent mutex held. False means no ownership transfer occurred.
#[cfg(test)]
pub(crate) async fn service(
    intent: Arc<ManualAbortIntent>,
    shutdown: broadcast::Receiver<()>,
    mut admit: impl FnMut(u64) -> bool,
) {
    service_with_claim(intent, shutdown, move |claim| admit(claim.epoch())).await
}

#[cfg(test)]
pub(crate) async fn service_with_claim(
    intent: Arc<ManualAbortIntent>,
    shutdown: broadcast::Receiver<()>,
    mut admit: impl FnMut(&mut Claim) -> bool,
) {
    service_recording(
        intent,
        shutdown,
        move |claim| admit(claim).then_some(()),
        |(), _| {},
    )
    .await
}

/// `admit` returns what is left to record once the SDK owns the Abort;
/// `record` takes it, with the fence it keeps, off this publisher.
pub(crate) async fn service_recording<T>(
    intent: Arc<ManualAbortIntent>,
    mut shutdown: broadcast::Receiver<()>,
    mut admit: impl FnMut(&mut Claim) -> Option<T>,
    mut record: impl FnMut(T, Recording),
) {
    loop {
        match shutdown.try_recv() {
            Err(broadcast::error::TryRecvError::Empty) => {}
            _ => return,
        }
        if let Some(mut claim) = intent.try_claim() {
            if let Some(left) = admit(&mut claim) {
                record(left, claim.accepted_recording_later());
            } else {
                drop(claim);
                // A refused queue cannot erase Stop or create a busy retry loop.
                tokio::select! {
                    biased;
                    _ = shutdown.recv() => return,
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = shutdown.recv() => return,
                _ = intent.wake.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn known_wire_and_attempted_highwater_survive_refusal_but_not_epoch_renewal() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let mut first = intent.try_claim().unwrap();
        assert_eq!(
            first.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            ))),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert_eq!(
            intent.try_known_highwater(),
            Some(crate::network_stamp::Stamp::raw(1234))
        );
        drop(first); // SDK did not accept ownership.
        let mut retry = intent.try_claim().unwrap();
        assert_eq!(
            retry.wire(),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert_eq!(
            retry.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                9999 as i64
            ))),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert!(intent.admit_if_unchanged(1, || ()).is_none());
        intent.request();
        assert_eq!(
            retry.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                8888 as i64
            ))),
            None
        );
        retry.accepted();
        let mut renewed = intent.try_claim().unwrap();
        assert_eq!(renewed.wire(), None);
        assert_eq!(
            renewed.freeze_wire(WirePolicy::Untimed),
            Some(WirePolicy::Untimed)
        );
        renewed.accepted();
        assert_eq!(
            intent.try_known_highwater(),
            Some(crate::network_stamp::Stamp::raw(1234))
        );
        assert!(intent.admit_if_unchanged(2, || ()).is_some());
    }

    #[test]
    fn an_abort_still_being_recorded_fences_admission_and_delays_no_other_abort() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let recording = intent.try_claim().unwrap().accepted_recording_later();
        assert_eq!(
            intent.pending_epoch(),
            Some(1),
            "not settled until it is recorded"
        );
        assert!(intent.admit_if_unchanged(1, || ()).is_none());
        // The next press is published while the first is still being recorded.
        intent.request();
        let second = intent
            .try_claim()
            .expect("the recorder holds no publisher")
            .accepted_recording_later();
        drop(recording);
        assert!(intent.admit_if_unchanged(2, || ()).is_none());
        drop(second);
        assert_eq!(intent.pending_epoch(), None);
        assert!(intent.admit_if_unchanged(2, || ()).is_some());
    }

    #[test]
    fn legacy_selection_never_upgrades_and_ambiguous_known_samples_are_untimed() {
        for invalid in [0, u64::MAX] {
            let intent = Arc::new(ManualAbortIntent::default());
            intent.request();
            let mut first = intent.try_claim().unwrap();
            assert_eq!(
                first.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                    invalid as i64
                ))),
                Some(WirePolicy::Untimed)
            );
            drop(first);
            let mut retry = intent.try_claim().unwrap();
            assert_eq!(
                retry.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                    42 as i64
                ))),
                Some(WirePolicy::Untimed)
            );
            assert_eq!(
                intent.try_known_highwater(),
                Some(crate::network_stamp::Stamp::raw(0))
            );
        }
    }

    #[test]
    fn proxied_untimed_renewal_cannot_inherit_or_be_overwritten_by_old_known_claim() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let mut old = intent.try_claim().unwrap();
        assert_eq!(
            old.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            ))),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert_eq!(intent.request_untimed(), 2);
        assert_eq!(
            old.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                9999 as i64
            ))),
            None
        );
        old.accepted();
        let mut proxy = intent.try_claim().unwrap();
        assert_eq!(proxy.wire(), Some(WirePolicy::Untimed));
        assert_eq!(
            proxy.freeze_wire(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                9999 as i64
            ))),
            Some(WirePolicy::Untimed)
        );
        proxy.accepted();
        assert_eq!(
            intent.try_known_highwater(),
            Some(crate::network_stamp::Stamp::raw(1234))
        );
        assert_eq!(intent.request(), 3);
        let fresh = intent.try_claim().unwrap();
        assert_eq!(fresh.wire(), None);
    }

    #[test]
    fn admission_failure_and_newer_request_are_not_erased() {
        let intent = Arc::new(ManualAbortIntent::default());
        assert_eq!(intent.request(), 1);
        let first = intent.try_claim().unwrap();
        assert!(intent.try_claim().is_none());
        drop(first);
        assert_eq!(intent.pending_epoch(), Some(1));
        let retry = intent.try_claim().unwrap();
        assert_eq!(intent.request(), 2);
        retry.accepted();
        assert_eq!(intent.pending_epoch(), Some(2));
        intent.try_claim().unwrap().accepted();
        assert_eq!(intent.pending_epoch(), None);
        assert_eq!(intent.epoch(), 2);
    }

    #[test]
    fn exhausted_epoch_preserves_stop_and_remains_unresettable() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.state.lock().unwrap().epoch = u64::MAX;
        assert_eq!(intent.request(), u64::MAX);
        assert_eq!(intent.pending_epoch(), Some(u64::MAX));
        let first = intent.try_claim().unwrap();
        intent.request();
        first.accepted();
        assert_eq!(
            intent.pending_epoch(),
            Some(u64::MAX),
            "saturation cannot hide a new Stop"
        );
        intent.try_claim().unwrap().accepted();
        assert_eq!(intent.pending_epoch(), None);
        assert_eq!(intent.epoch(), u64::MAX);
    }

    // Paused clock: the publisher's 5 ms retry sleeps and this test's waits
    // are virtual, so host load cannot outlast them.
    #[tokio::test(start_paused = true)]
    async fn independent_publisher_retries_without_holding_state_or_ordinary_queue() {
        let intent = Arc::new(ManualAbortIntent::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let (stop, shutdown) = broadcast::channel(1);
        let (accepted, got) = tokio::sync::oneshot::channel();
        let task_intent = intent.clone();
        let inspect = intent.clone();
        let observed = calls.clone();
        // An unrelated full command channel is never read by this publisher.
        let (ordinary, mut rx) = tokio::sync::mpsc::channel(1);
        ordinary.send("blocked ordinary command").await.unwrap();
        let task = tokio::spawn(async move {
            let mut accepted = Some(accepted);
            service(task_intent, shutdown, move |epoch| {
                assert!(inspect.state.try_lock().is_ok());
                assert_eq!(epoch, 1);
                if observed.fetch_add(1, Ordering::SeqCst) < 2 {
                    return false;
                }
                let _ = accepted.take().unwrap().send(());
                true
            })
            .await;
        });
        intent.request();
        tokio::time::timeout(Duration::from_secs(1), got)
            .await
            .unwrap()
            .unwrap();
        // The publisher signals from inside `admit`, before its claim is
        // accepted and dropped: wait for that on the (paused) clock.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while intent.pending_epoch().is_some() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(intent.pending_epoch(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(rx.try_recv().unwrap(), "blocked ordinary command");
        stop.send(()).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_does_not_drop_an_unaccepted_stop() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let (stop, shutdown) = broadcast::channel(1);
        stop.send(()).unwrap();
        service(intent.clone(), shutdown, |_| panic!("already stopped")).await;
        assert_eq!(intent.pending_epoch(), Some(1));
    }
}
