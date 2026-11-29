//! `Engine`: startup, configuration, request validation and test holds.

use super::*;

impl Engine {
    /// Establish startup outputs only after the caller verifies live routes,
    /// fresh pressure and the operating interlock. A qualified filled tank is
    /// held closed; an empty checkout opens dump and vent.
    pub fn prepare_startup(&mut self, now_ms: u64, hold_filled: bool) -> Effects {
        self.resume_existing_inventory = false;
        self.paused_from = None;
        self.failure = None;
        self.test_hold = None;
        self.dump_to_zero = false;
        self.claimed = true;
        self.testing_valves = false;
        self.nitrous_session = hold_filled;
        self.configure(
            if hold_filled {
                Phase::PauseSetup
            } else {
                Phase::CancelSetup
            },
            if hold_filled { CLOSED } else { RELIEVED },
            now_ms,
            "Confirming startup valve configuration",
        )
    }
    pub fn active(&self) -> bool {
        !matches!(
            self.status.phase,
            Phase::Idle | Phase::Passed | Phase::Cancelled | Phase::Fault
        )
    }
    pub(super) fn fresh_pressure(input: Inputs) -> Option<f32> {
        input
            .pressure
            .filter(|p| {
                p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2000
            })
            .map(|p| p.value)
    }
    pub(super) fn fill_entry_pressure_ready(
        &self,
        pressure: f32,
        continuing_inventory: bool,
    ) -> bool {
        self.status.baseline.as_ref().is_some_and(|baseline| {
            if continuing_inventory {
                pressure.is_finite()
                    && pressure >= 0.0
                    && self
                        .config
                        .pressure_limit(self.nitrous_target_psi, 50.0)
                        .is_ok_and(|limit| limit > self.nitrous_target_psi && pressure < limit)
            } else {
                baseline.is_zero(pressure)
            }
        })
    }
    pub fn allows(&self, action: Action, input: Inputs) -> bool {
        if action == Action::CancelFill {
            return input.prelaunch;
        }
        if !input.prelaunch || !input.interlock {
            return false;
        }
        if action == Action::PauseFill {
            return matches!(
                self.status.phase,
                Phase::FillSetup | Phase::Filling | Phase::Paused
            ) || test_phase(self.status.phase);
        }
        if self.config.validate().is_err() || Self::fresh_pressure(input).is_none() {
            return false;
        }
        match action {
            Action::SelfTest => {
                !self.active()
                    && !self.status.self_test_locked
                    && self.config.dry_self_test_confirmed
            }
            Action::NitrogenTest => !self.active(),
            Action::StartFill => {
                self.config
                    .pressure_limit(self.nitrous_target_psi, 50.0)
                    .is_ok_and(|limit| limit > self.nitrous_target_psi)
                    && (self.status.nitrogen_passed || self.status.nitrogen_overridden)
                    && self.paused_from.is_none()
                    && matches!(self.status.phase, Phase::Passed | Phase::Paused)
                    && self.fill_entry_pressure_ready(
                        Self::fresh_pressure(input).unwrap(),
                        self.nitrous_session && self.status.phase == Phase::Paused,
                    )
            }
            _ => false,
        }
    }
    pub(super) fn transition(&mut self, phase: Phase, now: u64, message: &str) {
        if phase != Phase::FillSetup {
            self.resume_existing_inventory = false;
        }
        self.status.phase = phase;
        self.phase_since = now;
        self.status.message = message.into();
    }
    pub(super) fn configure(
        &mut self,
        phase: Phase,
        desired: [bool; 5],
        now: u64,
        message: &str,
    ) -> Effects {
        if phase == Phase::PauseSetup && self.status.phase != Phase::PauseSetup {
            self.pause_reference_psi = self.status.pressure_psi;
        }
        self.self_waiting = None;
        self.command_since = now;
        self.target = desired;
        self.transition(phase, now, message);
        if phase == Phase::Fault {
            self.self_pending = 0;
            return Effects {
                valves: [3, 4, 0, 1, 2]
                    .into_iter()
                    .map(|i| (i, desired[i]))
                    .collect(),
                notification: None,
            };
        }
        // Each new target gets fresh board valve confirmation, independent of the
        // cached command. Only one operation is outstanding at a time.
        self.self_pending = 0b11111;
        self.self_ack_since = [now; 5];
        self.next_self_command(now)
    }
    pub(super) fn self_confirmation_phase(&self) -> bool {
        self.status.phase != Phase::Fault
    }
    pub(super) fn configure_self(
        &mut self,
        phase: Phase,
        desired: [bool; 5],
        input: Inputs,
        message: &str,
    ) -> Effects {
        self.self_pending = 0;
        self.self_waiting = None;
        for (i, &target) in desired.iter().enumerate() {
            let already_confirmed = input.valves[i].is_some_and(|v| {
                v.open == target
                    && v.at_ms <= input.now_ms
                    && if phase == Phase::BaselineSetup {
                        input.now_ms - v.at_ms <= VALVE_REPORT_FRESH_MS
                    } else {
                        self.target[i] == target && v.at_ms >= self.self_ack_since[i]
                    }
            });
            if already_confirmed {
                self.self_ack_since[i] = input.valves[i].unwrap().at_ms;
            } else {
                self.self_pending |= 1 << i;
                self.self_ack_since[i] = input.now_ms;
            }
        }
        self.target = desired;
        self.transition(phase, input.now_ms, message);
        self.next_self_command(input.now_ms)
    }
    pub(super) fn next_self_command(&mut self, now: u64) -> Effects {
        // Establish safe supply states first; never burst both vent/dump moves.
        let order = [3, 4, 0, 1, 2];
        let next = order
            .into_iter()
            .find(|i| self.self_pending & (1 << i) != 0 && !self.target[*i])
            .or_else(|| {
                order
                    .into_iter()
                    .find(|i| self.self_pending & (1 << i) != 0)
            });
        self.self_waiting = next;
        if let Some(i) = next {
            self.self_pending &= !(1 << i);
            self.self_ack_since[i] = now;
            Effects {
                valves: vec![(i, self.target[i])],
                notification: None,
            }
        } else {
            Effects::default()
        }
    }
    /// Why `action` would be refused now, in operator words; None if allowed.
    pub fn refusal_reason(&self, action: Action, input: Inputs) -> Option<String> {
        self.validate_request(action, input).err()
    }
    pub(super) fn validate_request(&self, action: Action, input: Inputs) -> Result<(), String> {
        if !self.allows(action, input) {
            if !input.prelaunch {
                return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
            }
            if !input.interlock {
                return Err("GSE action blocked: enable the key/software interlock".into());
            }
            if !matches!(action, Action::PauseFill | Action::CancelFill) {
                self.config.validate()?;
                if action == Action::StartFill {
                    let limit = self.config.pressure_limit(self.nitrous_target_psi, 50.0)?;
                    if limit <= self.nitrous_target_psi {
                        return Err(
                            "Nitrous target must be below the hardware pressure ceiling".into()
                        );
                    }
                }
                if Self::fresh_pressure(input).is_none() {
                    return Err("GSE action blocked: a fresh tank PT sample is required".into());
                }
            }
            // Name the step that is actually missing, in the order the operator
            // works through them, instead of a list of everything that might be.
            match action {
                Action::SelfTest if self.active() => {
                    return Err("Self-test blocked: another GSE sequence is running".into())
                }
                Action::SelfTest if self.status.self_test_locked => {
                    return Err("Self-test blocked: self-test is locked after the fill began".into())
                }
                Action::SelfTest if !self.config.dry_self_test_confirmed => {
                    return Err("Self-test blocked: tick \"Unlock dry valve self-test\" to confirm the gas supplies are isolated".into())
                }
                Action::NitrogenTest if self.active() => {
                    return Err("Nitrogen test blocked: another GSE sequence is running".into())
                }
                Action::StartFill if !(self.status.nitrogen_passed || self.status.nitrogen_overridden) => {
                    return Err("Fill blocked: pass the nitrogen test (or override it) before filling".into())
                }
                Action::StartFill if self.paused_from.is_some() => {
                    return Err("Fill blocked: resume or cancel the paused sequence first".into())
                }
                Action::StartFill if !matches!(self.status.phase, Phase::Passed | Phase::Paused) => {
                    return Err(format!(
                        "Fill blocked: the sequence is {:?}; fill starts after the nitrogen test passes",
                        self.status.phase
                    ))
                }
                Action::StartFill if self.status.baseline.is_none() => {
                    return Err("Fill blocked: no zero baseline; capture the tank baseline first".into())
                }
                Action::StartFill => {
                    return Err(
                        "Fill blocked: tank pressure is not at its zero baseline (vent the tank before a new fill)".into(),
                    )
                }
                _ => {}
            }
            return Err(
                "GSE action blocked: check limits, fresh PT, sequence state and interlocks".into(),
            );
        }
        Ok(())
    }
    /// Side-effect-free admission preview, including all existing engine safety gates.
    pub fn fill_resume_required(
        &self,
        input: Inputs,
        mass: Option<Sample>,
        target_mass_kg: f32,
    ) -> Result<bool, String> {
        self.validate_request(Action::StartFill, input)?;
        // A trim pause below target is resumable once the settled mass is
        // short by more than the fill tolerance. The 0.2 kg deadband exists so
        // a completed fill is not topped up for small losses; applied here it
        // left masses between target - 0.2 kg and target - tolerance paused
        // with no way to resume ("Review and Resume" was a no-op).
        if !self.legacy_resume_deadband && self.failure() == Some(fill_trim::SETTLED_BELOW_TARGET) {
            let required = fill_resume::resume_required(input.now_ms, mass, target_mass_kg)?;
            let short = mass.is_some_and(|m| {
                m.value * target_mass_kg.signum()
                    < target_mass_kg.abs() - self.config.fill_tolerance_kg
            });
            return Ok(required || short);
        }
        fill_resume::resume_required(input.now_ms, mass, target_mass_kg)
    }
    /// Explicit fill admission with the selected calibrated kg sample and configured target.
    /// A no-op never claims the engine, changes phase, or produces valve effects.
    pub fn request_fill(
        &mut self,
        input: Inputs,
        mass: Option<Sample>,
        target_mass_kg: f32,
    ) -> Result<fill_resume::FillStart, String> {
        if !self.fill_resume_required(input, mass, target_mass_kg)? {
            return Ok(fill_resume::FillStart::Noop);
        }
        self.request(Action::StartFill, input)
            .map(fill_resume::FillStart::Started)
    }
    /// A failed qualification is recoverable: stop filling, verify the relief
    /// configuration, and require a new test without globally aborting the vehicle.
    pub fn cancel_failed_test(&mut self, now: u64, message: &str) -> Effects {
        self.paused_from = None;
        self.status.nitrogen_passed = false;
        self.status.nitrogen_overridden = false;
        let mut effects = self.configure(Phase::CancelSetup, RELIEVED, now, message);
        effects.notification = Some(format!(
            "GSE test cancelled: {message}. Verify pressure and correct the cause before repeating the test."
        ));
        effects
    }
    /// The nitrogen test result held at pressure, if any.
    pub fn test_hold(&self) -> Option<&TestHold> {
        self.test_hold.as_ref()
    }
    /// Side-effect-free check of the Dump choice at a nitrogen-test hold.
    pub fn dump_test_hold_check(&self, input: Inputs) -> Result<(), String> {
        if !input.prelaunch {
            return Err("GSE action blocked: vehicle is not in a prelaunch state".into());
        }
        if self.test_hold.is_none() || self.status.phase != Phase::Paused {
            return Err("Dump is offered once the nitrogen test holds pressure".into());
        }
        Ok(())
    }
    /// The operator's Dump choice: open dump and vent (never the main valve)
    /// and keep the same test run until the tank reaches its zero band.
    pub fn dump_test_hold(&mut self, input: Inputs) -> Result<Effects, String> {
        self.dump_test_hold_check(input)?;
        self.failure = None;
        self.dump_to_zero = true;
        self.claimed = true;
        Ok(self.configure(
            Phase::Dumping,
            RELIEVED,
            input.now_ms,
            "Dumping: dump and vent open; ends when the tank reaches its zero-pressure band",
        ))
    }
    /// The operator's Dump choice is venting the held test pressure.
    pub fn dumping_to_zero(&self) -> bool {
        self.dump_to_zero && self.status.phase == Phase::Dumping
    }
}
