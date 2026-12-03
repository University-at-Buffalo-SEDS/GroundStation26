//! The board Abort `Runtime`.

use super::*;

impl Runtime {
    pub(crate) fn restored(
        value: crate::board_abort_history::Restoration,
        publisher: crate::board_abort_history_writer::Publisher,
        changed: std::sync::Arc<Notify>,
    ) -> Self {
        let at = Instant::now();
        let rows = std::array::from_fn(|i| Record {
            aborted: value.snapshot.actual_abort & (1 << i) != 0,
            first_abort_ms: value.snapshot.first_abort_ms[i],
            last_abort: Some(at),
            last_local_abort: Some(at),
            abort_revision: 1,
            ..Default::default()
        });
        let mut register = Register {
            unreset: 0,
            version: value.snapshot.revision.saturating_add(1),
            abort_revision: 1,
            history_unknown: value.snapshot.unknown,
            history_enrolled: value.snapshot.enrolled,
            rows,
            ..Default::default()
        };
        for (i, board) in BOARDS.into_iter().enumerate() {
            if register.rows[i].aborted {
                let first = register.rows[i].first_abort_ms;
                register.rows[i].alert_episode = register.alert_edges.push(
                    board,
                    AlertEdgeKind::Raised,
                    None,
                    crate::telemetry_task::get_current_timestamp_ms(),
                    Some(first),
                );
            }
        }
        Self {
            register: Mutex::new(register),
            abort_counter: AtomicU64::new(1),
            changed,
            history: Some(publisher),
            ..Default::default()
        }
    }
    pub(super) fn history_snapshot_locked(
        register: &Register,
    ) -> crate::board_abort_history::Snapshot {
        crate::board_abort_history::Snapshot {
            revision: register.version,
            actual_abort: register.rows.iter().enumerate().fold(0, |mask, (i, row)| {
                mask | if row.aborted { 1 << i } else { 0 }
            }),
            unknown: register.history_unknown,
            enrolled: register.history_enrolled,
            first_abort_ms: std::array::from_fn(|i| register.rows[i].first_abort_ms),
        }
    }
    pub(crate) fn history_snapshot(&self) -> crate::board_abort_history::Snapshot {
        Self::history_snapshot_locked(&self.register.lock().unwrap())
    }
    pub(crate) fn freeze_history_after_quiescence(&self) -> crate::board_abort_history::Snapshot {
        let mut register = self.register.lock().unwrap();
        register.history_frozen = true;
        Self::history_snapshot_locked(&register)
    }
    pub(crate) fn publish_initial_history(&self) {
        self.notify_changed();
    }
    pub(super) fn notify_changed(&self) {
        if let Some(history) = &self.history {
            history.publish(self.history_snapshot());
        }
        self.changed.notify_one();
    }
    pub(super) fn history_failure(&self) -> Option<String> {
        self.history.as_ref().and_then(|h| h.failure())
    }
    /// Shared launch-only context boundary. The callback is RAM-only and may
    /// not call SDK, filesystem, GSE or asynchronous work.
    pub(crate) fn change_launch_context_if(&self, change: impl FnOnce() -> bool) -> bool {
        let mut register = self.register.lock().unwrap();
        if register.history_frozen {
            return false;
        }
        if !change() {
            return false;
        }
        register.reset_policy_revision = register.reset_policy_revision.saturating_add(1);
        register.abort_revision = register.abort_revision.saturating_add(1);
        self.abort_counter
            .store(register.abort_revision, Ordering::Release);
        register.version = register.version.saturating_add(1);
        drop(register);
        self.notify_changed();
        true
    }
    pub(crate) fn capture_reset_context(
        &self,
        policy: impl FnOnce() -> u8,
    ) -> Result<(ResetContext, u8, u8), &'static str> {
        let register = self.register.lock().unwrap();
        if register.history_frozen || register.reset_policy_revision == u64::MAX {
            return Err("Scoped reset policy is closed or exhausted");
        }
        if register
            .rows
            .iter()
            .any(|row| row.aborted && row.alert_episode.is_none())
        {
            return Err("Scoped reset cannot identify an active Abort episode");
        }
        let context = ResetContext {
            policy_revision: register.reset_policy_revision,
            episodes: std::array::from_fn(|i| register.rows[i].alert_episode),
        };
        let actual = register.rows.iter().enumerate().fold(0, |mask, (i, row)| {
            mask | if row.aborted { 1 << i } else { 0 }
        });
        Ok((context, policy(), actual))
    }
    /// Final RAM-only publication fence. No lock acquisition, SDK, filesystem, await or GSE work
    /// may be introduced by this callback. Final lock order: DGate→preacquired RAM owners→Stop→board.try.
    pub(crate) fn with_reset_context<T>(
        &self,
        expected: ResetContext,
        apply: impl FnOnce() -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let register = self
            .register
            .try_lock()
            .map_err(|_| "Reset policy owner busy")?;
        if register.history_frozen
            || register.reset_policy_revision == u64::MAX
            || expected.policy_revision != register.reset_policy_revision
            || expected.episodes != std::array::from_fn(|i| register.rows[i].alert_episode)
            || register
                .rows
                .iter()
                .any(|row| row.aborted && row.alert_episode.is_none())
        {
            return Err("Scoped reset policy or Abort episode changed; prepare a new intent");
        }
        apply()
    }
    /// Holds the register as a concurrent observation would.
    #[cfg(test)]
    pub(crate) fn hold_register_for_test(&self) -> impl Sized + '_ {
        self.register.lock().unwrap()
    }
    pub(crate) fn abort_revision(&self) -> u64 {
        self.abort_counter.load(Ordering::Acquire)
    }
    /// Same authoritative register as Launch admission and actual ingress.
    /// This is NOT the Launch readiness/retraction policy: only known Abort,
    /// original revision and shutdown/frozen lifetime gate automatic metadata.
    /// Unknown history/freshness still belongs to the separate Launch interlock.
    pub(crate) fn automatic_revision_current(&self, revision: u64) -> bool {
        self.try_admit_automatic_prelaunch(revision, || ()).is_ok()
    }
    /// Final lock order: Dispatch -> preacquired RAM owners -> original Stop
    /// scopes -> this register.try -> SDK.try. Never wait on the register.
    /// The caller prebuilds all work; callback is SDK admission + infallible
    /// scalar assignments only, no provider/FS/user callback/retirement.
    pub(crate) fn try_admit_automatic_prelaunch<T>(
        &self,
        revision: u64,
        admit: impl FnOnce() -> T,
    ) -> Result<T, AutomaticAdmissionError> {
        let register = self
            .register
            .try_lock()
            .map_err(|_| AutomaticAdmissionError::Busy)?;
        if register.history_frozen || register.abort_revision == u64::MAX {
            return Err(AutomaticAdmissionError::Unavailable);
        }
        if register.abort_revision != revision {
            return Err(AutomaticAdmissionError::Changed);
        }
        if register.rows.iter().any(|row| row.aborted) {
            return Err(AutomaticAdmissionError::ActiveAbort);
        }
        let result = admit();
        // Explicitly retain the exact ingress/revision owner through BOTH SDK
        // transfer and host/model scalar commit. No unlocked-counter shortcut.
        drop(register);
        Ok(result)
    }
    pub(crate) fn query_revision(&self, board: Board) -> u64 {
        index(board).map_or(u64::MAX, |i| {
            self.register.lock().unwrap().rows[i].abort_revision
        })
    }
    pub(crate) fn observe_abort(&self, board: Board, received: Instant, timestamp_ms: u64) {
        let Some(i) = index(board) else { return };
        let mut register = self.register.lock().unwrap();
        if register.history_frozen {
            return;
        }
        register.history_enrolled |= 1 << i;
        register.abort_revision = register.abort_revision.saturating_add(1);
        self.abort_counter
            .store(register.abort_revision, Ordering::Release);
        register.version = register.version.saturating_add(1);
        let row = &mut register.rows[i];
        row.abort_revision = row.abort_revision.saturating_add(1);
        row.last_abort = Some(received);
        row.last_local_abort = Some(received);
        row.proof_after = None;
        row.non_abort_query_after = None;
        let raised = !row.aborted;
        if raised {
            row.first_abort_ms = timestamp_ms;
        }
        row.aborted = true;
        crate::comms::note_board_abort_shown(i);
        row.accepted_non_abort = false;
        if raised {
            let episode =
                register
                    .alert_edges
                    .push(board, AlertEdgeKind::Raised, None, timestamp_ms, None);
            register.rows[i].alert_episode = episode;
        }
        drop(register);
        self.notify_changed();
    }
    /// The caller has already validated the actual request nonce, issuer,
    /// sender, clock-domain deadline and current reply. Duplicates never call it.
    #[expect(
        clippy::too_many_arguments,
        reason = "Independent boot, epoch, nonce, state, receipt and query revision evidence remains explicit"
    )]
    pub(crate) fn observe_status(
        &self,
        board: Board,
        boot: u64,
        epoch: u32,
        nonce: u64,
        state: Option<u8>,
        abort_latched: bool,
        strong_non_abort: bool,
        query_after: Instant,
        query_abort_revision: u64,
        received: Instant,
        timestamp_ms: u64,
    ) {
        if abort_latched || state == Some(FlightState::Aborted as u8) {
            self.observe_abort(board, received, timestamp_ms);
            return;
        }
        let Some(i) = index(board) else { return };
        let mut register = self.register.lock().unwrap();
        if register.history_frozen {
            return;
        }
        register.history_enrolled |= 1 << i;
        let row = &mut register.rows[i];
        row.proof_after = None;
        if strong_non_abort
            && !matches!(boot, 0 | u64::MAX)
            && !matches!(epoch, 0 | u32::MAX)
            && query_abort_revision == row.abort_revision
            && row.abort_revision != u64::MAX
            && row.last_abort.is_none_or(|at| query_after > at)
        {
            let publish_exit = !row.accepted_non_abort;
            let episode = row.alert_episode;
            row.accepted_non_abort = true;
            row.aborted = false;
            row.proof_after = Some(query_after);
            row.proof_boot = boot;
            row.proof_epoch = epoch;
            row.proof_nonce = nonce;
            row.non_abort_query_after = Some(
                row.non_abort_query_after
                    .map_or(query_after, |at| at.max(query_after)),
            );
            if publish_exit {
                register.alert_edges.push(
                    board,
                    AlertEdgeKind::AcceptedExit,
                    episode,
                    timestamp_ms,
                    None,
                );
            }
            register.history_unknown &= !(1 << i);
        }
        register.version = register.version.saturating_add(1);
        drop(register);
        self.notify_changed();
    }
    /// True when this board's latest validated status reply proved it out of
    /// Abort for a query issued after `at`, and no Abort has been seen since.
    pub(crate) fn non_abort_proven_after(&self, board: Board, at: Instant) -> bool {
        index(board).is_some_and(|i| {
            let register = self.register.lock().unwrap();
            let row = &register.rows[i];
            !row.aborted && row.non_abort_query_after.is_some_and(|after| after > at)
        })
    }
    pub(crate) fn mirror_proof(&self) -> (u8, u8, [u16; 7], u64) {
        let register = self.register.lock().unwrap();
        let (active, proven) = Self::masks_at(&register, Instant::now());
        let ages = std::array::from_fn(|i| {
            register.rows[i]
                .proof_after
                .and_then(|at| u16::try_from(at.elapsed().as_millis()).ok())
                .filter(|age| *age != u16::MAX)
                .unwrap_or(u16::MAX)
        });
        (active, proven, ages, register.abort_revision)
    }
    /// Only the authenticated primary-mirror consumer calls this. Empty/stale
    /// masks never clear; local observations require a conservatively later
    /// actual query, not simply a newly received mirror frame.
    pub(crate) fn observe_authenticated_mirror(
        &self,
        active: u8,
        proven: u8,
        ages: [u16; 7],
        transit_ms: u64,
    ) {
        let now = Instant::now();
        let mut register = self.register.lock().unwrap();
        if register.history_frozen {
            return;
        }
        let mut changed = false;
        for (i, age) in ages.iter().enumerate() {
            let mut clear_unknown = false;
            let mut raised = None;
            let mut exited = None;
            if active & (1 << i) != 0 {
                register.history_enrolled |= 1 << i;
            }
            let row = &mut register.rows[i];
            if active & (1 << i) != 0 {
                if !row.aborted {
                    row.aborted = true;
                    crate::comms::note_board_abort_shown(i);
                    row.last_abort = Some(now);
                    row.abort_revision = row.abort_revision.saturating_add(1);
                    row.first_abort_ms = crate::telemetry_task::get_current_timestamp_ms();
                    raised = Some(row.first_abort_ms);
                    row.proof_after = None;
                    row.accepted_non_abort = false;
                    changed = true;
                }
            } else if proven & (1 << i) != 0 && *age != u16::MAX {
                let age = u64::from(ages[i]).saturating_add(transit_ms);
                if age <= proof_ttl().as_millis() as u64
                    && let Some(after) = now.checked_sub(Duration::from_millis(age))
                    && row.last_local_abort.is_none_or(|abort| after > abort)
                {
                    changed |= row.aborted;
                    if !row.accepted_non_abort {
                        exited = Some(row.alert_episode);
                    }
                    row.accepted_non_abort = true;
                    row.aborted = false;
                    row.proof_after = Some(after);
                    clear_unknown = true;
                }
            }
            if let Some(first) = raised {
                let episode =
                    register
                        .alert_edges
                        .push(BOARDS[i], AlertEdgeKind::Raised, None, first, None);
                register.rows[i].alert_episode = episode;
            }
            if let Some(episode) = exited {
                register.alert_edges.push(
                    BOARDS[i],
                    AlertEdgeKind::AcceptedExit,
                    episode,
                    crate::telemetry_task::get_current_timestamp_ms(),
                    None,
                );
            }
            if clear_unknown {
                changed |= register.history_unknown & (1 << i) != 0;
                register.history_unknown &= !(1 << i);
            }
        }
        if changed {
            register.abort_revision = register.abort_revision.saturating_add(1);
            self.abort_counter
                .store(register.abort_revision, Ordering::Release);
            register.version = register.version.saturating_add(1);
        }
        drop(register);
        self.notify_changed();
    }
    pub(crate) fn request_queries(&self, mask: u8) {
        if mask != 0 {
            self.demand.fetch_or(mask & 0x7f, Ordering::AcqRel);
            self.query_needed.notify_one();
        }
    }
    /// Ask the umbilical boards for prompt readback of an Abort just sent.
    pub(crate) fn request_abort_confirmation(&self) {
        self.abort_sent.store(true, Ordering::Release);
        self.query_needed.notify_one();
    }
    pub(crate) fn take_abort_confirmation(&self) -> bool {
        self.abort_sent.swap(false, Ordering::AcqRel)
    }
    pub(crate) fn take_queries(&self) -> u8 {
        self.demand.swap(0, Ordering::AcqRel)
    }
    pub(super) fn masks_at(register: &Register, now: Instant) -> (u8, u8) {
        let mut aborted = 0;
        let mut proven = 0;
        for (i, row) in register.rows.iter().enumerate() {
            if row.aborted {
                aborted |= 1 << i;
            } else if row.proof_after.is_some_and(|after| {
                now.checked_duration_since(after)
                    .is_some_and(|age| age <= proof_ttl())
            }) {
                proven |= 1 << i;
            }
        }
        (aborted, proven)
    }
    pub(crate) fn masks(&self) -> (u8, u8) {
        Self::masks_at(&self.register.lock().unwrap(), Instant::now())
    }
    /// Aborted boards that are still present: seen recently, or whose Abort
    /// report is itself recent. `seen` comes from `present_mask`.
    /// Aborted boards that block Launch: present (or recently aborted) and part
    /// of this mode. A test fire runs without the AV bay, so an aborted FC, RF
    /// or PB stays reported but cannot hold the stand's Launch.
    pub(super) fn launch_abort_mask_at(register: &Register, seen: u8, now: Instant) -> u8 {
        let (aborted, _) = Self::masks_at(register, now);
        let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
        scope
            & register.rows.iter().enumerate().fold(0, |mask, (i, row)| {
                let recent = row.last_abort.is_some_and(|at| {
                    now.checked_duration_since(at)
                        .is_none_or(|age| age <= ABORT_PRESENCE_TTL)
                });
                if aborted & (1 << i) != 0 && (seen & (1 << i) != 0 || recent) {
                    mask | (1 << i)
                } else {
                    mask
                }
            })
    }
    pub(super) fn clear_unreset(&self, bit: u8) {
        let mut register = self.register.lock().unwrap();
        if register.unreset & bit != 0 {
            register.unreset &= !bit;
            register.version = register.version.saturating_add(1);
            drop(register);
            self.changed.notify_waiters();
        }
    }
    pub(crate) fn launch_abort_mask(&self, state: &AppState) -> u8 {
        let seen = present_mask(state);
        Self::launch_abort_mask_at(&self.register.lock().unwrap(), seen, Instant::now())
    }
    /// Shared linearization with actual ingress. Only prebuilt SDK queue
    /// admission or the pure model effect is permitted here, never a flush,
    /// callback, journal, GSE/state lookup or await. Public437 RX callbacks run
    /// after its core guard is dropped; held-core/reentrant tests protect that.
    /// Strict proof view; optional HITL admission is selected separately.
    pub(crate) fn ignition_pair_current(&self) -> bool {
        self.ignition_pair_current_ahead(crate::ignition_pair::REQUIRED_MASK, Duration::ZERO)
    }
    /// The strict proof for only the `required` members of the pair (HITL
    /// leaves an absent board out), still fresh `ahead` from now. No board may
    /// report Abort either way. Contention reads as no proof.
    pub(crate) fn ignition_pair_current_ahead(&self, required: u8, ahead: Duration) -> bool {
        let Ok(register) = self.register.try_lock() else {
            return false;
        };
        Self::ignition_pair_at(&register, required, Instant::now() + ahead)
    }
    /// The same proof for the Launch admission sites: they wait for the
    /// register (as `admit_launch` does), so another reader holding it for an
    /// instant is not taken for a missing proof once the intent is saved.
    pub(crate) fn launch_pair_current_ahead(&self, required: u8, ahead: Duration) -> bool {
        Self::ignition_pair_at(
            &self.register.lock().unwrap(),
            required,
            Instant::now() + ahead,
        )
    }
    pub(super) fn ignition_pair_at(register: &Register, required: u8, at: Instant) -> bool {
        let (aborted, proven) = Self::masks_at(register, at);
        !register.history_frozen
            && register.abort_revision != u64::MAX
            && aborted == 0
            && proven & required == required
    }
    /// Direct sequence admission adds no Launch/retraction/history mutation.
    /// Caller owns the original Stop/reset context; callback is SDK.try only.
    pub(crate) fn admit_ignition<T>(
        &self,
        revision: u64,
        require_fresh: bool,
        admit: impl FnOnce() -> T,
    ) -> Result<T, &'static str> {
        let register = self
            .register
            .try_lock()
            .map_err(|_| "Ignition board proof owner busy")?;
        if register.history_frozen
            || register.abort_revision == u64::MAX
            || register.abort_revision != revision
        {
            return Err("Ignition context changed; no new sequence was admitted");
        }
        let (aborted, proven) = Self::masks_at(&register, Instant::now());
        if aborted != 0
            || require_fresh
                && proven & crate::ignition_pair::REQUIRED_MASK
                    != crate::ignition_pair::REQUIRED_MASK
        {
            return Err(crate::ignition_pair::PAIR_PROOF_REFUSAL);
        }
        let result = admit();
        drop(register);
        Ok(result)
    }
    pub(crate) fn admit_launch<T>(
        &self,
        state: &AppState,
        required: u8,
        revision: u64,
        admit: impl FnOnce() -> T,
    ) -> Result<T, String> {
        self.admit_launch_ahead(state, required, revision, Duration::ZERO, admit)
    }
    /// `admit_launch` with board-state proofs that stay fresh `ahead` from now.
    pub(crate) fn admit_launch_ahead<T>(
        &self,
        state: &AppState,
        required: u8,
        revision: u64,
        ahead: Duration,
        admit: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let seen = present_mask(state);
        let register = self.register.lock().unwrap();
        if state.shutdown_requested.load(Ordering::Acquire) || register.history_frozen {
            return Err("Ground station is shutting down".into());
        }
        if !crate::runtime_mode::is_hitl()
            && let Some(error) = self.history_failure()
        {
            return Err(format!("Abort history unavailable: {error}"));
        }
        let unknown = required_unknown_mask(state, register.history_unknown);
        if unknown != 0 {
            self.request_queries(unknown);
            return Err(format!(
                "Fresh actual state required because saved history is missing or was not clean for {}.",
                board_names(unknown)
            ));
        }
        let (_, proven) = Self::masks_at(&register, Instant::now() + ahead);
        let aborted = Self::launch_abort_mask_at(&register, seen, Instant::now());
        if aborted != 0 {
            drop(register);
            return Err(format!(
                "Launch disabled: {} report Abort.",
                board_names(aborted)
            ));
        }
        let unreset = register.unreset & seen;
        if unreset != 0 {
            return Err(unreset_message(unreset));
        }
        if register.abort_revision == u64::MAX || register.abort_revision != revision {
            return Err("A board Abort superseded this launch intent; prepare a new launch".into());
        }
        if required & !proven != 0 {
            self.request_queries(required & !proven);
            return Err(format!(
                "Fresh actual state required for {}. Query then prepare a new launch.",
                board_names(required & !proven)
            ));
        }
        let motion = crate::actuator_plumbing::retraction_gate(state);
        if !motion.allowed {
            return Err(motion.message);
        }
        Ok(admit())
    }
    pub(crate) fn snapshot(&self, required: u8) -> Snapshot {
        let register = self.register.lock().unwrap();
        let version = register.version;
        let rows = register.rows;
        let history_unknown = register.history_unknown;
        let (_, proven) = Self::masks_at(&register, Instant::now());
        drop(register);
        let mut out = Snapshot {
            version,
            history_error: self.history_failure(),
            ..Default::default()
        };
        let scope = crate::board_recovery::scope::mode_scope(crate::station_mode::local_mode());
        for (i, board) in BOARDS.into_iter().enumerate() {
            // Boards outside this mode (the AV bay in a test fire) report nothing.
            if scope & (1 << i) == 0 {
                continue;
            }
            if history_unknown & (1 << i) != 0 {
                out.history_unknown_boards.push(board.sender_id().into());
            }
            if required & (1 << i) != 0 {
                out.required_boards.push(board.sender_id().into());
                if proven & (1 << i) == 0 {
                    out.missing_required_state.push(board.sender_id().into());
                }
            }
            if rows[i].aborted {
                out.active_errors.push(ActiveError{source:format!("board_abort:{}",board.sender_id()),
                board:board.sender_id().into(),board_label:board.as_str().into(),timestamp_ms:rows[i].first_abort_ms,
                message:format!("{} reports Abort. New launch is disabled until a fresh actual non-Abort state is confirmed.",board.as_str()),launch_blocking:true,
                dismissible:crate::runtime_mode::is_hitl()});
            }
        }
        out
    }
    pub(crate) fn take_alert_edges(&self) -> ([Option<AlertEdge>; ALERT_EDGE_CAPACITY], bool) {
        let mut register = self.register.lock().unwrap();
        let entries = std::mem::replace(
            &mut register.alert_edges.entries,
            [None; ALERT_EDGE_CAPACITY],
        );
        register.alert_edges.len = 0;
        (entries, register.alert_edges.incomplete)
    }
}
