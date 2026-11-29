//! `AppState`: the launch clock, DAQ launch log and HITL interlocks.

use super::*;

impl AppState {
    pub fn launch_clock_snapshot(&self) -> LaunchClockMsg {
        self.launch_clock.lock().unwrap().clone()
    }
    /// UI projection only; never changes canonical anchors or publishes DAQ traffic.
    pub fn launch_clock_presentation_snapshot(&self) -> LaunchClockMsg {
        telemetry_task::procedure_clock::now().presentation(&self.launch_clock_snapshot())
    }
    pub fn set_launch_clock(&self, launch_clock: LaunchClockMsg) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        // Reading an unchanged clock has no journal, session, or SDK effects.
        // Some serialized state-policy callers already hold DISPATCH; do not
        // reacquire it for a transition which cannot change the clock.
        {
            let current = self.launch_clock.lock().unwrap();
            if monotonic_launch_clock_update(&current, launch_clock.clone()) == *current {
                return;
            }
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.set_launch_clock_admitted(launch_clock, &claim);
    }
    pub(super) fn set_launch_clock_admitted(
        &self,
        launch_clock: LaunchClockMsg,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        if crate::rrls::is_rrls() {
            return;
        }
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let next = monotonic_launch_clock_update(&current, launch_clock);
        if *current == next {
            return;
        }

        let committed = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.update_primary(next.clone(), clock_now.timestamp_ms(), mono)
        };
        let next = match committed {
            Ok(record) => record.clock,
            Err(error) => {
                drop(current);
                self.add_notification(format!("Launch clock was not saved: {error}"));
                return;
            }
        };
        if *current == next {
            return;
        }
        *current = next.clone();
        drop(current);
        if next.kind != LaunchClockKind::Idle {
            // The countdown holds mode changes from here; the sent Launch,
            // checked before the clock, no longer needs to.
            self.launch_mode_gate.clear_sent();
        }
        self.publish_daq_launch_clock(&next, claim);
        let _ = self.launch_clock_tx.send(next);
    }
    pub fn reset_launch_clock(&self) {
        if let Err(error) = self.try_reset_launch_clock() {
            self.add_notification(format!("T clock reset failed: {error}"));
        }
    }
    pub fn try_reset_launch_clock(&self) -> anyhow::Result<()> {
        self.reset_clock_if_expected(None)
    }
    pub fn try_reset_expected_launch_clock(
        &self,
        expected: &crate::launch_history::ClockRecord,
    ) -> anyhow::Result<()> {
        self.reset_clock_if_expected(Some(expected))
    }
    pub(super) fn reset_clock_if_expected(
        &self,
        expected: Option<&crate::launch_history::ClockRecord>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !crate::rrls::is_rrls(),
            "Only the primary GroundStation can reset T clock"
        );
        let generation = crate::gse::automatic_generation(self);
        let claim = crate::gse::claim_operator_dispatch(self, generation).ok_or_else(|| {
            anyhow::anyhow!("Recovery admission is closed; T clock was not reset")
        })?;
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let next = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            match expected {
                Some(expected) => {
                    history.reset_expected_primary(expected, clock_now.timestamp_ms(), mono)?
                }
                None => history.reset_primary(clock_now.timestamp_ms(), mono)?,
            }
            .clock
        };
        self.clear_launch_sequence_command_pending();
        self.launch_mode_gate.clear_sent();
        *current = next.clone();
        drop(current);
        // A T-clock reset (also part of Reset all boards) starts a new flight.
        crate::flight_maxima::reset();
        self.publish_daq_launch_clock(&next, &claim);
        let _ = self.launch_clock_tx.send(next);
        Ok(())
    }
    pub fn apply_primary_launch_clock(
        &self,
        record: crate::launch_history::ClockRecord,
    ) -> anyhow::Result<bool> {
        let clock_now = telemetry_task::procedure_clock::now();
        let mut current = self.launch_clock.lock().unwrap();
        let changed = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.apply_primary(record.clone(), true, clock_now.timestamp_ms(), mono)?
        };
        // A newer clock from the primary's station-state broadcast stays on
        // screen; this slower signed reply only updates the journal.
        if changed && !crate::station_state::clock_newer_than(&record) {
            *current = record.clock.clone();
            drop(current);
            let _ = self.launch_clock_tx.send(record.clock);
        }
        Ok(changed)
    }
    pub fn confirm_new_launch_cycle(&self) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.confirm_new_launch_cycle_admitted(&claim);
    }
    pub(super) fn confirm_new_launch_cycle_admitted(
        &self,
        _claim: &crate::gse::OperatorDispatchClaim,
    ) {
        if crate::rrls::is_rrls() {
            return;
        }
        let clock_now = telemetry_task::procedure_clock::now();
        let result = {
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            history.confirm_new_launch_cycle(clock_now.timestamp_ms(), mono)
        };
        if let Err(error) = result {
            self.add_notification(format!("New launch clock session was not saved: {error}"));
        }
    }
    pub fn begin_daq_launch_log(&self) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.confirm_new_launch_cycle_admitted(&claim);
        // Rotate at command acceptance, without starting the UI clock before
        // Valve confirms the sequence. Its ACK/pilot report corrects T0 later.
        self.publish_daq_launch_clock(
            &launch_countdown_clock(telemetry_task::procedure_clock::timestamp_ms()),
            &claim,
        );
    }
    /// Run `publish` with this thread's DAQ launch-clock publication held
    /// back: it writes the network-variable file, which a caller under the
    /// dispatch gate must not wait for. Returns `publish`'s value and whether
    /// a publication was held back; the caller then makes it with
    /// `publish_current_daq_launch_clock` once the gate is released.
    pub(crate) fn deferring_daq_launch_clock<T>(publish: impl FnOnce() -> T) -> (T, bool) {
        let outer = DEFERRED_DAQ_CLOCK.with(|deferred| deferred.replace(Some(false)));
        let value = publish();
        let held = DEFERRED_DAQ_CLOCK.with(|deferred| deferred.replace(outer)) == Some(true);
        (value, held)
    }
    /// The held-back DAQ launch-clock publication: the clock in force now,
    /// so a newer one published meanwhile is never replaced by an older one.
    pub(crate) fn publish_current_daq_launch_clock(
        &self,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        let clock = self.launch_clock_snapshot();
        self.publish_daq_launch_clock(&clock, claim);
    }
    pub(super) fn publish_daq_launch_clock(
        &self,
        clock: &LaunchClockMsg,
        _claim: &crate::gse::OperatorDispatchClaim,
    ) {
        // RRLS displays the primary's launch clock without creating a DAQ
        // recording session or asking its read-only router to publish one.
        if crate::rrls::is_rrls() {
            return;
        }
        if DEFERRED_DAQ_CLOCK.with(|deferred| deferred.get().is_some()) {
            DEFERRED_DAQ_CLOCK.with(|deferred| deferred.set(Some(true)));
            return;
        }
        let mut session = self.daq_log_session.lock().unwrap();
        if clock.kind == LaunchClockKind::Idle {
            *session = 0;
        } else if *session == 0 {
            *session = crate::network_variables::next_daq_log_session(
                clock.anchor_timestamp_ms.unwrap_or(1),
            );
        }
        if let Some(router) = self.topology_router.get()
            && let Err(error) = crate::network_variables::set_daq_log_clock(router, *session, clock)
        {
            self.add_notification(format!(
                "DAQ launch log clock could not be published: {error}"
            ));
        }
        if let Some((snapshot, stamp)) =
            crate::network_variables::persisted_daq_log_clock_with_revision()
        {
            let clock_now = telemetry_task::procedure_clock::now();
            let mut history = self.launch_history.lock().unwrap();
            let mono = history.monotonic_ms(clock_now.model_monotonic_ms());
            if let Err(error) = history.retain_daq(snapshot, stamp, clock_now.timestamp_ms(), mono)
            {
                drop(history);
                self.add_notification(format!("DAQ launch clock snapshot was not saved: {error}"));
            }
        }
    }
    pub fn try_begin_launch_sequence_command(&self) -> bool {
        self.launch_sequence_command_pending
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    pub fn clear_launch_sequence_command_pending(&self) {
        self.launch_sequence_command_pending
            .store(false, Ordering::SeqCst);
    }
    pub fn launch_indicator_latched(&self) -> bool {
        self.launch_indicator_latched.load(Ordering::SeqCst)
    }
    pub fn set_launch_indicator_latched(&self, latched: bool) {
        self.launch_indicator_latched
            .store(latched, Ordering::SeqCst);
    }
    pub fn abort_indicator_latched(&self) -> bool {
        self.abort_indicator_latched.load(Ordering::SeqCst)
    }
    pub fn set_abort_indicator_latched(&self, latched: bool) {
        if latched {
            crate::operator_command_resend::note_abort(self);
            crate::daq_dac::note_abort(self);
        }
        self.abort_indicator_latched
            .store(latched, Ordering::SeqCst);
    }
    pub fn hitl_button_interlock_enabled(&self) -> bool {
        self.hitl_button_interlock_enabled.load(Ordering::SeqCst)
    }
    pub fn toggle_hitl_button_interlock(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_button_interlock_enabled
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }
    pub fn hitl_launch_interlock_enabled(&self) -> bool {
        self.hitl_launch_interlock_enabled.load(Ordering::SeqCst)
    }
    pub fn toggle_hitl_launch_interlock(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_launch_interlock_enabled
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }
    pub(crate) fn hitl_safety_interlock_enabled(&self, index: usize) -> bool {
        self.hitl_safety_interlocks[index].load(Ordering::Acquire)
    }
    pub(crate) fn toggle_hitl_safety_interlock(&self, index: usize) -> bool {
        let mut enabled = false;
        self.board_abort.change_launch_context_if(|| {
            enabled = !self.hitl_safety_interlocks[index].fetch_xor(true, Ordering::AcqRel);
            true
        });
        enabled
    }
    pub(crate) fn board_state_proof_enforced(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(3)
        } else {
            true
        }
    }
    pub(crate) fn checklist_enforcement_enabled(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(1)
        } else {
            true
        }
    }
    pub(crate) fn supply_enforcement_enabled(&self) -> bool {
        if crate::runtime_mode::is_hitl() {
            self.hitl_safety_interlock_enabled(2)
        } else {
            true
        }
    }
    pub fn hitl_physical_launch_uses_ground_station(&self) -> bool {
        self.hitl_physical_launch_uses_ground_station
            .load(Ordering::SeqCst)
    }
    pub fn toggle_hitl_physical_launch_mode(&self) -> bool {
        let mut next = false;
        self.board_abort.change_launch_context_if(|| {
            next = !self
                .hitl_physical_launch_uses_ground_station
                .fetch_xor(true, Ordering::AcqRel);
            true
        });
        next
    }
    pub fn hitl_button_interlock_satisfied(&self) -> bool {
        if !self.hitl_button_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::ALL_BUTTONS_ENABLE_PIN)
            .unwrap_or(false)
    }
    pub fn hitl_launch_interlock_satisfied(&self) -> bool {
        if !self.hitl_launch_interlock_enabled() {
            return true;
        }
        self.gpio
            .read_input_pin(crate::gpio_panel::LAUNCH_ARM_PIN)
            .unwrap_or(false)
    }
    pub fn update_launch_clock_for_state(&self, next_state: FlightState, timestamp_ms: i64) {
        let generation = crate::gse::automatic_generation(self);
        if crate::rrls::is_rrls() {
            return;
        }
        let current = self.launch_clock_snapshot();
        let Some(next) = launch_clock_for_transition(&current, next_state, timestamp_ms) else {
            return;
        };
        if next == current {
            return;
        }
        let Some(claim) = crate::gse::claim_operator_dispatch(self, generation) else {
            return;
        };
        self.set_launch_clock_admitted(next, &claim);
    }
    pub(super) fn update_launch_clock_for_state_admitted(
        &self,
        next_state: FlightState,
        timestamp_ms: i64,
        claim: &crate::gse::OperatorDispatchClaim,
    ) {
        let current = self.launch_clock_snapshot();
        let Some(next) = launch_clock_for_transition(&current, next_state, timestamp_ms) else {
            return;
        };
        self.set_launch_clock_admitted(next, claim);
    }
}
