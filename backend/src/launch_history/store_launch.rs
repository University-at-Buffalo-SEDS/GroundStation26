//! `Store`: opening, saving, the launch lock and launch undo.

use super::*;

impl Store {
    pub fn open(
        path: PathBuf,
        observer: bool,
        cached_daq: Option<([u64; 2], u64)>,
        now: i64,
        mono: u64,
    ) -> Result<Self> {
        let mut data = if path.exists() {
            let mut bytes = Vec::new();
            fs::File::open(&path)
                .context("Open saved launch clock")?
                .take(4 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .context("Read saved launch clock")?;
            ensure!(
                bytes.len() <= 4 * 1024 * 1024,
                "Launch history exceeds its bounded file size"
            );
            serde_json::from_slice::<Disk>(&bytes).context("Decode saved launch clock")?
        } else {
            Disk {
                version: 1,
                manual_abort_utc_ceiling: 0,
                manual_abort_utc_ceiling_epoch: 0,
                recovery_pending: None,
                automatic_actions_inhibited: false,
                launch_attempt: Some(false),
                current: ClockRecord::fresh(),
                past_sessions: Vec::new(),
                events: Vec::new(),
                daq_clock: cached_daq.map_or([0, 0], |value| value.0),
                daq_stamp: cached_daq.map_or(0, |value| value.1),
                legacy_anchor_unknown: cached_daq.is_some_and(|value| value.0[0] != 0),
                awaiting_new_launch: false,
                new_cycle_confirmed: false,
                recovery_waivers: Vec::new(),
                station_recoveries: Vec::new(),
                undone_launches: Vec::new(),
            }
        };
        ensure!(
            data.version == 1
                && data.manual_abort_utc_ceiling != u64::MAX
                && data.events.len() <= MAX_EVENTS
                && data.past_sessions.len() <= MAX_SESSIONS,
            "Invalid launch history version or size"
        );
        data.current.validate()?;
        if let Some(pending) = &data.recovery_pending {
            pending.validate()?;
            ensure!(
                pending.published || data.automatic_actions_inhibited,
                "Pending recovery without inhibition"
            );
        }
        if let Some((cached, stamp)) = cached_daq {
            data.daq_clock = cached;
            data.daq_stamp = stamp;
        }
        let baseline_elapsed_ms = data.current.t0_utc_ms.map(|t0| now.saturating_sub(t0));
        let restored_owner = data
            .recovery_pending
            .as_ref()
            .filter(|p| !p.published)
            .map_or(0, |p| p.owner);
        let writer = Writer::start(path.clone(), false)?;
        Ok(Self {
            analytics: crate::launch_analytics::Journal::open(
                path.with_extension("analytics.json"),
            ),
            path: Some(path),
            writer: Some(writer),
            last_write: 0,
            closed: restored_owner != 0,
            recovery_owner: restored_owner,
            recovery_revision_staged: false,
            recovery_activation_pending: false,
            last_reset: None,
            data,
            observer,
            synchronized: !observer,
            error: None,
            born: Instant::now(),
            launch_locked_at: Instant::now(),
            launch_inhibit_serial: 0,
            baseline_mono_ms: mono,
            baseline_elapsed_ms,
        })
    }
    pub fn ephemeral() -> Self {
        Self {
            analytics: Default::default(),
            path: None,
            writer: None,
            last_write: 0,
            closed: false,
            recovery_owner: 0,
            recovery_revision_staged: false,
            recovery_activation_pending: false,
            last_reset: None,
            data: Disk {
                version: 1,
                manual_abort_utc_ceiling: 0,
                manual_abort_utc_ceiling_epoch: 0,
                recovery_pending: None,
                automatic_actions_inhibited: false,
                launch_attempt: Some(false),
                current: ClockRecord::fresh(),
                past_sessions: Vec::new(),
                events: Vec::new(),
                daq_clock: [0, 0],
                daq_stamp: 0,
                legacy_anchor_unknown: false,
                awaiting_new_launch: false,
                new_cycle_confirmed: false,
                recovery_waivers: Vec::new(),
                station_recoveries: Vec::new(),
                undone_launches: Vec::new(),
            },
            observer: false,
            synchronized: true,
            error: None,
            born: Instant::now(),
            launch_locked_at: Instant::now(),
            launch_inhibit_serial: 0,
            baseline_mono_ms: 0,
            baseline_elapsed_ms: None,
        }
    }
    pub fn environment() -> Result<Self> {
        let role = crate::rrls::is_rrls();
        let path = std::env::var_os("GS_LAUNCH_CLOCK_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let station = crate::station_pairing::public()
                    .map(|pairing| {
                        let digest = ring::digest::digest(
                            &ring::digest::SHA256,
                            pairing.station_id.as_bytes(),
                        );
                        format!(
                            "-{}",
                            digest.as_ref()[..8]
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>()
                        )
                    })
                    .unwrap_or_default();
                PathBuf::from("backend/data").join(format!(
                    "launch-clock-{}{station}.json",
                    if role { "rrls" } else { "primary" }
                ))
            });
        let now = crate::telemetry_task::procedure_clock::timestamp_ms();
        let mono = crate::simulation_clock_ms().unwrap_or(0);
        match Self::open(
            path.clone(),
            role,
            crate::network_variables::persisted_daq_log_clock_with_revision().or_else(|| {
                crate::network_variables::persisted_daq_log_clock().map(|pair| (pair, 0))
            }),
            now,
            mono,
        ) {
            Ok(store) => Ok(store),
            Err(error) => {
                log::error!(
                    "Launch clock journal {} could not be restored: {error:#}. Existing journal retained; automatic actions remain inhibited.",
                    path.display()
                );
                let mut store = Self::ephemeral();
                store.writer = Some(Writer::start(path.clone(), true)?);
                store.path = Some(path);
                store.observer = role;
                store.synchronized = false;
                store.data.legacy_anchor_unknown = true;
                // Unreadable launch history cannot safely re-arm automatic actions.
                store.data.automatic_actions_inhibited = true;
                store.error = Some(error.to_string());
                // An unreadable critical journal may contain a recovery that
                // partially reached boards. Keep UI and manual Stop live, but
                // never open ordinary admission or overwrite it with defaults.
                store.closed = true;
                store.recovery_owner = u64::MAX;
                Ok(store)
            }
        }
    }
    pub fn retry_save(&mut self) -> Result<()> {
        ensure!(!self.closed, "Launch journal is shutting down");
        if let Some(writer) = &self.writer
            && writer.error().is_some()
        {
            self.last_write = writer.enqueue(self.data.clone())?;
        }
        Ok(())
    }
    pub fn clock_known(&self) -> bool {
        !self.data.legacy_anchor_unknown && self.error.is_none()
    }
    pub(crate) fn launch_locked_at(&self) -> Instant {
        self.launch_locked_at
    }
    /// Release the post-attempt launch lock after the caller verified every
    /// present required board healthy by fresh readbacks taken after the lock
    /// began. Refused while any recovery is open, pending or unpublished.
    /// Clears automation inhibition exactly as a completed Reset all boards.
    pub(crate) fn release_launch_lock(&mut self) -> Result<bool> {
        ensure!(
            !self.closed
                && !self.observer
                && self.error.is_none()
                && self.recovery_owner == 0
                && !self.recovery_activation_pending,
            "Launch journal is not open for a release"
        );
        ensure!(
            self.data
                .recovery_pending
                .as_ref()
                .is_none_or(|p| p.published && p.verified),
            "An unfinished board recovery keeps Launch locked"
        );
        if !self.launch_locked() && !self.data.automatic_actions_inhibited {
            return Ok(false);
        }
        let writer = self
            .writer
            .clone()
            .context("A journal writer is required")?;
        let mut next = self.data.clone();
        next.launch_attempt = Some(false);
        next.automatic_actions_inhibited = false;
        self.last_write = writer.enqueue(next.clone())?;
        self.data = next;
        self.launch_inhibit_serial += 1;
        Ok(true)
    }
    pub fn automatic_actions_inhibited(&self) -> bool {
        self.recovery_activation_pending
            || self.data.automatic_actions_inhibited
            || self.data.recovery_pending.as_ref().is_some_and(|p| {
                p.published && p.reset_policy.is_some() && !p.verified_startup_policy()
            })
    }
    /// Save before admitting any irreversible launch command. A failed save
    /// still inhibits automation in RAM and prevents launch dispatch.
    pub fn inhibit_automatic_actions(&mut self) -> Result<()> {
        ensure!(!self.closed, "Launch journal is closed");
        self.data.automatic_actions_inhibited = true;
        // Only launch admission calls this: it is the real attempt.
        self.data.launch_attempt = Some(true);
        self.launch_locked_at = Instant::now();
        self.launch_inhibit_serial += 1;
        if let Some(writer) = &self.writer {
            self.last_write = writer.enqueue(self.data.clone())?;
            writer.wait(self.last_write)?;
        }
        Ok(())
    }
    /// Identifies the inhibition and launch lock as they are now: read right
    /// after `inhibit_automatic_actions`, it names that Launch attempt's.
    pub(crate) fn launch_attempt_mark(&self) -> u64 {
        self.launch_inhibit_serial
    }
    /// Undo a Launch attempt none of whose packets the SDK took: clear the
    /// inhibition and launch lock it set (both were clear before it, or it
    /// would not have been admitted) and journal it as refused and undone.
    /// Refused unless the journal is open and nothing has set or released
    /// inhibition since `mark` (a recovery, a reset, another attempt). Only
    /// enqueues: the caller waits for the returned ticket without this lock.
    /// A journal with no file (`ephemeral`) changes RAM only and returns None.
    pub(crate) fn undo_unsent_launch(
        &mut self,
        mark: u64,
        record: UndoneLaunch,
    ) -> Result<Option<(Arc<Writer>, u64)>> {
        ensure!(
            !self.closed
                && !self.observer
                && self.error.is_none()
                && self.recovery_owner == 0
                && !self.recovery_activation_pending,
            "Launch journal is not open for an undo"
        );
        ensure!(
            self.data
                .recovery_pending
                .as_ref()
                .is_none_or(|p| p.published && p.verified),
            "A board recovery keeps Launch locked"
        );
        ensure!(
            self.launch_inhibit_serial == mark
                && self.data.launch_attempt == Some(true)
                && self.data.automatic_actions_inhibited,
            "The launch journal changed since the Launch was recorded"
        );
        let mut next = self.data.clone();
        next.launch_attempt = Some(false);
        next.automatic_actions_inhibited = false;
        next.undone_launches.push(record);
        let excess = next
            .undone_launches
            .len()
            .saturating_sub(UNDONE_LAUNCH_LIMIT);
        next.undone_launches.drain(..excess);
        let pending = match self.writer.clone() {
            Some(writer) => {
                let ticket = writer.enqueue(next.clone())?;
                self.last_write = ticket;
                Some((writer, ticket))
            }
            None => None,
        };
        self.data = next;
        self.launch_inhibit_serial += 1;
        Ok(pending)
    }
    /// Changes with every undone Launch (read only; the lost-board watch
    /// uses it to tell an undo from the release of the launch lock).
    pub(crate) fn undo_marker(&self) -> (usize, Option<u64>) {
        (
            self.data.undone_launches.len(),
            self.data.undone_launches.last().map(|undone| undone.utc_ms),
        )
    }
    #[cfg(test)]
    pub(crate) fn undone_launches(&self) -> &[UndoneLaunch] {
        &self.data.undone_launches
    }
    pub fn launch_action_utc_ms(&self) -> Option<i64> {
        self.analytics.action(&self.data.current)
    }
    pub fn snapshot(&self) -> ClockRecord {
        self.data.current.clone()
    }
    /// Shutdown linearization: no later clock/recovery commit can escape this ticket.
    pub fn close_and_waiter(&mut self) -> Option<(Arc<Writer>, u64)> {
        self.closed = true;
        {
            self.recovery_owner = 0;
            self.recovery_revision_staged = false;
        } // Shutdown supersedes recovery.
        self.waiter()
    }
}
