//! `Store`: DAQ clock snapshots, commits and primary launch-clock state.

use super::*;

impl Store {
    pub fn daq_snapshot(&self) -> ([u64; 2], u64) {
        (self.data.daq_clock, self.data.daq_stamp)
    }
    #[cfg(test)]
    pub fn daq_clock(&self) -> [u64; 2] {
        self.data.daq_clock
    }
    pub fn events(&self) -> Vec<RecoveryEvent> {
        self.data.events.clone()
    }
    pub fn monotonic_ms(&self, model_ms: Option<u64>) -> u64 {
        model_ms.unwrap_or_else(|| self.born.elapsed().as_millis().min(u64::MAX as u128) as u64)
    }
    pub fn elapsed(&self, mono: u64) -> Option<i64> {
        self.baseline_elapsed_ms.map(|elapsed| {
            elapsed.saturating_add(
                mono.saturating_sub(self.baseline_mono_ms)
                    .min(i64::MAX as u64) as i64,
            )
        })
    }
    pub(super) fn commit(&mut self, next: Disk, now: i64, mono: u64) -> Result<()> {
        ensure!(!self.closed, "Launch journal is shutting down");
        next.current.validate()?;
        if let Some(writer) = &self.writer {
            self.last_write = writer.enqueue(next.clone())?;
        }
        if next.current.t0_utc_ms != self.data.current.t0_utc_ms
            || next.current.session != self.data.current.session
        {
            self.baseline_elapsed_ms = next.current.t0_utc_ms.map(|t0| now.saturating_sub(t0));
            self.baseline_mono_ms = mono;
        }
        self.data = next;
        self.error = None;
        Ok(())
    }
    /// A received prelaunch phase or an accepted new operator launch is evidence
    /// of a new cycle. Boot's default local Idle and repeated Launch are not.
    pub fn confirm_new_launch_cycle(&mut self, now: i64, mono: u64) -> Result<()> {
        if self.observer || !self.data.awaiting_new_launch || self.data.new_cycle_confirmed {
            return Ok(());
        }
        let mut next = self.data.clone();
        next.new_cycle_confirmed = true;
        // The accepted new cycle changes the reset contract even before pilot/T0.
        // An old delayed reset cannot cancel its pending DAQ recording window.
        next.current.revision = next
            .current
            .revision
            .checked_add(1)
            .context("Clock revision exhausted")?;
        self.commit(next, now, mono)
    }
    pub fn update_primary(
        &mut self,
        clock: LaunchClockMsg,
        now: i64,
        mono: u64,
    ) -> Result<ClockRecord> {
        ensure!(!self.observer, "Only the primary authors the launch clock");
        ensure!(
            !self.data.legacy_anchor_unknown,
            "Existing DAQ session has no saved T0; explicit Reset T clock is required before a new clock"
        );
        if self.data.awaiting_new_launch
            && !(clock.kind == LaunchClockKind::TMinus && self.data.new_cycle_confirmed)
        {
            return Ok(self.snapshot());
        }
        let clock = crate::state::monotonic_launch_clock_update(&self.data.current.clock, clock);
        if self.data.current.clock == clock {
            return Ok(self.snapshot());
        }
        let mut next = self.data.clone();
        next.current.revision = next
            .current
            .revision
            .checked_add(1)
            .context("Clock revision exhausted")?;
        next.current.t0_utc_ms = t0(&clock);
        if clock.kind == LaunchClockKind::TMinus {
            next.awaiting_new_launch = false;
        }
        let launch_action = if clock.kind == LaunchClockKind::TMinus {
            clock.anchor_timestamp_ms
        } else {
            None
        };
        next.current.clock = clock;
        self.commit(next, now, mono)?;
        if let Some(anchor) = launch_action {
            self.analytics.record(&self.data.current, anchor);
        }
        Ok(self.snapshot())
    }
    pub fn reset_primary(&mut self, now: i64, mono: u64) -> Result<ClockRecord> {
        ensure!(!self.observer, "Only the primary resets the launch clock");
        ensure!(
            self.data.past_sessions.len() < MAX_SESSIONS,
            "Launch history is full; export and archive it before reset"
        );
        let expected = self.snapshot();
        let mut next = self.data.clone();
        next.past_sessions.push(next.current.clone());
        next.current = ClockRecord {
            authority: next.current.authority.clone(),
            revision: next
                .current
                .revision
                .checked_add(1)
                .context("Clock revision exhausted")?,
            ..ClockRecord::fresh()
        };
        next.daq_clock = [0, 0];
        next.legacy_anchor_unknown = false;
        next.awaiting_new_launch = true;
        next.new_cycle_confirmed = false;
        self.commit(next, now, mono)?;
        let result = self.snapshot();
        self.last_reset = Some((expected, result.clone()));
        Ok(result)
    }
    pub fn reset_expected_primary(
        &mut self,
        expected: &ClockRecord,
        now: i64,
        mono: u64,
    ) -> Result<ClockRecord> {
        if &self.data.current == expected {
            return self.reset_primary(now, mono);
        }
        ensure!(
            self.last_reset
                .as_ref()
                .is_some_and(|(old, result)| old == expected && result == &self.data.current),
            "Primary clock changed; stale reset request was rejected"
        );
        self.retry_save()?;
        Ok(self.snapshot())
    }
    pub fn retain_daq(
        &mut self,
        snapshot: [u64; 2],
        stamp: u64,
        now: i64,
        mono: u64,
    ) -> Result<()> {
        if self.data.daq_clock == snapshot && self.data.daq_stamp == stamp {
            return Ok(());
        }
        let mut next = self.data.clone();
        next.daq_clock = snapshot;
        next.daq_stamp = stamp;
        self.commit(next, now, mono)
    }
    pub fn apply_primary(
        &mut self,
        record: ClockRecord,
        current_primary_verified: bool,
        now: i64,
        mono: u64,
    ) -> Result<bool> {
        ensure!(
            self.observer && current_primary_verified,
            "A fresh verified primary snapshot is required"
        );
        record.validate()?;
        ensure!(
            !(record.authority != self.data.current.authority
                && record.revision == 0
                && record.clock.kind == LaunchClockKind::Idle
                && self.data.current.t0_utc_ms.is_some()),
            "Primary has no durable reset/T0; retain the saved clock until an explicit primary reset"
        );
        if record.authority == self.data.current.authority
            && record.revision < self.data.current.revision
        {
            return Ok(false);
        }
        if record == self.data.current {
            self.retry_save()?;
            self.synchronized = true;
            return Ok(false);
        }
        if record.authority == self.data.current.authority
            && record.revision == self.data.current.revision
        {
            anyhow::bail!("Conflicting primary clock revision");
        }
        let mut next = self.data.clone();
        if record.session != next.current.session && !next.current.session.is_empty() {
            ensure!(
                next.past_sessions.len() < MAX_SESSIONS,
                "Launch history is full"
            );
            next.past_sessions.push(next.current.clone());
        }
        next.current = record;
        next.legacy_anchor_unknown = false;
        self.commit(next, now, mono)?;
        self.synchronized = true;
        Ok(true)
    }
    pub fn mark_reached(
        &mut self,
        actor: &str,
        auth_session: &str,
        station: &str,
        now: i64,
        mono: u64,
    ) -> Result<RecoveryEvent> {
        ensure!(
            !actor.is_empty()
                && actor.len() <= 128
                && auth_session.len() <= 128
                && station.len() <= 128,
            "Invalid recovery actor or session"
        );
        if let Some(event) = self
            .data
            .events
            .iter()
            .find(|event| {
                event.launch_session == self.data.current.session && event.station == station
            })
            .cloned()
        {
            if !self.closed
                && let Some(writer) = &self.writer
                && writer.error().is_some()
            {
                self.last_write = writer.enqueue(self.data.clone())?;
            }
            return Ok(event);
        }
        ensure!(
            self.data.events.len() < MAX_EVENTS,
            "Recovery history is full; export and archive it first"
        );
        let t0 = self
            .data
            .current
            .t0_utc_ms
            .context("Launch clock has no T0")?;
        let event = RecoveryEvent {
            id: format!("{:032x}", rand::random::<u128>()),
            launch_session: self.data.current.session.clone(),
            authority: self.data.current.authority.clone(),
            clock_revision: self.data.current.revision,
            t0_utc_ms: t0,
            reached_utc_ms: now,
            t_relative_ms: self
                .elapsed(mono)
                .context("Launch clock has no elapsed value")?,
            actor: actor.into(),
            auth_session: auth_session.into(),
            station: station.into(),
            primary_verified: self.synchronized,
        };
        let mut next = self.data.clone();
        next.events.push(event.clone());
        self.commit(next, now, mono)?;
        Ok(event)
    }
}
