//! `Engine`: failure pauses, faults, manual override, resume and valve acknowledgements.

use super::*;

impl Engine {
    /// Reason the sequence is held in a failure pause, if any.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    /// The supply/pressure ceiling for the current session.
    pub fn session_pressure_limit(&self) -> Result<f32, String> {
        if self.nitrous_session {
            self.config.pressure_limit(self.nitrous_target_psi, 50.0)
        } else {
            self.config
                .pressure_limit(self.config.nitrogen_target_psi(), 100.0)
        }
    }
    /// Already-closed pause: record the reason once and command nothing.
    pub(super) fn hold_paused_for_failure(&mut self, message: &str) -> Effects {
        if self.failure.as_deref() == Some(message) {
            return Effects::default();
        }
        self.failure = Some(message.into());
        self.status.message =
            format!("{FAILURE_PAUSE_PREFIX} {message}; holding all valves closed");
        Effects {
            valves: Vec::new(),
            notification: Some(failure_pause_notice(message)),
        }
    }
    pub(super) fn pause_or_hold_for_failure(&mut self, input: Inputs, message: &str) -> Effects {
        if self.status.phase != Phase::Paused {
            return self.pause_for_failure(input.now_ms, message);
        }
        // Valve supervision continues while the pause holds.
        if self.valve_ack_expired(input) {
            return self.valve_ack_timeout(input);
        }
        self.hold_paused_for_failure(message)
    }
    pub fn manual_override(&mut self) {
        self.resume_existing_inventory = false;
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.claimed = false;
        self.testing_valves = false;
        self.self_pending = 0;
        self.self_waiting = None;
        self.hold_reference = None;
        self.hold_samples = 0;
        self.samples.clear();
        if self.status.phase != Phase::Fault {
            self.status.phase = Phase::Idle;
            self.status.message = "Automation cancelled; manual valve control".into();
        }
    }
    pub fn nitrous_session(&self) -> bool {
        self.nitrous_session
    }
    /// The fill trim closed every valve and verified the settled mass. Hold
    /// Paused with the closed configuration as the engine's own command, so a
    /// paused tick checks the valves against what is actually commanded
    /// instead of the fill's earlier vent/nitrous opening. Each valve's
    /// confirming closed report counts as its acknowledgement.
    pub fn hold_settled_fill(&mut self, input: Inputs, message: &str) {
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.testing_valves = false;
        self.self_pending = 0;
        self.self_waiting = None;
        self.target = CLOSED;
        self.command_since = input.now_ms;
        for (i, valve) in input.valves.iter().enumerate() {
            self.self_ack_since[i] = valve
                .filter(|v| !v.open && v.at_ms <= input.now_ms)
                .map_or(input.now_ms, |v| v.at_ms);
        }
        self.transition(Phase::Paused, input.now_ms, message);
    }
    /// The test an operator pause is closing or holding, if any.
    pub fn paused_test(&self) -> Option<PausedTest> {
        (self.paused_from.is_some()
            && matches!(self.status.phase, Phase::PauseSetup | Phase::Paused))
        .then_some(if self.testing_valves {
            PausedTest::ValveSelfTest
        } else {
            PausedTest::NitrogenTest
        })
    }
    /// Side-effect-free preview of every gate `resume_test` applies.
    pub fn resume_test_check(&self, input: Inputs) -> Result<(), String> {
        if !input.prelaunch {
            return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
        }
        if !input.interlock {
            return Err("GSE action blocked: enable the key/software interlock".into());
        }
        if self.status.phase != Phase::Paused || self.paused_from.is_none() {
            return Err("Only a paused valve self-test or nitrogen test can resume".into());
        }
        self.config.validate()?;
        let pressure = Self::fresh_pressure(input)
            .ok_or("GSE action blocked: a fresh tank PT sample is required")?;
        let limit = self
            .config
            .pressure_limit(self.config.nitrogen_target_psi(), 100.0)?;
        if pressure >= limit {
            return Err("Tank pressure is at the test pressure ceiling".into());
        }
        if !self.confirmed(input) {
            return Err(
                "All five valves must freshly report closed after the pause before resuming".into(),
            );
        }
        Ok(())
    }
    pub(super) fn nitrogen_step(&self) -> NitrogenStep {
        self.nitrogen_plan
            .get(self.nitrogen_step_index)
            .cloned()
            .unwrap_or(NitrogenStep {
                target_psi: self.status.current_step_psi,
                settle_ms: 2000,
                hold_ms: 5000,
            })
    }
    /// Reads existing engine evidence without advancing its clocks, predicates or outputs.
    pub fn progress_observation(&self, input: Inputs) -> ProgressObservation {
        let self_confirmation = self.self_confirmation_phase();
        ProgressObservation {
            phase: self.status.phase,
            phase_since_ms: self.phase_since,
            phase_elapsed_ms: input.now_ms.checked_sub(self.phase_since),
            command_since_ms: self.command_since,
            self_index: self.self_index,
            self_pending_mask: self.self_pending,
            self_waiting: self.self_waiting,
            nitrogen_step_index: self.nitrogen_step_index,
            nitrogen_step_count: self.nitrogen_plan.len(),
            nitrogen_step: self
                .nitrogen_plan
                .get(self.nitrogen_step_index)
                .map(|step| PressureStepProgressObservation {
                    target_psi: step.target_psi,
                    settle_ms: step.settle_ms,
                    hold_ms: step.hold_ms,
                }),
            valves: std::array::from_fn(|i| {
                let readback = input.valves[i];
                let age = readback.and_then(|v| input.now_ms.checked_sub(v.at_ms));
                ValveProgressObservation {
                    target_open: self.target[i],
                    raw_readback_open: readback.map(|v| v.open),
                    fresh_readback_open: readback
                        .filter(|_| age.is_some_and(|age| age <= 2000))
                        .map(|v| v.open),
                    readback_age_ms: age,
                    causal_since_ms: if self_confirmation {
                        self.self_ack_since[i]
                    } else {
                        self.command_since
                    },
                    awaiting_dispatch: self_confirmation && self.self_pending & (1 << i) != 0,
                    awaiting_self_readback: self_confirmation && self.self_waiting == Some(i),
                }
            }),
            fresh_pressure_psi: Self::fresh_pressure(input),
            nitrogen_absolute_target_psi: if matches!(
                self.status.phase,
                Phase::Raising | Phase::Settling | Phase::Holding
            ) {
                self.status
                    .baseline
                    .as_ref()
                    .map(|b| b.average_psi + self.status.current_step_psi)
                    .filter(|v| v.is_finite())
            } else {
                None
            },
            pressure_age_ms: input
                .pressure
                .and_then(|v| input.now_ms.checked_sub(v.at_ms)),
            all_valves_confirmed_by_engine: self.confirmed(input),
            hold_samples: self.hold_samples,
            hold_reference_psi: self.hold_reference.filter(|value| value.is_finite()),
            test_hold_passed: self.test_hold == Some(TestHold::Passed),
        }
    }
    /// The actual already validated plan, bounded by MAX_NITROGEN_STEPS.
    pub fn progress_nitrogen_plan(&self) -> &[NitrogenStep] {
        &self.nitrogen_plan
    }
    pub(super) fn valve_ack_expired(&self, input: Inputs) -> bool {
        input
            .valves
            .iter()
            .zip(self.target)
            .enumerate()
            .any(|(i, (v, target))| {
                // A queued self-test valve gets its own five seconds only after dispatch.
                if self.self_confirmation_phase() && self.self_pending & (1 << i) != 0 {
                    return false;
                }
                let since = if self.self_confirmation_phase() {
                    self.self_ack_since[i]
                } else {
                    self.command_since
                };
                !v.is_some_and(|v| {
                    v.open == target
                        && if self.self_waiting == Some(i) {
                            v.at_ms > since
                        } else {
                            v.at_ms >= since
                        }
                        && v.at_ms <= input.now_ms
                        && input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                }) && input.now_ms.saturating_sub(since) >= VALVE_ACK_TIMEOUT_MS
            })
    }
    pub(super) fn sample_mean(&self, since: u64) -> Option<f32> {
        let samples: Vec<_> = self.samples.iter().filter(|s| s.at_ms >= since).collect();
        if samples.len() < 3 {
            None
        } else {
            Some(samples.iter().map(|s| s.value as f64).sum::<f64>() as f32 / samples.len() as f32)
        }
    }
}
