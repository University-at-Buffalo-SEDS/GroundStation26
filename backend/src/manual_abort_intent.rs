//! Retained manual stop intent, independent of ordinary command/recording queues.
//! Acceptance transfers ownership to the SDK, not proof of physical actuation.
//! The reset supervisor must also wait for SDK and transport ownership to retire.
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};

/// Immutable application bytes and original UTC for one retained manual epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WirePolicy {
    /// No proven original UTC (the untimed marker). The stamp is the one its
    /// frame header carries: taken once, when this press's wire is first
    /// frozen, and the same on every copy of the press (A20: the boards key
    /// an untimed ABORT on its header stamp, so a re-delivered copy is
    /// matched and one stamped before a completed Reset is retired). The
    /// default stamp (0) keys nothing: the boards act on it in full.
    Untimed(crate::network_stamp::Stamp),
    /// The original network stamp (epoch, timestamp) of the Stop.
    KnownUtc(crate::network_stamp::Stamp),
}
impl WirePolicy {
    /// Untimed with no header stamp (0): what a secondary-origin Stop
    /// requests before its first freeze, and what is sent when no stamp
    /// can be proven newer than every Reset (`next_untimed_header`).
    pub(crate) const UNTIMED: WirePolicy =
        WirePolicy::Untimed(crate::network_stamp::Stamp::new(0, 0));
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
    /// `wire` was frozen for this epoch (`Claim::freeze_wire`). A
    /// secondary-origin Stop's preset untimed wire is not frozen yet: its
    /// header stamp is taken at its first freeze.
    frozen: bool,
    attempted_known_highwater: crate::network_stamp::Stamp,
    /// The newest header stamp given to an untimed press. Every new press's
    /// stamp is strictly newer than it and than every known original
    /// attempted, so two presses never share a stamp (one would be taken
    /// for a copy of the other).
    untimed_header_highwater: crate::network_stamp::Stamp,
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
        self.request_with_wire(Some(WirePolicy::UNTIMED))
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
            state.frozen = false;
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
            frozen: state.frozen,
            accepted: false,
        })
    }
}

/// What an untimed press's header may be stamped with, read outside every
/// intent lock (`manual_abort_utc::untimed_header_sample`): network UTC
/// `sample`, provably newer than the Reset floor the boards hold, and the
/// journal's durable manual UTC `ceiling`, which every later Reset boundary
/// is chosen above. A header past `ceiling` is not stamped (0), so a Reset
/// issued after a restart on a clock that went back still lands above every
/// header this station sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UntimedHeader {
    pub(crate) sample: crate::network_stamp::Stamp,
    pub(crate) ceiling: crate::network_stamp::Stamp,
}

/// The header stamp of a newly frozen untimed press: `sample` when it is
/// network UTC, made strictly newer than every stamp an earlier press of
/// this station got (untimed headers and attempted known originals) by
/// moving it 1 ms past the newest in that stamp's epoch. Only ever later
/// than the sample: a later stamp is never retired by a board where the
/// sample would act. No sample, one below UTC, or a header past the
/// retained ceiling: 0, which every board acts on in full, as before.
fn next_untimed_header(
    state: &mut Pending,
    header: Option<UntimedHeader>,
) -> crate::network_stamp::Stamp {
    let Some(UntimedHeader { sample, ceiling }) = header.filter(|h| {
        h.sample.ms >= crate::network_stamp::UTC_2020_MS
            && h.sample.ms < crate::network_stamp::MAX_KEYED_MS
    }) else {
        return crate::network_stamp::Stamp::default();
    };
    let newest = state
        .untimed_header_highwater
        .max(state.attempted_known_highwater);
    let header = if sample > newest { sample } else { newest + 1 };
    if header.ms >= crate::network_stamp::MAX_KEYED_MS || header > ceiling {
        return crate::network_stamp::Stamp::default();
    }
    state.untimed_header_highwater = header;
    header
}

pub(crate) struct Claim {
    owner: Arc<ManualAbortIntent>,
    epoch: u64,
    wire: Option<WirePolicy>,
    frozen: bool,
    accepted: bool,
}
impl Claim {
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
    pub(crate) fn wire(&self) -> Option<WirePolicy> {
        self.wire
    }
    /// The wire this epoch was already frozen with when claimed (or by this
    /// claim), if any: every later publication of the press reuses it
    /// unchanged. A preset untimed wire not frozen yet is not returned.
    pub(crate) fn frozen_wire(&self) -> Option<WirePolicy> {
        self.frozen.then_some(self.wire).flatten()
    }
    /// Sampling happens BEFORE this short owner operation, never under its mutex.
    /// A renewed epoch invalidates an unselected old claim rather than borrowing
    /// its later sample for the new intent. A refused same epoch retains its wire.
    ///
    /// `header` is what an untimed wire's frame header may be stamped with
    /// (`manual_abort_utc::untimed_header_sample`; `None`: nothing
    /// provable, header 0). It is used only at this epoch's first freeze, made
    /// strictly newer than every stamp an earlier press got; later freezes
    /// of the same epoch return the frozen wire, its stamp unchanged.
    pub(crate) fn freeze_wire(
        &mut self,
        proposed: WirePolicy,
        header: Option<UntimedHeader>,
    ) -> Option<WirePolicy> {
        let mut state = self.owner.state.lock().unwrap();
        if state.epoch != self.epoch || state.renewed_during_claim {
            return None;
        }
        let wire = if state.frozen
            && let Some(wire) = state.wire
        {
            wire
        } else {
            let proposed = match proposed {
                WirePolicy::KnownUtc(stamp)
                    if self.epoch == u64::MAX
                        || stamp.ms <= 0
                        || stamp.ms as u64 == u64::MAX
                        // Never the stamp of an earlier press.
                        || stamp <= state.untimed_header_highwater =>
                {
                    WirePolicy::UNTIMED
                }
                other => other,
            };
            // A secondary-origin Stop's preset untimed wire wins.
            let wire = match state.wire.unwrap_or(proposed) {
                WirePolicy::Untimed(_) => {
                    WirePolicy::Untimed(next_untimed_header(&mut state, header))
                }
                known => known,
            };
            state.wire = Some(wire);
            state.frozen = true;
            wire
        };
        if let WirePolicy::KnownUtc(original) = wire {
            // Cover attempted ownership before the SDK call, including uncertain refusal.
            state.attempted_known_highwater = state.attempted_known_highwater.max(original);
        }
        self.wire = Some(wire);
        self.frozen = true;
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
            first.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(1234 as i64)),
                None
            ),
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
            retry.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(9999 as i64)),
                None
            ),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert!(intent.admit_if_unchanged(1, || ()).is_none());
        intent.request();
        assert_eq!(
            retry.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(8888 as i64)),
                None
            ),
            None
        );
        retry.accepted();
        let mut renewed = intent.try_claim().unwrap();
        assert_eq!(renewed.wire(), None);
        assert_eq!(
            renewed.freeze_wire(WirePolicy::UNTIMED, None),
            Some(WirePolicy::UNTIMED)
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
                first.freeze_wire(
                    WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(invalid as i64)),
                    None
                ),
                Some(WirePolicy::UNTIMED)
            );
            drop(first);
            let mut retry = intent.try_claim().unwrap();
            assert_eq!(
                retry.freeze_wire(
                    WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(42 as i64)),
                    None
                ),
                Some(WirePolicy::UNTIMED)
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
            old.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(1234 as i64)),
                None
            ),
            Some(WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(
                1234 as i64
            )))
        );
        assert_eq!(intent.request_untimed(), 2);
        assert_eq!(
            old.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(9999 as i64)),
                None
            ),
            None
        );
        old.accepted();
        let mut proxy = intent.try_claim().unwrap();
        assert_eq!(proxy.wire(), Some(WirePolicy::UNTIMED));
        assert_eq!(
            proxy.freeze_wire(
                WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(9999 as i64)),
                None
            ),
            Some(WirePolicy::UNTIMED)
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

    /// A20: network UTC stamps for untimed headers.
    fn utc(epoch: u16, ms: i64) -> crate::network_stamp::Stamp {
        crate::network_stamp::Stamp::new(epoch, 1_800_000_000_000 + ms)
    }

    /// A provable sample under a ceiling no test header reaches.
    fn at(sample: crate::network_stamp::Stamp) -> Option<UntimedHeader> {
        Some(UntimedHeader {
            sample,
            ceiling: crate::network_stamp::Stamp::new(u16::MAX, 0),
        })
    }

    #[test]
    fn untimed_first_freeze_stamps_the_header_and_every_copy_keeps_it() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let mut first = intent.try_claim().unwrap();
        assert_eq!(first.frozen_wire(), None);
        let stamped = WirePolicy::Untimed(utc(2, 5));
        assert_eq!(
            first.freeze_wire(WirePolicy::UNTIMED, at(utc(2, 5))),
            Some(stamped)
        );
        assert_eq!(first.frozen_wire(), Some(stamped));
        drop(first); // SDK did not accept ownership: the press is retried.
        let mut retry = intent.try_claim().unwrap();
        assert_eq!(retry.frozen_wire(), Some(stamped), "a retry is a copy");
        // A later sample (or a stepped clock) never restamps the same press.
        assert_eq!(
            retry.freeze_wire(WirePolicy::UNTIMED, at(utc(3, 900))),
            Some(stamped)
        );
        assert_eq!(
            retry.freeze_wire(WirePolicy::KnownUtc(utc(3, 900)), None),
            Some(stamped)
        );
        retry.accepted();
        assert_eq!(
            intent.try_known_highwater(),
            Some(crate::network_stamp::Stamp::default()),
            "an untimed header is not a known original"
        );
    }

    #[test]
    fn every_new_untimed_press_gets_a_newer_stamp_even_in_the_same_tick() {
        let intent = Arc::new(ManualAbortIntent::default());
        let press = |sample| {
            intent.request();
            let mut claim = intent.try_claim().unwrap();
            let wire = claim.freeze_wire(WirePolicy::UNTIMED, sample).unwrap();
            claim.accepted();
            match wire {
                WirePolicy::Untimed(header) => header,
                known => panic!("{known:?}"),
            }
        };
        let first = press(at(utc(0, 10)));
        assert_eq!(first, utc(0, 10));
        // The same millisecond: 1 ms past the previous press.
        assert_eq!(press(at(utc(0, 10))), utc(0, 11));
        // A sample not newer (never on one clock; still never a repeat).
        assert_eq!(press(at(utc(0, 3))), utc(0, 12));
        // A clock stepped back is a newer epoch: newer by key as it is.
        assert_eq!(press(at(utc(1, -60_000))), utc(1, -60_000));
        assert_eq!(press(at(utc(1, 0))), utc(1, 0));
        // No provable sample: 0, which every board acts on in full; the
        // next stamped press is still newer than every earlier one.
        assert_eq!(press(None), crate::network_stamp::Stamp::default());
        assert_eq!(press(at(utc(1, 0))), utc(1, 1));
    }

    #[test]
    fn an_untimed_header_is_newer_than_every_known_original_attempted() {
        let intent = Arc::new(ManualAbortIntent::default());
        intent.request();
        let mut known = intent.try_claim().unwrap();
        assert_eq!(
            known.freeze_wire(WirePolicy::KnownUtc(utc(0, 50)), None),
            Some(WirePolicy::KnownUtc(utc(0, 50)))
        );
        known.accepted();
        intent.request();
        let mut untimed = intent.try_claim().unwrap();
        assert_eq!(
            untimed.freeze_wire(WirePolicy::UNTIMED, at(utc(0, 50))),
            Some(WirePolicy::Untimed(utc(0, 51)))
        );
        untimed.accepted();
        // A known original not newer than that header would share an
        // earlier press's stamp: it goes untimed, with a newer header.
        intent.request();
        let mut collided = intent.try_claim().unwrap();
        assert_eq!(
            collided.freeze_wire(WirePolicy::KnownUtc(utc(0, 51)), at(utc(0, 51))),
            Some(WirePolicy::Untimed(utc(0, 52)))
        );
        collided.accepted();
        intent.request();
        let mut later = intent.try_claim().unwrap();
        assert_eq!(
            later.freeze_wire(WirePolicy::KnownUtc(utc(0, 60)), None),
            Some(WirePolicy::KnownUtc(utc(0, 60)))
        );
    }

    #[test]
    fn secondary_origin_stop_is_stamped_at_its_first_freeze() {
        let intent = Arc::new(ManualAbortIntent::default());
        assert_eq!(intent.request_untimed(), 1);
        let mut proxy = intent.try_claim().unwrap();
        assert_eq!(proxy.wire(), Some(WirePolicy::UNTIMED));
        assert_eq!(proxy.frozen_wire(), None, "preset, not frozen yet");
        // Its preset untimed wire wins over a known proposal.
        assert_eq!(
            proxy.freeze_wire(WirePolicy::KnownUtc(utc(0, 7)), at(utc(0, 7))),
            Some(WirePolicy::Untimed(utc(0, 7)))
        );
        drop(proxy);
        let copy = intent.try_claim().unwrap();
        assert_eq!(copy.frozen_wire(), Some(WirePolicy::Untimed(utc(0, 7))));
        copy.accepted();
        // A new secondary-origin press: a new stamp.
        assert_eq!(intent.request_untimed(), 2);
        let mut next = intent.try_claim().unwrap();
        assert_eq!(next.frozen_wire(), None);
        assert_eq!(
            next.freeze_wire(WirePolicy::UNTIMED, at(utc(0, 7))),
            Some(WirePolicy::Untimed(utc(0, 8)))
        );
    }

    #[test]
    fn invalid_or_unprovable_stamps_leave_the_header_at_zero() {
        // An invalid known original goes untimed, stamped from the sample.
        for invalid in [0, -1, i64::MIN] {
            let intent = Arc::new(ManualAbortIntent::default());
            intent.request();
            let mut claim = intent.try_claim().unwrap();
            assert_eq!(
                claim.freeze_wire(
                    WirePolicy::KnownUtc(crate::network_stamp::Stamp::raw(invalid)),
                    at(utc(0, 1))
                ),
                Some(WirePolicy::Untimed(utc(0, 1)))
            );
        }
        // No sample, an uptime below UTC, or one past the boards' 47-bit
        // key: header 0 (acts in full on every board, as before).
        for sample in [
            None,
            at(crate::network_stamp::Stamp::raw(123_456)),
            at(crate::network_stamp::Stamp::raw(
                crate::network_stamp::MAX_KEYED_MS,
            )),
        ] {
            let intent = Arc::new(ManualAbortIntent::default());
            intent.request();
            let mut claim = intent.try_claim().unwrap();
            assert_eq!(
                claim.freeze_wire(WirePolicy::UNTIMED, sample),
                Some(WirePolicy::UNTIMED),
                "{sample:?}"
            );
            drop(claim);
            // Frozen at 0: a copy does not pick up a later sample.
            let mut copy = intent.try_claim().unwrap();
            assert_eq!(
                copy.freeze_wire(WirePolicy::UNTIMED, at(utc(0, 1))),
                Some(WirePolicy::UNTIMED)
            );
        }
        // An exhausted epoch never sends a known original.
        let intent = Arc::new(ManualAbortIntent::default());
        intent.state.lock().unwrap().epoch = u64::MAX;
        intent.request();
        let mut claim = intent.try_claim().unwrap();
        assert_eq!(
            claim.freeze_wire(WirePolicy::KnownUtc(utc(0, 1)), at(utc(0, 2))),
            Some(WirePolicy::Untimed(utc(0, 2)))
        );
    }

    #[test]
    fn a_header_past_the_retained_ceiling_stays_zero() {
        // Every later Reset boundary is chosen above the journal's ceiling;
        // a header above it could end up below a Reset issued after a
        // restart on a clock that went back, so it is not stamped.
        let intent = Arc::new(ManualAbortIntent::default());
        let press = |sample, ceiling| {
            intent.request();
            let mut claim = intent.try_claim().unwrap();
            let wire = claim
                .freeze_wire(WirePolicy::UNTIMED, Some(UntimedHeader { sample, ceiling }))
                .unwrap();
            claim.accepted();
            wire
        };
        assert_eq!(
            press(utc(0, 10), utc(0, 10)),
            WirePolicy::Untimed(utc(0, 10)),
            "at the ceiling"
        );
        // Same tick: 1 ms on would pass the ceiling.
        assert_eq!(press(utc(0, 10), utc(0, 10)), WirePolicy::UNTIMED);
        assert_eq!(press(utc(0, 11), utc(0, 10)), WirePolicy::UNTIMED);
        // The unstamped presses did not move the high-water mark.
        assert_eq!(
            press(utc(0, 11), utc(0, 20)),
            WirePolicy::Untimed(utc(0, 11))
        );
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
