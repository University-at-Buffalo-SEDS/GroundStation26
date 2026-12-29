//! Valve capture history and the GSE `Runtime`: construction, configuration load and restore.

use super::*;

/// At most two semantic states can be admitted from one valve source tick.
/// A changed packet nonce cannot turn the same capture into a new sample.
/// At most one flip is admitted per source tick: A→B→A is conservatively
/// withheld even if it was a real second flip, because it is indistinguishable
/// from a re-nonced replay of the already-seen A capture.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ValveCaptureHistory {
    pub(super) source_ms: i64,
    pub(super) packet_ids: [u64; 2],
    /// Time-base epoch of `source_ms`: captures order by (epoch, timestamp).
    pub(super) source_epoch: u16,
    pub(super) seen_values: u8,
}
#[derive(Clone, Copy)]
pub(crate) struct ValveReceipt {
    /// Station network time at receipt in the source's own time base
    /// (`network_stamp::receipt_ms_for`): `network_ms - source` is the
    /// source's true age across network clock steps.
    pub network_ms: i64,
    /// Time-base epoch of the source timestamp; captures order by
    /// `(source_epoch, timestamp)`.
    pub source_epoch: u16,
    pub monotonic_at: Instant,
    pub simulation_ms: Option<u64>,
}
/// Prepared while the runtime mutex is held; no live evidence is changed until
/// the state-level command observation barrier admits this capture.
pub(crate) struct PreparedValveSource {
    pub age_ms: u64,
    pub(super) observation: Option<(usize, ValveCaptureHistory, ValveState, u64)>,
}
impl ValveCaptureHistory {
    pub(crate) fn source(&self) -> Stamp {
        Stamp::new(self.source_epoch, self.source_ms)
    }
    pub(crate) fn admit(
        &mut self,
        source: Stamp,
        receipt_ms: i64,
        now: u64,
        open: bool,
        packet_id: u64,
        previous_at: Option<u64>,
    ) -> Option<u64> {
        if source.ms < 0 {
            return None;
        }
        let value = usize::from(open);
        let bit = 1_u8 << value;
        let same_tick = self.seen_values != 0 && self.source() == source;
        if (same_tick && self.seen_values & bit != 0)
            || (0..2).any(|index| {
                self.seen_values & (1 << index) != 0 && self.packet_ids[index] == packet_id
            })
        {
            return None;
        }
        // Only the duplicate-timestamp part is bypassed for an unseen opposite
        // value. The unchanged UTC age, future, backwards and underflow checks
        // still run before either history or live state is committed.
        let mut previous = if same_tick || self.seen_values == 0 {
            None
        } else {
            Some(self.source())
        };
        let mut at = source_sample_at(Some(source), receipt_ms, now, &mut previous)?;
        if same_tick {
            let previous_at = previous_at?;
            now.checked_sub(previous_at)?;
            at = at.min(previous_at);
        }
        // Boot-time captures cannot be aged from UTC. An equal-tick exception
        // still retains its first capture anchor and the existing two-second
        // freshness bound; a late opposite value cannot rearm confirmation.
        if now.checked_sub(at)? > gse_sequence::VALVE_REPORT_FRESH_MS {
            return None;
        }
        if !same_tick {
            self.source_ms = source.ms;
            self.source_epoch = source.epoch;
            self.seen_values = 0;
            self.packet_ids = [0; 2];
        }
        self.seen_values |= bit;
        self.packet_ids[value] = packet_id;
        Some(at)
    }
}
pub struct Runtime {
    pub engine: Engine,
    pub(super) progress: crate::sequence_progress_stage::Stage,
    pub(super) progress_admission: Option<LaunchAdmission>,
    pub(super) progress_fill_target_kg: Option<f32>,
    pub(super) cold_flow: Option<cold_flow::Session>,
    /// The full fill and dump test (observes and records; see fill_dump).
    pub(super) fill_dump: fill_dump::Session,
    /// Operational qualification runtime; untouched (default) in HITL.
    pub(super) operational: operational::Operational,
    pub(super) clock: Instant,
    #[cfg(test)]
    pub(super) test_now_ms: Option<u64>,
    pub(super) pressure: Option<Sample>,
    pub(super) valve_pressure: Option<Sample>,
    pub(super) last_valve_pressure_source_ms: Option<Stamp>,
    pub(super) valve_pressure_epoch: u64,
    pub(super) turbocharge: Option<gse_sequence::turbocharge::Controller>,
    pub(super) turbo_evidence: Option<gse_sequence::turbocharge::Evidence>,
    pub(super) turbo_inventory_pending: bool,
    pub(super) turbo_binding: Option<serde_json::Value>,
    #[cfg(test)]
    pub(super) turbo_audit_path: Option<std::path::PathBuf>,
    pub(super) valves: [Option<ValveState>; 5],
    pub(super) mass: Option<Sample>,
    pub(super) mass_calibration: Option<[u8; 32]>,
    pub(super) last_mass_source_ms: Option<Stamp>,
    pub(super) mass_source_epoch: u64,
    pub(super) last_pressure_source_ms: Option<Stamp>,
    pub(super) last_valve_captures: [ValveCaptureHistory; 5],
    pub(super) fill_cutoff: crate::sequences::FillCutoff,
    pub(super) fill_trim: Option<gse_sequence::fill_trim::Controller>,
    pub(super) ground_station_control: bool,
    pub(super) phase_control_revision: u64,
    pub(crate) manual_control: bool,
    pub(super) effects_queued: bool,
    pub(super) overpressure: overpressure::Protection,
    pub(super) auto_vent: auto_vent::Monitor,
    /// The fixed 8.9 kg fill mass limit and its ignore switch.
    pub(crate) mass_lock: mass_lock::MassLock,
}
impl Default for Runtime {
    fn default() -> Self {
        // RUNTIME-MODE-BOOT: the shared-checklist preflight runs when the
        // runtime is first built (boot), and only outside HITL.
        #[cfg(not(test))]
        if !crate::runtime_mode::is_hitl() {
            crate::checklists::paired::preflight();
        }
        Self {
            engine: station_engine(),
            progress: Default::default(),
            progress_admission: None,
            progress_fill_target_kg: None,
            cold_flow: None,
            fill_dump: Default::default(),
            operational: Default::default(),
            clock: Instant::now(),
            #[cfg(test)]
            test_now_ms: None,
            pressure: None,
            valve_pressure: None,
            last_valve_pressure_source_ms: None,
            valve_pressure_epoch: 0,
            turbocharge: None,
            turbo_evidence: None,
            turbo_inventory_pending: false,
            turbo_binding: None,
            #[cfg(test)]
            turbo_audit_path: None,
            valves: [None; 5],
            mass: None,
            mass_calibration: None,
            last_mass_source_ms: None,
            mass_source_epoch: 0,
            last_pressure_source_ms: None,
            last_valve_captures: [ValveCaptureHistory::default(); 5],
            fill_cutoff: Default::default(),
            fill_trim: None,
            ground_station_control: true,
            phase_control_revision: 0,
            manual_control: false,
            effects_queued: false,
            overpressure: Default::default(),
            auto_vent: Default::default(),
            mass_lock: Default::default(),
        }
    }
}
// Valid network UTC captures retain their source age. Unsynchronized boot
// counters retain receipt-time compatibility, but replaying the same capture
// must never manufacture a new settled sample or renew its freshness.
//
// `receipt` is station network time in the source's own time base, so
// `receipt - source.ms` is the capture's true age across network clock steps;
// captures order by (epoch, timestamp), so a capture made after a step back
// is newer and a late copy from before the step is older.
pub(super) fn source_sample_at(
    source: Option<Stamp>,
    receipt: i64,
    now: u64,
    previous: &mut Option<Stamp>,
) -> Option<u64> {
    const UTC_2020_MS: i64 = crate::network_stamp::UTC_2020_MS;
    let Some(source) = source.filter(|v| v.ms >= 0) else {
        return Some(now);
    };
    if *previous == Some(source) {
        return None;
    }
    let at = if source.ms >= UTC_2020_MS && receipt >= UTC_2020_MS {
        let delta = receipt.checked_sub(source.ms)?;
        // Network clocks may lead by a small synchronization/receipt jitter.
        // Clamp only a bounded100 ms lead, never a materially future capture.
        if delta < -100 {
            return None;
        }
        let age = delta.max(0) as u64;
        if age > gse_sequence::VALVE_REPORT_FRESH_MS
            || previous.is_some_and(|old| old.ms >= UTC_2020_MS && source < old)
        {
            return None;
        }
        now.checked_sub(age)?
    } else {
        now
    };
    *previous = Some(source);
    Some(at)
}
/// The capture age `source_sample_at` admits for a fresh report (tests).
#[cfg(test)]
pub(crate) fn source_age_for_test(source: Stamp, receipt: i64) -> Option<u64> {
    source_sample_at(Some(source), receipt, 1_000_000, &mut None).map(|at| 1_000_000 - at)
}
pub(super) fn scalar_capture_at(
    clock: Instant,
    processing_now: u64,
    source: Option<i64>,
    receipt: ValveReceipt,
    previous: &mut Option<Stamp>,
) -> Option<u64> {
    let source = source.map(|ms| Stamp::new(receipt.source_epoch, ms));
    let received_at = match receipt.simulation_ms {
        Some(at) => at,
        None => u64::try_from(
            receipt
                .monotonic_at
                .checked_duration_since(clock)?
                .as_millis(),
        )
        .ok()?,
    };
    let mut next = *previous;
    let captured = source_sample_at(source, receipt.network_ms, received_at, &mut next)?;
    if processing_now.checked_sub(captured)? > gse_sequence::VALVE_REPORT_FRESH_MS {
        return None;
    }
    *previous = next;
    Some(captured)
}
pub(super) fn sequence_clock_ms(elapsed_ms: u64, simulated_ms: Option<u64>) -> u64 {
    simulated_ms.unwrap_or(elapsed_ms)
}
impl Runtime {
    /// Retire transient automation ownership after a Stop-authoritative event.
    /// Keep fault/evidence/history and real abort-worker leases unchanged.
    pub(super) fn retire_automation_owner_for_stop(&mut self) {
        if let Some(mut controller) = self.fill_trim.take() {
            controller.cancel();
        }
        if !crate::runtime_mode::is_hitl() {
            self.operational.running = false;
            self.operational.target_reached = None;
            self.operational.last_correction_ms = None;
            self.operational.qd = QdWait::default();
            self.operational.qd_launch_admission = None;
        }
    }

    pub(super) fn cancel_automation_for_manual(&mut self) {
        self.progress.complete(
            crate::sequence_progress_projection::TerminalProof::Interrupted,
            crate::sequence_progress_service::now_ms(),
        );
        self.turbocharge = None;
        self.turbo_evidence = None;
        self.manual_control = true;
        let faulted = self.engine.status.phase == Phase::Fault;
        self.engine.manual_override();
        if faulted {
            self.engine.status.phase = Phase::Fault;
            self.engine.claimed = true;
        }
        self.fill_cutoff.reset();
        if let Some(mut controller) = self.fill_trim.take() {
            controller.cancel();
        }
        if !crate::runtime_mode::is_hitl() {
            self.operational.running = false;
            self.operational.target_reached = None;
            self.operational.last_correction_ms = None;
            self.operational.qd = QdWait::default();
            self.operational.qd_launch_admission = None;
        }
    }
    /// Actual valve reports and their source ages; command intent is never evidence.
    pub(crate) fn mirror_valves(&self) -> [Option<(bool, u64)>; 5] {
        let now = self.now();
        self.valves
            .map(|value| value.map(|v| (v.open, now.saturating_sub(v.at_ms))))
    }

    /// A response is current observed feedback, independent of whether the
    /// sequence engine ticked (external fill trim owns its own controller).
    /// Copy only: command targets, engine state and controller ownership stay put.
    pub(super) fn presentation_status_at(
        &self,
        now_ms: u64,
        prelaunch: bool,
        interlock: bool,
    ) -> gse_sequence::Status {
        let mut status = self.engine.status.clone();
        status.valves = completion_valve_snapshot(self.input_at(now_ms, prelaunch, interlock));
        status
    }

    /// Imported calibration must not invalidate an active or already-qualified
    /// procedure. Retain it as pending until the operator returns to Idle and
    /// explicitly clears qualification. Never clear evidence automatically.
    pub fn calibration_import_allowed(&self) -> bool {
        if cold_flow::runtime_active(self) {
            return false;
        }
        if crate::runtime_mode::is_hitl() {
            false
        } else {
            self.engine.status.phase == Phase::Idle
                && !self.engine.active()
                && self.operational.saved.qualification.stage()
                    == gse_sequence::qualification::MissionStage::Idle
                && ![
                    Milestone::SelfTest,
                    Milestone::NitrogenTest,
                    Milestone::FillTarget,
                ]
                .into_iter()
                .any(|m| self.operational.saved.qualification.completed(m))
        }
    }
    pub(crate) fn checklist_definition_edit_allowed(&self) -> bool {
        self.calibration_import_allowed()
            && !self.operational.running
            && self.operational.saved.pending_checklists.is_empty()
            && self.operational.saved.qualification.fault().is_none()
    }
    pub(crate) fn checklist_template_bound(&self) -> bool {
        crate::checklists::paired::qualification_allowed(
            self.operational.saved.checklist_digest.as_deref(),
            self.operational.has_checklist_evidence(),
        )
    }
    pub(super) fn fresh_mass(&self, now_ms: u64) -> Option<Sample> {
        self.mass
            .filter(|m| m.at_ms <= now_ms && now_ms - m.at_ms <= 2000)
    }
    pub fn observe_mass(&mut self, value: Option<f32>) {
        self.mass_calibration = None;
        self.last_mass_source_ms = None;
        self.mass = value.filter(|v| v.is_finite()).map(|value| Sample {
            value,
            at_ms: self.now(),
        });
    }
    pub(crate) fn observe_mass_source(
        &mut self,
        value: Option<f32>,
        source_ms: Option<i64>,
        receipt: ValveReceipt,
        calibration: [u8; 32],
    ) {
        if source_ms.is_some_and(|value| value < 0) {
            self.mass = None;
            self.mass_calibration = None;
            return;
        }
        if source_ms
            .map(|ms| Stamp::new(receipt.source_epoch, ms))
            .zip(self.last_mass_source_ms)
            .is_some_and(|(new, old)| {
                new < old && (new.ms < 1_577_836_800_000 || old.ms < 1_577_836_800_000)
            })
        {
            self.mass_source_epoch = self.mass_source_epoch.saturating_add(1);
            self.turbo_evidence = None;
        }
        if let Some(at_ms) = scalar_capture_at(
            self.clock,
            self.now(),
            source_ms,
            receipt,
            &mut self.last_mass_source_ms,
        ) {
            self.mass_calibration = value.filter(|v| v.is_finite()).map(|_| calibration);
            self.mass = value
                .filter(|v| v.is_finite())
                .map(|value| Sample { value, at_ms });
        }
    }
    pub(crate) fn observe_pressure_source(
        &mut self,
        value: Option<f32>,
        source_ms: Option<i64>,
        receipt: ValveReceipt,
    ) {
        if let Some(at_ms) = source_sample_at(
            source_ms.map(|ms| Stamp::new(receipt.source_epoch, ms)),
            receipt.network_ms,
            self.now(),
            &mut self.last_pressure_source_ms,
        ) {
            self.pressure = value
                .filter(|v| v.is_finite())
                .map(|value| Sample { value, at_ms });
            self.mass_lock.observe_tank_pressure(self.pressure);
        }
    }
    /// Test only: the station clock, and setting it.
    #[cfg(test)]
    pub(crate) fn now_for_test(&self) -> u64 {
        self.now()
    }
    #[cfg(test)]
    pub(crate) fn set_now_for_test(&mut self, now: Option<u64>) {
        self.test_now_ms = now;
    }
    pub(super) fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.test_now_ms {
            return now;
        }
        sequence_clock_ms(
            self.clock.elapsed().as_millis() as u64,
            crate::simulation_clock_ms(),
        )
    }
    pub fn observe_pressure(&mut self, value: Option<f32>) {
        self.pressure = value.filter(|p| p.is_finite()).map(|value| Sample {
            value,
            at_ms: self.now(),
        });
        self.mass_lock.observe_tank_pressure(self.pressure);
    }
    #[cfg(test)]
    pub(crate) fn observe_valve_source(
        &mut self,
        key: u8,
        open: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: ValveReceipt,
    ) -> Option<u64> {
        let processing_now = self.now();
        self.observe_valve_source_at(key, open, source_ms, packet_id, receipt, processing_now)
    }

    pub(crate) fn prepare_valve_source(
        &self,
        key: u8,
        open: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: ValveReceipt,
    ) -> Option<PreparedValveSource> {
        self.prepare_valve_source_at(key, open, source_ms, packet_id, receipt, self.now())
    }

    pub(crate) fn commit_valve_source(&mut self, prepared: PreparedValveSource, admitted: bool) {
        if let Some((index, mut history, sample, packet_id)) = prepared.observation {
            if admitted {
                self.valves[index] = Some(sample);
            } else {
                // A pre-target tick must not gain a new receipt anchor through
                // another nonce or its opposite value. Keep only this bounded
                // replay floor; prior live safety observations stay unchanged.
                for value in 0..2 {
                    if history.seen_values & (1 << value) == 0 {
                        history.packet_ids[value] = packet_id;
                    }
                }
                history.seen_values = 3;
            }
            self.last_valve_captures[index] = history;
        }
    }

    #[cfg(test)]
    pub(super) fn observe_valve_source_at(
        &mut self,
        key: u8,
        open: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: ValveReceipt,
        processing_now: u64,
    ) -> Option<u64> {
        let prepared =
            self.prepare_valve_source_at(key, open, source_ms, packet_id, receipt, processing_now)?;
        let age = prepared.age_ms;
        self.commit_valve_source(prepared, true);
        Some(age)
    }

    pub(super) fn prepare_valve_source_at(
        &self,
        key: u8,
        open: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: ValveReceipt,
        processing_now: u64,
    ) -> Option<PreparedValveSource> {
        let Some(index) = KEYS.iter().position(|candidate| *candidate == key) else {
            return Some(PreparedValveSource {
                age_ms: 0,
                observation: None,
            });
        };
        // Use the receipt clock captured before waiting for the GSE mutex.
        // Processing or lock delay must never renew capture freshness.
        let now = match receipt.simulation_ms {
            Some(now) => now,
            None => u64::try_from(
                receipt
                    .monotonic_at
                    .checked_duration_since(self.clock)?
                    .as_millis(),
            )
            .ok()?,
        };
        let mut history = self.last_valve_captures[index];
        let at_ms = history.admit(
            Stamp::new(receipt.source_epoch, source_ms),
            receipt.network_ms,
            now,
            open,
            packet_id,
            self.valves[index].map(|sample| sample.at_ms),
        )?;
        // Waiting for the mutex may have consumed the original freshness
        // budget. Do not acknowledge or poison replay history with a capture
        // that was fresh at receipt but stale (or future) at processing time.
        if processing_now.checked_sub(at_ms)? > gse_sequence::VALVE_REPORT_FRESH_MS {
            return None;
        }
        Some(PreparedValveSource {
            age_ms: now.checked_sub(at_ms)?,
            observation: Some((index, history, ValveState { open, at_ms }, packet_id)),
        })
    }
    #[cfg(test)]
    pub fn observe_valve(&mut self, key: u8, open: bool) {
        if let Some(i) = KEYS.iter().position(|k| *k == key) {
            self.valves[i] = Some(ValveState {
                open,
                at_ms: self.now(),
            });
        }
    }
    pub(super) fn input(&self, prelaunch: bool, interlock: bool) -> Inputs {
        self.input_at(self.now(), prelaunch, interlock)
    }
    /// Pure copy shared with presentation; the caller supplies the already sampled clock.
    pub(super) fn input_at(&self, now_ms: u64, prelaunch: bool, interlock: bool) -> Inputs {
        Inputs {
            now_ms,
            pressure: if self.turbo_inventory_pending
                && matches!(
                    self.engine.status.phase,
                    Phase::Turbocharge | Phase::PauseSetup | Phase::Paused
                ) {
                self.valve_pressure
            } else {
                self.pressure
            },
            valves: self.valves,
            prelaunch,
            interlock,
        }
    }
}
pub(super) fn prelaunch(state: &AppState) -> bool {
    prelaunch_flight_state(*state.state.lock().unwrap())
}
pub(crate) fn prelaunch_flight_state(state: FlightState) -> bool {
    if crate::runtime_mode::is_hitl() && matches!(state, FlightState::Startup | FlightState::Armed)
    {
        return true;
    }
    matches!(
        state,
        FlightState::Idle
            | FlightState::Armed
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
    )
}
pub(super) fn config_path() -> std::path::PathBuf {
    std::env::var_os("GS_GSE_CONFIG")
        .map(Into::into)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/gse_sequence.json")
        })
}
pub(crate) fn persist_settings(config: &Config) -> Result<(), String> {
    config.validate_settings()?;
    let path = config_path();
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("upload");
    let mut persisted = config.clone();
    persisted.dry_self_test_confirmed = false;
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(&persisted).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}
/// A fresh engine for the station mode in force: test fire keeps the original
/// fill-resume deadband (formerly gse_sequence's legacy_resume_deadband
/// feature, enabled only by the test-fire build).
pub(super) fn station_engine() -> Engine {
    let mut engine = Engine::default();
    // The integrated ground test fills like a test fire.
    engine.legacy_resume_deadband = crate::runtime_mode::is_test_fire_or_igt();
    engine
}
pub fn initialize(state: &AppState) {
    turbocharge::restore_pending_inventory(state);
    restore_operational(state);
    load_config(state);
    // A tank locked at the fill mass limit stays locked through a restart.
    #[cfg(not(test))]
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .restore(mass_lock::lock_path());
}
/// Qualification restore and the automatic-abort latch, outside HITL only.
/// Runs at boot and again after an in-process switch (mode_switch.rs).
pub(super) fn restore_operational(state: &AppState) {
    if !crate::runtime_mode::is_hitl() {
        let path = std::env::var_os("GS_GSE_QUALIFICATION")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| config_path().with_file_name("gse_qualification.json"));
        let mut rt = state.gse.lock().unwrap();
        rt.operational.path = Some(path.clone());
        match operational::Saved::load(&path) {
            Ok(saved) => {
                if saved.qualification.nitrogen_satisfied() {
                    rt.engine.status.nitrogen_passed =
                        saved.qualification.completed(Milestone::NitrogenTest);
                    rt.engine.status.nitrogen_overridden =
                        saved.qualification.nitrogen_override().is_some();
                    rt.engine.status.self_test_locked = true;
                    rt.engine.status.baseline = saved.baseline.clone();
                    rt.engine.status.phase = Phase::Passed;
                    rt.engine.claimed = true;
                }
                if saved.qualification.stage() == gse_sequence::qualification::MissionStage::Fire {
                    rt.engine.claimed = true;
                    rt.engine.status.message = "Fire was already committed; manual reset is required before a new operation".into();
                }
                rt.operational.run_generation = saved.qualification.generation();
                // A claim made while a mode change reads the file stays latched.
                let claimed = rt.operational.saved.automatic_abort_claimed;
                rt.operational.saved = saved;
                rt.operational.saved.automatic_abort_claimed |= claimed;
                if let Err(error) = rt
                    .operational
                    .persist()
                    .and_then(|()| rt.operational.flush_checklists())
                {
                    log::error!(
                        "Qualification storage unavailable; automatic actions blocked: {error}"
                    );
                }
            }
            Err(error) => {
                rt.operational
                    .saved
                    .qualification
                    .latch(Fault::MissingTelemetry);
                rt.operational.persist_error = Some(error.clone());
                log::error!("Cannot restore GSE qualification; manual reset required: {error}");
            }
        }
    }
    if !crate::runtime_mode::is_hitl() {
        let claimed = {
            let mut rt = state.gse.lock().unwrap();
            let claimed = rt.operational.saved.automatic_abort_claimed;
            if claimed {
                rt.operational.running = false;
                rt.operational.startup_configured = true;
                rt.engine.claimed = true;
                rt.engine.status.phase = Phase::Fault;
                rt.engine.status.message =
                    "Automatic abort remains latched; clear GSE abort before another operation"
                        .into();
            }
            claimed
        };
        if claimed {
            state.set_local_flight_state(FlightState::Aborted);
        }
    }
}
impl Runtime {
    /// The engine checks fill admission, its pressure ceilings and Turbocharge
    /// against its own copy of the nitrous target, which starts at its
    /// built-in 750 psi. Adopt the configured target whenever no sequence owns
    /// the engine; a running or paused session keeps the target it started
    /// with. The station's sequence loop calls this every tick in every mode;
    /// Normal and test fire also copy it on their operational tick.
    pub(crate) fn adopt_nitrous_target(&mut self, target_psi: f32) {
        if !self.engine.active() {
            self.engine.nitrous_target_psi = target_psi;
        }
    }
}
pub(super) fn load_config(state: &AppState) {
    match std::fs::read(config_path())
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice::<Config>(&b).map_err(|e| e.to_string()))
    {
        Ok(mut config) => {
            config.dry_self_test_confirmed = false;
            state.gse.lock().unwrap().engine.config = config;
        }
        Err(err) => log::warn!(
            "GSE configuration not loaded; automatic actions require configuration: {err}"
        ),
    }
}
pub fn claimed(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    rt.engine.claimed || rt.manual_control
}
pub fn active(state: &AppState) -> bool {
    state.gse.lock().unwrap().engine.active()
}
// A filled-tank hold remains Engine-active after operational Fire is
// committed. Actual pilot feedback must still advance its launch countdown.
pub(super) fn pilot_clock_allowed(
    engine_active: bool,
    fire_committed: bool,
    hitl_mode: bool,
) -> bool {
    !engine_active || (!hitl_mode && fire_committed)
}
pub(crate) fn pilot_report_can_advance_launch_clock(state: &AppState) -> bool {
    let runtime = state.gse.lock().unwrap();
    if cold_flow::runtime_active(&runtime) {
        return false;
    }
    let hitl = crate::runtime_mode::is_hitl();
    let fire_committed = !hitl
        && runtime.operational.saved.qualification.stage()
            == gse_sequence::qualification::MissionStage::Fire;
    pilot_clock_allowed(runtime.engine.active(), fire_committed, hitl)
}
pub(super) fn action(cmd: &TelemetryCommand) -> Option<Action> {
    match cmd {
        TelemetryCommand::StartFill => Some(Action::StartFill),
        TelemetryCommand::PauseFill => Some(Action::PauseFill),
        TelemetryCommand::CancelFill => Some(Action::CancelFill),
        TelemetryCommand::ValveSelfTest => Some(Action::SelfTest),
        TelemetryCommand::NitrogenTest => Some(Action::NitrogenTest),
        _ => None,
    }
}
pub fn valve_command(cmd: &TelemetryCommand) -> bool {
    matches!(
        cmd,
        TelemetryCommand::Dump
            | TelemetryCommand::NormallyOpen
            | TelemetryCommand::Pilot
            | TelemetryCommand::Nitrogen
            | TelemetryCommand::Nitrous
            | TelemetryCommand::NitrogenClose
            | TelemetryCommand::NitrousClose
    )
}
