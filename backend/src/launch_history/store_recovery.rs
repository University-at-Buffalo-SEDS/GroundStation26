//! `Store`: recovery fences, manual-UTC keys, waivers and recovery acknowledgement.

use super::*;

impl Store {
    pub(crate) fn close_for_recovery(&mut self, owner: u64) -> Result<RecoveryFence> {
        ensure!(
            owner != 0 && owner != u64::MAX,
            "Recovery owner is unavailable"
        );
        ensure!(
            !self.closed || self.recovery_owner == owner,
            "Journal belongs to another close owner"
        );
        ensure!(
            self.data.automatic_actions_inhibited,
            "Automation must be inhibited before journal fencing"
        );
        ensure!(
            self.path.is_some(),
            "A durable journal is required for recovery"
        );
        let writer = self
            .writer
            .clone()
            .context("A journal writer is required for recovery")?;
        let fence = RecoveryFence {
            owner,
            ticket: self.last_write,
            clock: self.snapshot(),
            writer,
            revision_staged: self.closed && self.recovery_revision_staged,
        };
        if !self.closed {
            self.recovery_revision_staged = false;
        }
        self.closed = true;
        self.recovery_owner = owner;
        Ok(fence)
    }
    pub(crate) fn recovery_quiescent(&self, fence: &RecoveryFence) -> Result<bool> {
        ensure!(
            self.closed && self.recovery_owner == fence.owner,
            "Journal recovery owner changed"
        );
        ensure!(
            self.last_write == fence.ticket && self.data.current == fence.clock,
            "Journal capture changed"
        );
        ensure!(
            self.writer
                .as_ref()
                .is_some_and(|writer| Arc::ptr_eq(writer, &fence.writer)),
            "Journal writer changed"
        );
        fence.writer.quiescent_through(fence.ticket)
    }
    /// Replace a terminated supervisor's ticket without reopening the journal.
    /// An already queued writer retains the exact same snapshot and prefix;
    /// its eventual completion is still required before publication.
    pub(crate) fn transfer_recovery_owner(
        &mut self,
        fence: &RecoveryFence,
        old_owner: u64,
        new_owner: u64,
    ) -> Result<RecoveryFence> {
        ensure!(
            new_owner != 0 && new_owner != u64::MAX && new_owner != fence.owner,
            "Replacement recovery owner is unavailable"
        );
        ensure!(
            old_owner == fence.owner && self.closed && self.recovery_owner == fence.owner,
            "Journal recovery owner changed"
        );
        ensure!(
            self.last_write == fence.ticket
                && self.data.current == fence.clock
                && self.recovery_revision_staged == fence.revision_staged,
            "Journal capture changed"
        );
        ensure!(
            self.writer
                .as_ref()
                .is_some_and(|writer| Arc::ptr_eq(writer, &fence.writer)),
            "Journal writer changed"
        );
        self.recovery_owner = new_owner;
        Ok(RecoveryFence {
            owner: new_owner,
            ..fence.clone()
        })
    }
    pub(crate) fn recovery_publication_ready(
        &self,
        fence: &RecoveryFence,
        owner: u64,
    ) -> Result<bool> {
        ensure!(
            owner != 0 && owner == fence.owner,
            "Recovery admission owner changed"
        );
        ensure!(
            self.recovery_revision_staged && fence.revision_staged,
            "Recovery authority revision is not staged"
        );
        self.recovery_quiescent(fence)
    }
    /// Advance only the existing authority revision; never reset T0/session.
    /// Old paired reset intents then fail their existing expected-record check.
    #[cfg(test)]
    pub(crate) fn stage_recovery_revision(
        &mut self,
        fence: &RecoveryFence,
    ) -> Result<RecoveryFence> {
        ensure!(
            self.recovery_quiescent(fence)?,
            "Old journal prefix is still pending"
        );
        ensure!(
            !self.recovery_revision_staged && !fence.revision_staged,
            "Recovery revision already staged"
        );
        let mut next = self.data.clone();
        next.current.revision = next
            .current
            .revision
            .checked_add(1)
            .context("Clock revision exhausted")?;
        next.current.validate()?;
        let ticket = fence.writer.enqueue(next.clone())?;
        self.last_write = ticket;
        self.data = next;
        self.recovery_revision_staged = true;
        Ok(RecoveryFence {
            owner: fence.owner,
            ticket,
            clock: self.snapshot(),
            writer: fence.writer.clone(),
            revision_staged: true,
        })
    }
    /// Explicit retry of the same known in-memory snapshot, after terminal IO
    /// failure. Does not format, change time, or clear automatic inhibition.
    pub(crate) fn retry_recovery_save(&mut self, fence: &RecoveryFence) -> Result<RecoveryFence> {
        ensure!(
            self.closed && self.recovery_owner == fence.owner,
            "Recovery owner changed"
        );
        ensure!(
            self.last_write == fence.ticket && self.data.current == fence.clock,
            "Journal capture changed"
        );
        ensure!(
            self.writer
                .as_ref()
                .is_some_and(|writer| Arc::ptr_eq(writer, &fence.writer)),
            "Journal writer changed"
        );
        fence.writer.failed_terminal_prefix(fence.ticket)?;
        let ticket = fence.writer.enqueue(self.data.clone())?;
        self.last_write = ticket;
        Ok(RecoveryFence {
            ticket,
            ..fence.clone()
        })
    }
    /// Called with this Store owner retained from the nonwaiting durable-prefix
    /// check. No writer lock, file IO or callback under final board/Stop guard.
    pub(crate) fn reopen_after_recovery_ram(&mut self, fence: &RecoveryFence) -> Result<()> {
        ensure!(
            self.closed
                && self.recovery_owner == fence.owner
                && self.last_write == fence.ticket
                && self.data.current == fence.clock
                && self.recovery_revision_staged
                && fence.revision_staged,
            "Final journal capture changed"
        );
        self.recovery_owner = 0;
        self.recovery_revision_staged = false;
        self.closed = false;
        Ok(())
    }
    pub(crate) fn recovery_publication_ready_nowait(
        &self,
        fence: &RecoveryFence,
        owner: u64,
    ) -> Result<bool> {
        ensure!(
            owner != 0
                && owner == fence.owner
                && self.closed
                && self.recovery_owner == owner
                && self.last_write == fence.ticket
                && self.data.current == fence.clock
                && self.recovery_revision_staged
                && fence.revision_staged
                && self
                    .writer
                    .as_ref()
                    .is_some_and(|writer| Arc::ptr_eq(writer, &fence.writer)),
            "Final journal capture changed"
        );
        fence.writer.try_quiescent_through(fence.ticket)
    }
    #[cfg(test)]
    pub(crate) fn reopen_after_recovery(&mut self, fence: &RecoveryFence) -> Result<()> {
        ensure!(
            self.recovery_quiescent(fence)?,
            "Journal writer is still pending"
        );
        ensure!(
            self.recovery_revision_staged && fence.revision_staged,
            "Recovery authority revision is not durable"
        );
        self.recovery_owner = 0;
        self.recovery_revision_staged = false;
        self.closed = false;
        // The separate board coordinator must authorize any later rearm.
        // Reopening the journal never clears the durable inhibition flag.
        Ok(())
    }
    /// Bounded RAM inspection only. The caller uses try_lock; no writer lock or I/O here.
    pub(crate) fn manual_utc_key(&self) -> Option<ManualUtcKey> {
        if self.closed
            || self.recovery_activation_pending
            || self.observer
            || self.error.is_some()
            || self.path.is_none()
            || self.writer.is_none()
        {
            return None;
        }
        let marker = self.data.recovery_pending.as_ref()?;
        if !marker.published || !marker.verified || marker.targets.len() != 7 {
            return None;
        }
        let mut seen = 0u8;
        let mut boots = [0; 3];
        let mut epochs = [0; 3];
        for target in &marker.targets {
            let (bit, physical) = match target.board.as_str() {
                "RF" => (0, None),
                "FC" => (1, Some(2)),
                "PB" => (2, None),
                "AB" => (3, Some(0)),
                "VB" => (4, Some(1)),
                "GB" => (5, None),
                "DAQ" => (6, None),
                _ => return None,
            };
            if seen & (1 << bit) != 0
                || target.desired != 0
                || matches!(target.boot, 0 | u64::MAX)
                || target.kind != RecoveryIntentKind::Normal
                || target.epoch >= u32::MAX - 1
            {
                return None;
            }
            seen |= 1 << bit;
            if let Some(index) = physical {
                boots[index] = target.boot;
                epochs[index] = target.epoch + 1;
            }
        }
        (seen == 0x7f).then_some(ManualUtcKey {
            owner: marker.owner,
            generation: marker.generation,
            boundary: marker.origin(),
            boots,
            epochs,
            ceiling: self.data.manual_ceiling(),
            ticket: self.last_write,
        })
    }
    /// Only an acknowledged, verified full-cohort recovery proves that an
    /// earlier application Abort can be retired. Pending/attempted timestamps
    /// and UTC reservations are not recovery boundaries.
    pub(crate) fn completed_abort_boundary(&self) -> Option<Stamp> {
        let boundary = self.manual_utc_key()?.boundary;
        (boundary.ms != 0 && boundary.ms as u64 != u64::MAX && self.writer.as_ref()?.try_healthy())
            .then_some(boundary)
    }
    pub(crate) fn manual_writer_settled(&self) -> Result<bool> {
        let writer = self.writer.as_ref().context("Writer unavailable")?;
        match writer.quiescent_through(self.last_write) {
            Ok(settled) => Ok(settled),
            Err(_) => {
                writer.failed_terminal_prefix(self.last_write)?;
                Ok(true)
            }
        }
    }
    /// The newest time-base epoch among the retained marks (recovery
    /// boundary, its intents, the manual UTC ceiling).
    pub(crate) fn retained_epoch(&self) -> u16 {
        let pending = self.data.recovery_pending.as_ref();
        pending
            .map(|p| {
                p.targets
                    .iter()
                    .flat_map(|t| {
                        [
                            Some(&t.intent),
                            t.original_first.as_ref(),
                            t.uncertain_first.as_ref(),
                        ]
                    })
                    .flatten()
                    .map(|i| i.source_epoch)
                    .fold(p.origin_epoch, u16::max)
            })
            .unwrap_or(0)
            .max(self.data.manual_abort_utc_ceiling_epoch)
    }
    pub(crate) fn retained_manual_utc_ceiling(&self) -> Result<Stamp> {
        ensure!(
            self.error.is_none()
                && self.path.is_some()
                && self.writer.is_some()
                && self.data.manual_abort_utc_ceiling != u64::MAX,
            "Durable manual UTC history unavailable"
        );
        Ok(self.data.manual_ceiling())
    }
    /// Serial Store owner max-merges every reservation; ordinary cloned snapshots retain it.
    pub(crate) fn reserve_manual_utc_ceiling(
        &mut self,
        expected: ManualUtcKey,
        ceiling: Stamp,
    ) -> Result<ManualUtcReceipt> {
        ensure!(
            self.manual_utc_key() == Some(expected),
            "Completed recovery cohort changed"
        );
        ensure!(
            ceiling.ms > 0 && ceiling.ms as u64 != u64::MAX && ceiling > expected.boundary,
            "Invalid manual UTC ceiling"
        );
        let writer = self.writer.clone().context("Writer unavailable")?;
        ensure!(writer.error().is_none(), "Journal writer failed");
        if ceiling > self.data.manual_ceiling() {
            let mut next = self.data.clone();
            next.manual_abort_utc_ceiling = ceiling.ms as u64;
            next.manual_abort_utc_ceiling_epoch = ceiling.epoch;
            let ticket = writer.enqueue(next.clone())?;
            self.data = next;
            self.last_write = ticket;
        }
        Ok(ManualUtcReceipt {
            key: self.manual_utc_key().context("Cohort lost")?,
            path: self.path.clone().context("Path missing")?,
            marker: self.data.recovery_pending.clone().unwrap(),
            writer,
        })
    }
    pub(crate) fn recovery_available(&self) -> bool {
        !self.observer
            && self.path.is_some()
            && self.writer.is_some()
            && self.error.is_none()
            && self.recovery_owner != u64::MAX
    }
    pub(crate) fn recovery_pending(&self) -> Option<RecoveryPending> {
        self.data.recovery_pending.clone()
    }
    /// Immutable evidence view while the caller retains the Store owner.
    /// Final publication must not clone its heap-backed board/intent data.
    pub(crate) fn recovery_pending_ref(&self) -> Option<&RecoveryPending> {
        self.data.recovery_pending.as_ref()
    }
    /// Closed for a recovery owner (admitted, failed or restored at startup).
    pub(crate) fn recovery_closed(&self) -> bool {
        self.closed && self.recovery_owner != 0
    }
    /// Retire an unpublished pending recovery whose every target the caller
    /// verified healthy by fresh readbacks, for the owner that holds the
    /// journal closed. The marker is removed rather than published: it never
    /// verified a reset, so nothing may read it as one. Inhibition keeps only
    /// a real launch attempt's lock. RAM reopens now; the write is ordered
    /// before every later journal write, and a restart before it lands only
    /// restores the closed marker, which completes the same way again.
    pub(crate) fn complete_satisfied_recovery(
        &mut self,
        owner: u64,
        expected: &RecoveryPending,
    ) -> Result<()> {
        ensure!(
            !self.observer
                && self.error.is_none()
                && !self.recovery_activation_pending
                && self.closed
                && self.recovery_owner == owner
                && owner != 0,
            "Journal is not closed by this recovery owner"
        );
        ensure!(
            self.data
                .recovery_pending
                .as_ref()
                .is_some_and(|marker| !marker.published && marker == expected),
            "Pending recovery changed"
        );
        let writer = self
            .writer
            .clone()
            .context("A journal writer is required")?;
        ensure!(
            writer.try_quiescent_through(self.last_write)?,
            "Journal prefix pending"
        );
        let mut next = self.data.clone();
        next.recovery_pending = None;
        let launch_attempt = self.launch_locked();
        next.launch_attempt = Some(launch_attempt);
        next.automatic_actions_inhibited = launch_attempt;
        self.launch_inhibit_serial += 1;
        self.last_write = writer.enqueue(next.clone())?;
        self.data = next;
        self.closed = false;
        self.recovery_owner = 0;
        self.recovery_revision_staged = false;
        Ok(())
    }
    /// Journal an administrator's waiver of absent recovery boards. Called
    /// after the recovery finished; the record is evidence only.
    pub(crate) fn record_recovery_waiver(
        &mut self,
        utc_ms: u64,
        actor: &str,
        boards: Vec<String>,
    ) -> Result<()> {
        ensure!(
            !self.observer && self.error.is_none(),
            "Journal unavailable"
        );
        let writer = self
            .writer
            .clone()
            .context("A journal writer is required")?;
        let mut next = self.data.clone();
        next.recovery_waivers.push(RecoveryWaiver {
            utc_ms,
            actor: actor.to_string(),
            boards,
        });
        let excess = next
            .recovery_waivers
            .len()
            .saturating_sub(RECOVERY_WAIVER_LIMIT);
        next.recovery_waivers.drain(..excess);
        self.last_write = writer.enqueue(next.clone())?;
        self.data = next;
        Ok(())
    }
    /// Journal an operator's Recover station. Evidence only: the station's
    /// own state is kept by the FLIGHT_STATE network variable it publishes.
    pub(crate) fn record_station_recovery(&mut self, record: StationRecovery) -> Result<()> {
        ensure!(
            !self.observer && self.error.is_none(),
            "Journal unavailable"
        );
        let writer = self
            .writer
            .clone()
            .context("A journal writer is required")?;
        let mut next = self.data.clone();
        next.station_recoveries.push(record);
        let excess = next
            .station_recoveries
            .len()
            .saturating_sub(STATION_RECOVERY_LIMIT);
        next.station_recoveries.drain(..excess);
        self.last_write = writer.enqueue(next.clone())?;
        self.data = next;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn station_recoveries(&self) -> &[StationRecovery] {
        &self.data.station_recoveries
    }
    #[cfg(test)]
    pub(crate) fn recovery_waivers(&self) -> &[RecoveryWaiver] {
        &self.data.recovery_waivers
    }
    pub(crate) fn restored_recovery_barrier(&self) -> (u64, u64) {
        if self.error.is_some() {
            return (u64::MAX, 1);
        }
        self.data.recovery_pending.as_ref().map_or((0, 1), |p| {
            (if p.published { 0 } else { p.owner }, p.generation)
        })
    }
    /// Enqueue only; the owning coordinator waits without holding this mutex.
    pub(crate) fn inhibit_for_recovery(&mut self) -> Result<()> {
        ensure!(
            self.recovery_available(),
            "Healthy durable primary journal required"
        );
        // A legacy journal keeps whatever lock it had; this recovery itself is
        // never recorded as a launch attempt.
        self.data.launch_attempt = Some(self.launch_locked());
        self.data.automatic_actions_inhibited = true;
        self.launch_inhibit_serial += 1;
        if !self.closed {
            self.last_write = self.writer.as_ref().unwrap().enqueue(self.data.clone())?;
        }
        Ok(())
    }
    pub(crate) fn stage_recovery_pending(
        &mut self,
        fence: &RecoveryFence,
        pending: RecoveryPending,
    ) -> Result<RecoveryFence> {
        pending.validate()?;
        ensure!(
            pending.owner == fence.owner && !pending.verified && self.recovery_quiescent(fence)?,
            "Recovery prefix is not quiescent"
        );
        let mut next = self.data.clone();
        next.current.revision = next
            .current
            .revision
            .checked_add(1)
            .context("Clock revision exhausted")?;
        next.current.validate()?;
        next.recovery_pending = Some(pending);
        let ticket = fence.writer.enqueue(next.clone())?;
        self.last_write = ticket;
        self.data = next;
        self.recovery_revision_staged = true;
        Ok(RecoveryFence {
            owner: fence.owner,
            ticket,
            clock: self.snapshot(),
            writer: fence.writer.clone(),
            revision_staged: true,
        })
    }
    /// Retain the marker even after successful RAM publication. A process
    /// restart always requires a fresh explicit reconciliation, never replay.
    pub(crate) fn stage_recovery_verified(
        &mut self,
        fence: &RecoveryFence,
    ) -> Result<RecoveryFence> {
        ensure!(
            self.recovery_publication_ready(fence, fence.owner)?,
            "Recovery prefix pending"
        );
        let mut next = self.data.clone();
        let pending = next
            .recovery_pending
            .as_mut()
            .context("Pending recovery missing")?;
        ensure!(
            pending.owner == fence.owner && !pending.verified,
            "Recovery intent changed"
        );
        pending.verified = true;
        let ticket = fence.writer.enqueue(next.clone())?;
        self.data = next;
        self.last_write = ticket;
        Ok(RecoveryFence {
            ticket,
            ..fence.clone()
        })
    }
    pub(crate) fn recovery_durable_snapshot(
        &self,
        fence: &RecoveryFence,
    ) -> Result<(PathBuf, RecoveryPending)> {
        ensure!(
            self.recovery_publication_ready(fence, fence.owner)?,
            "Recovery prefix pending"
        );
        Ok((
            self.path.clone().context("Durable path missing")?,
            self.data
                .recovery_pending
                .clone()
                .context("Pending recovery missing")?,
        ))
    }
    pub(crate) fn verify_recovery_file(path: &Path, expected: &RecoveryPending) -> Result<()> {
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= 4 * 1024 * 1024,
            "Recovery journal exceeds limit"
        );
        let disk: Disk = serde_json::from_slice(&bytes)?;
        // After publication only a real launch attempt keeps automation
        // inhibited (see acknowledge_recovery_publication).
        let expected_inhibited = !expected.published
            || !expected.verified_startup_policy()
                && disk
                    .launch_attempt
                    .unwrap_or(expected.prior_automatic_actions_inhibited);
        ensure!(
            disk.version == 1
                && (!expected_inhibited || disk.automatic_actions_inhibited)
                && disk.recovery_pending.as_ref() == Some(expected),
            "Durable recovery marker mismatch"
        );
        disk.current.validate()?;
        expected.validate()
    }
    /// Called ONLY after original-Stop-linearized RAM publication. Later
    /// journal snapshots retain this acknowledgement; no T0/session reset.
    pub(crate) fn acknowledge_recovery_publication(
        &mut self,
        owner: u64,
    ) -> Result<(PathBuf, RecoveryPending, Arc<Writer>, u64)> {
        ensure!(
            !self.closed && self.recovery_owner == 0,
            "RAM publication has not reopened"
        );
        let mut next = self.data.clone();
        let marker = next
            .recovery_pending
            .as_mut()
            .context("Recovery marker missing")?;
        ensure!(
            marker.owner == owner && marker.verified && !marker.published,
            "Publication owner changed"
        );
        marker.published = true;
        let expected = marker.clone();
        // Reset all boards releases the launch lock. A targeted recovery keeps
        // only a real launch attempt's lock: the recovery's own inhibition
        // (and a failed earlier reset's) ends with its publication.
        let launch_attempt = !expected.verified_startup_policy() && self.launch_locked();
        next.launch_attempt = Some(launch_attempt);
        next.automatic_actions_inhibited = launch_attempt;
        self.launch_inhibit_serial += 1;
        let writer = self.writer.clone().context("Writer missing")?;
        let ticket = writer.enqueue(next.clone())?;
        self.data = next;
        self.last_write = ticket;
        self.recovery_activation_pending = true;
        Ok((
            self.path.clone().context("Path missing")?,
            expected,
            writer,
            ticket,
        ))
    }
    pub(crate) fn activate_acknowledged_recovery(&mut self, owner: u64) -> Result<()> {
        ensure!(
            !self.closed
                && self.recovery_activation_pending
                && self
                    .data
                    .recovery_pending
                    .as_ref()
                    .is_some_and(|marker| marker.owner == owner
                        && marker.verified
                        && marker.published),
            "Publication activation owner changed"
        );
        self.recovery_activation_pending = false;
        Ok(())
    }
    pub fn waiter(&self) -> Option<(Arc<Writer>, u64)> {
        self.writer
            .as_ref()
            .map(|writer| (writer.clone(), self.last_write))
    }
    pub fn persistence_error(&self) -> Option<String> {
        self.error
            .clone()
            .or_else(|| self.writer.as_ref().and_then(|writer| writer.error()))
    }
    pub fn set_reporter(&self, reporter: Arc<dyn Fn(String) + Send + Sync>) {
        if let Some(writer) = &self.writer {
            writer.set_reporter(reporter);
        }
    }
}
