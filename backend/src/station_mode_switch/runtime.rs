//! Confirmation tickets, restart signalling and the switch runtime.

use super::*;

#[derive(Deserialize)]
pub(super) struct Confirmation {
    #[serde(flatten)]
    pub(super) binding: Binding,
    pub(super) ticket: String,
    pub(super) transition_id: String,
    /// Older UIs still echo the typed phrase they were given. Nothing is
    /// typed now: the single-use ticket bound to this session, target and
    /// epoch is the confirmation, so any value here is ignored.
    #[serde(default)]
    #[allow(dead_code)]
    pub(super) confirmation: Option<String>,
}
pub(super) struct Ticket {
    pub(super) ticket: String,
    pub(super) transition_id: String,
    pub(super) binding: Binding,
    pub(super) principal: String,
    pub(super) created: Instant,
}
#[derive(Default)]
pub(super) struct Runtime {
    pub(super) ticket: Option<Ticket>,
    pub(super) transition: Option<Transition>,
    pub(super) restarting: bool,
}
/// Fired once when an accepted switch should shut the process down.
#[derive(Default)]
pub(crate) struct RestartSignal {
    pub(super) requested: AtomicBool,
    pub(super) notify: tokio::sync::Notify,
}
impl RestartSignal {
    pub(super) fn fire(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }
    pub(crate) fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }
}
pub(crate) struct Switch {
    pub(super) config: Config,
    pub(super) instance: String,
    pub(super) epoch: String,
    pub(super) runtime: Mutex<Runtime>,
    pub(super) signal: Arc<RestartSignal>,
}
pub(super) fn restart_signal_global() -> &'static Arc<RestartSignal> {
    static SIGNAL: OnceLock<Arc<RestartSignal>> = OnceLock::new();
    SIGNAL.get_or_init(Default::default)
}
pub(super) fn global() -> Arc<Switch> {
    static SWITCH: OnceLock<Arc<Switch>> = OnceLock::new();
    SWITCH
        .get_or_init(|| {
            Arc::new(Switch::new(
                Config::from_env(),
                restart_signal_global().clone(),
            ))
        })
        .clone()
}
/// Resolves once an accepted mode switch requests the clean shutdown.
pub(crate) async fn restart_requested() {
    restart_signal_global().notify.notified().await
}
/// Exit status for `main` after a clean shutdown.
pub(crate) fn exit_code() -> Option<i32> {
    restart_signal_global()
        .requested()
        .then_some(RESTART_EXIT_CODE)
}
/// Log the effective build and any completed switch once at start.
pub(crate) fn start() {
    let switch = global();
    if let Some(transition) = switch.runtime.lock().unwrap().transition.as_ref() {
        log::info!(
            "Station mode transition {} {}: {}",
            transition.id,
            transition.state,
            transition.error.as_deref().unwrap_or(&transition.phase)
        );
    }
}
impl Switch {
    pub(crate) fn new(config: Config, signal: Arc<RestartSignal>) -> Self {
        let instance = instance_id(&config.dir);
        // The saved selection names the transition this process completes.
        let transition = config
            .supervised
            .then(|| read_selection(&config.dir))
            .flatten()
            .filter(|selection| selection.role == config.role())
            .map(|selection| {
                let requested = Target::parse(&selection.target_id);
                if requested == Some(config.current()) {
                    Transition {
                        id: selection.transition_id,
                        target_id: selection.target_id,
                        state: "applied",
                        phase: format!("Started in {}", config.current().label(config.rrls)),
                        error: None,
                    }
                } else {
                    Transition {
                        id: selection.transition_id,
                        target_id: selection.target_id.clone(),
                        state: "failed",
                        phase: "Supervisor started a different mode".into(),
                        error: Some(format!(
                            "Requested {} but this process is {}. Check the station mode supervisor configuration.",
                            selection.target_id,
                            config.current().label(config.rrls)
                        )),
                    }
                }
            });
        Self {
            instance,
            epoch: format!("boot-{:032x}", rand::random::<u128>()),
            runtime: Mutex::new(Runtime {
                transition,
                ..Default::default()
            }),
            config,
            signal,
        }
    }
    pub(super) fn backend_instance(&self) -> String {
        format!("{}-{}", self.config.role(), self.instance)
    }
    pub(super) fn authority_id(&self) -> String {
        format!("station-mode-switch/{}", self.config.role())
    }
    /// Changes with every in-process switch: bindings taken before a switch
    /// no longer match.
    pub(super) fn policy_epoch(&self) -> String {
        format!("{}:epoch-{}", self.epoch, crate::runtime_mode::epoch())
    }
    pub(super) fn revision(&self) -> String {
        self.policy_epoch()
    }
    pub(super) fn mode_entry(&self, mode: Mode) -> Value {
        json!({"id": mode_id(mode), "label": mode_label(mode), "profile": crate::station_mode::profile::profile(mode)})
    }
    pub(super) fn target_json(&self, target: Target, busy: Option<&str>) -> Value {
        let unsupported = self.config.target_supported(target).err();
        let reason = unsupported.as_deref().or(busy);
        json!({
            "id": target.id(),
            "mode_id": mode_id(target.mode),
            "simulation": target.simulation,
            "firmware_sim": target.firmware,
            "label": target.label(self.config.rrls),
            "available": reason.is_none(),
            "reason": reason,
            "transition_kind": "restart",
            "in_process": self.config.in_process(target),
            "output_domain": target.output_domain(self.config.rrls),
            "switch_note": crate::station_mode::profile::profile(target.mode).switch_note,
        })
    }
    pub(super) fn current_json(&self) -> Value {
        let current = self.config.current();
        json!({
            "id": current.id(),
            "mode_id": mode_id(current.mode),
            "label": current.label(self.config.rrls),
            "simulation": current.simulation,
            "firmware_sim": current.firmware,
            "banner": current.firmware.then_some("SIMULATED FIRMWARE"),
            "output_domain": current.output_domain(self.config.rrls),
        })
    }
    pub(super) fn binding(&self, principal: &str, target_id: &str) -> Binding {
        Binding {
            backend_instance: self.backend_instance(),
            principal_context: principal.to_owned(),
            authority_id: self.authority_id(),
            revision: self.revision(),
            policy_epoch: self.policy_epoch(),
            current_id: self.config.current().id(),
            target_id: target_id.to_owned(),
        }
    }
    pub(super) fn snapshot(&self, principal: &AuthPrincipal, busy: Option<String>) -> Value {
        let runtime = self.runtime.lock().unwrap();
        let busy = if runtime.restarting {
            Some("A mode change is already in progress.".to_owned())
        } else {
            busy
        };
        let modes = ALL_MODES;
        let mut notes = Vec::new();
        if let Err(reason) = self.config.change_supported() {
            notes.push(reason);
        } else if let Some(busy) = busy.as_ref() {
            notes.push(format!("Mode changes are refused right now: {busy}"));
        }
        if self.config.rrls {
            notes.push("This switches only this RRLS. The primary's mode is never changed from here; the primary operating mode shown elsewhere still follows the primary.".into());
        }
        json!({
            "version": 2,
            "backend_instance": self.backend_instance(),
            "principal_context": principal_context(principal),
            "authority_id": self.authority_id(),
            "revision": self.revision(),
            "policy_epoch": self.policy_epoch(),
            "authority_current": true,
            "valid_for_ms": VALID_FOR_MS,
            "epoch_fencing_supported": false,
            "control_origin_required": false,
            "admissions_open": !runtime.restarting,
            "layout_revision": layout_revision(),
            "current": self.current_json(),
            "modes": modes.iter().map(|m| self.mode_entry(*m)).collect::<Vec<_>>(),
            "permissions": {"can_change": can_change(principal), "can_cancel_transition": false},
            "change_supported": self.config.change_supported().is_ok(),
            "cancel_supported": false,
            "options": self.config.targets().into_iter().map(|t| self.target_json(t, busy.as_deref())).collect::<Vec<_>>(),
            "transition": runtime.transition.as_ref().map(Transition::json),
            "reason": (!notes.is_empty()).then(|| notes.join(" ")),
        })
    }
    pub(super) fn admit(
        &self,
        principal: &AuthPrincipal,
        state: &AppState,
        binding: &Binding,
    ) -> Result<Target, Refusal> {
        if !can_change(principal) {
            return Err(Refusal::forbidden(
                "Station mode changes need an administrator or an operator allowed the StationMode command.",
            ));
        }
        self.config.change_supported().map_err(Refusal::conflict)?;
        if self.runtime.lock().unwrap().restarting {
            return Err(Refusal::conflict("A mode change is already in progress."));
        }
        let target = Target::parse(&binding.target_id)
            .filter(|target| self.config.targets().contains(target))
            .ok_or_else(|| {
                Refusal::conflict(
                    "That mode and simulation combination is not available on this station.",
                )
            })?;
        if *binding != self.binding(&principal_context(principal), &binding.target_id) {
            return Err(Refusal::conflict(
                "Station mode status changed since it was read. Refresh and review again.",
            ));
        }
        if target == self.config.current() {
            return Err(Refusal::conflict("That combination is already active."));
        }
        self.config
            .target_supported(target)
            .map_err(Refusal::conflict)?;
        if let Some(busy) = station_busy(state, self.config.rrls) {
            return Err(Refusal::conflict(format!("Station is not idle: {busy}")));
        }
        if target.firmware && !self.config.firmware {
            if let Some(hardware) = (self.config.hardware_connected)(state) {
                return Err(Refusal::conflict(hardware));
            }
        }
        Ok(target)
    }
    pub(super) fn prepare(
        &self,
        principal: &AuthPrincipal,
        state: &AppState,
        body: &[u8],
    ) -> Result<Value, Refusal> {
        let binding: Binding = serde_json::from_slice(body)
            .map_err(|_| Refusal::bad_request("Invalid station mode review request."))?;
        let target = self.admit(principal, state, &binding)?;
        let ticket = format!("{:032x}", rand::random::<u128>());
        let transition_id = format!("switch-{:032x}", rand::random::<u128>());
        let mut summary = if self.config.in_process(target) {
            format!(
                "The station saves this selection and switches to {} mode in place. Sign-ins and connections are kept; the layout and controls refresh on their own. The switch is allowed only while the station is idle and is checked again at the moment it happens.",
                mode_label(target.mode),
            )
        } else {
            format!(
                "Simulation is set at start, so the station saves this selection, shuts down cleanly and its supervisor restarts it in {} mode{}. Live connections drop for a few seconds and reconnect on their own. The switch is allowed only while the station is idle and is checked again just before the restart.",
                mode_label(target.mode),
                if target.firmware {
                    " against SIMULATED FIRMWARE (the supervisor starts every board's native firmware build first; no physical link is opened)"
                } else if self.config.firmware {
                    " on the physical links (the firmware simulation stops)"
                } else if target.simulation {
                    " in simulation"
                } else {
                    ""
                },
            )
        };
        if self.config.rrls {
            summary.push_str(
                " This changes only this RRLS; the primary's mode is never changed from here.",
            );
            if target.simulation {
                summary.push_str(" In simulation the RRLS radio is replaced by a simulated paired primary and sends no radio output.");
            }
        }
        let challenge = json!({
            // The UI decodes the binding flattened into the challenge and
            // rejects one without its contract version.
            "version": 2,
            "backend_instance": binding.backend_instance,
            "principal_context": binding.principal_context,
            "authority_id": binding.authority_id,
            "revision": binding.revision,
            "policy_epoch": binding.policy_epoch,
            "current_id": binding.current_id,
            "target_id": binding.target_id,
            "ticket": ticket,
            "transition_id": transition_id,
            "current": self.current_json(),
            "target": self.target_json(target, None),
            "summary": summary,
            // No phrase to type: Confirm on the review is the confirmation.
            "required_confirmation": Value::Null,
            "expires_in_ms": TICKET_TTL.as_millis() as u64,
        });
        self.runtime.lock().unwrap().ticket = Some(Ticket {
            ticket,
            transition_id,
            binding,
            principal: principal_context(principal),
            created: Instant::now(),
        });
        Ok(challenge)
    }
    pub(super) fn confirm(
        self: &Arc<Self>,
        principal: &AuthPrincipal,
        state: &Arc<AppState>,
        body: &[u8],
    ) -> Result<Value, Refusal> {
        let request: Confirmation = serde_json::from_slice(body)
            .map_err(|_| Refusal::bad_request("Invalid station mode confirmation."))?;
        // Single use: any attempt naming this ticket consumes it. A request
        // naming another ticket cannot retire the pending review.
        let ticket = {
            let mut runtime = self.runtime.lock().unwrap();
            let named = runtime.ticket.as_ref().is_some_and(|t| {
                crate::secret_compare::ticket_id_matches(&t.ticket, &request.ticket)
                    && t.transition_id == request.transition_id
            });
            named.then(|| runtime.ticket.take()).flatten()
        }
        .ok_or_else(|| {
            Refusal::conflict("This mode review is unknown or was already used. Review again.")
        })?;
        if ticket.created.elapsed() > TICKET_TTL {
            return Err(Refusal::conflict("This mode review expired. Review again."));
        }
        if ticket.principal != principal_context(principal) || ticket.binding != request.binding {
            return Err(Refusal::conflict(
                "This mode review belongs to another session or target.",
            ));
        }
        let target = self.admit(principal, state, &request.binding)?;
        // From here every Launch press is refused until the switch ends, and a
        // Launch admitted since the check above refuses the switch: Launch
        // admission and this commit share the launch gate's lock.
        state
            .launch_mode_gate
            .begin_mode_change()
            .map_err(|busy| Refusal::conflict(format!("Station is not idle: {busy}")))?;
        let committed = self.commit(principal, state, &ticket, target, &request);
        if committed.is_err() {
            state.launch_mode_gate.end_mode_change();
        }
        committed
    }
    pub(super) fn commit(
        self: &Arc<Self>,
        principal: &AuthPrincipal,
        state: &Arc<AppState>,
        ticket: &Ticket,
        target: Target,
        request: &Confirmation,
    ) -> Result<Value, Refusal> {
        let selection = Selection {
            version: 1,
            role: self.config.role().into(),
            mode: mode_id(target.mode).into(),
            simulation: target.simulation,
            firmware_sim: target.firmware,
            target_id: target.id(),
            transition_id: ticket.transition_id.clone(),
            requested_by: principal_context(principal),
            requested_at_ms: crate::telemetry_task::get_current_timestamp_ms(),
        };
        let path = self.config.dir.join(SELECTION_FILE);
        let previous = std::fs::read(&path).ok();
        let bytes =
            serde_json::to_vec_pretty(&selection).map_err(|e| Refusal::internal(e.to_string()))?;
        write_durable(&path, &bytes)
            .map_err(|e| Refusal::internal(format!("Could not save the mode selection: {e}")))?;
        let in_process = self.config.in_process(target);
        let transition = Transition {
            id: ticket.transition_id.clone(),
            target_id: target.id(),
            state: "pending",
            phase: if in_process {
                format!("Switching to {}", target.label(self.config.rrls))
            } else {
                format!("Restarting into {}", target.label(self.config.rrls))
            },
            error: None,
        };
        {
            let mut runtime = self.runtime.lock().unwrap();
            runtime.restarting = true;
            runtime.transition = Some(transition.clone());
        }
        log::warn!(
            "Station mode switch accepted: {} -> {} by {}; {}",
            self.config.current().id(),
            target.id(),
            selection.requested_by,
            if in_process {
                "switching in process"
            } else {
                "restarting"
            }
        );
        let switch = self.clone();
        let state = state.clone();
        tokio::spawn(async move {
            if in_process {
                tokio::time::sleep(switch.config.switch_delay).await;
                switch.finish_switch(&state, target, &path, previous);
            } else {
                tokio::time::sleep(switch.config.restart_delay).await;
                switch.finish_restart(&state, &path, previous);
            }
        });
        Ok(json!({
            "version": 2,
            "backend_instance": request.binding.backend_instance,
            "principal_context": request.binding.principal_context,
            "authority_id": request.binding.authority_id,
            "policy_epoch": request.binding.policy_epoch,
            "current_id": request.binding.current_id,
            "target_id": request.binding.target_id,
            "accepted": true,
            "transition": transition.json(),
        }))
    }
    /// Changes the mode in this process. The idle check runs again under the
    /// runtime-mode gate, so no mode-dependent operation can start between
    /// the check and the change; on refusal the saved selection is restored.
    pub(super) fn finish_switch(
        &self,
        state: &Arc<AppState>,
        target: Target,
        path: &Path,
        previous: Option<Vec<u8>>,
    ) {
        let rrls = self.config.rrls;
        let station_resets = self.config.station_resets;
        let from = crate::runtime_mode::current();
        let hold = std::cell::RefCell::new(None);
        let result = crate::runtime_mode::switch_to(
            target.mode,
            || {
                if let Some(busy) = station_busy(state, rrls) {
                    return Err(format!("Station became active before the switch: {busy}"));
                }
                self.config.target_supported(target)?;
                // Last: from here to the reset no automatic abort is decided.
                *hold.borrow_mut() =
                    Some(crate::gse::hold_for_mode_switch(state).map_err(|busy| {
                        format!("Station became active before the switch: {busy}")
                    })?);
                Ok(())
            },
            |token| {
                let hold = hold
                    .borrow_mut()
                    .take()
                    .expect("held by the admission above");
                apply_switch(state, from, token, station_resets, hold);
                let change = json!({
                    "mode": mode_id(token.mode),
                    "label": mode_label(token.mode),
                    "policy_epoch": self.policy_epoch(),
                    "layout_revision": layout_revision(),
                });
                set_last_change(change);
            },
        );
        let mut runtime = self.runtime.lock().unwrap();
        runtime.restarting = false;
        // Launch presses are admitted again, in whichever mode is now in force.
        state.launch_mode_gate.end_mode_change();
        match result {
            Ok(token) => {
                if let Some(transition) = runtime.transition.as_mut() {
                    transition.state = "applied";
                    transition.phase = format!("Switched to {}", target.label(rrls));
                    transition.error = None;
                }
                drop(runtime);
                log::warn!(
                    "Station mode switched in process: {} -> {} (epoch {})",
                    mode_id(from),
                    mode_id(token.mode),
                    token.epoch
                );
                if station_resets && calibration_file_changes(from, token.mode) {
                    // The calibration file differs between these modes; the DAQ
                    // gets the reloaded one as after an operator save.
                    let calibration = state.loadcell_calibration.lock().unwrap().clone();
                    if let Err(error) = crate::web::publish_daq_calibration(state, &calibration) {
                        log::warn!("Load-cell calibration after the mode switch: {error}");
                    }
                    state.broadcast_fill_targets_snapshot();
                }
            }
            Err(error) => {
                let restored = restore_selection(path, previous);
                if let Some(transition) = runtime.transition.as_mut() {
                    transition.state = "failed";
                    transition.phase =
                        "Switch refused; the station stays in its current mode".into();
                    transition.error = Some(match restored {
                        Ok(()) => error.clone(),
                        Err(restore) => format!(
                            "{error}. The previous selection could not be restored: {restore}. The next start may use the new selection."
                        ),
                    });
                }
                log::warn!("Station mode switch refused: {error}");
            }
        }
    }
    /// Last check before shutdown: a station that became active keeps running
    /// in its current mode and the saved selection is restored.
    pub(super) fn finish_restart(&self, state: &AppState, path: &Path, previous: Option<Vec<u8>>) {
        let busy = station_busy(state, self.config.rrls);
        let mut runtime = self.runtime.lock().unwrap();
        let Some(busy) = busy else {
            drop(runtime);
            self.signal.fire();
            return;
        };
        let restored = restore_selection(path, previous);
        runtime.restarting = false;
        state.launch_mode_gate.end_mode_change();
        if let Some(transition) = runtime.transition.as_mut() {
            transition.state = "failed";
            transition.phase = "Restart cancelled; the station stays in its current mode".into();
            transition.error = Some(match restored {
                Ok(()) => format!("Station became active before the restart: {busy}"),
                Err(error) => format!(
                    "Station became active before the restart ({busy}) and the previous selection could not be restored: {error}. The next restart may use the new selection."
                ),
            });
        }
        log::warn!("Station mode restart cancelled: {busy}");
    }
}
