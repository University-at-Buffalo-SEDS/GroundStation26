//! `AppState`: notifications, messages, the action policy, fill targets and command admission.

use super::*;

impl AppState {
    /// Clones the current notification list for HTTP or WebSocket consumers.
    pub fn notifications_snapshot(&self) -> Vec<PersistentNotification> {
        self.notifications.lock().unwrap().clone()
    }
    /// Clones the current backend message list for HTTP or WebSocket consumers.
    pub fn messages_snapshot(&self) -> Vec<PersistentNotification> {
        self.messages.lock().unwrap().clone()
    }
    /// Replaces the current backend message list and updates the next id source.
    pub fn set_messages_snapshot(&self, snapshot: Vec<PersistentNotification>) {
        let next_id = snapshot.iter().map(|msg| msg.id).max().unwrap_or(0);
        *self.messages.lock().unwrap() = snapshot.clone();
        self.next_message_id.store(next_id, Ordering::Relaxed);
        let _ = self.messages_tx.send(snapshot);
    }
    /// Adds an operator event to notification history and live subscribers.
    pub fn add_notification<S: Into<String>>(&self, message: S) -> u64 {
        self.add_notification_with_persistence(message, false)
    }
    /// Adds a transient operator notification and returns its assigned id.
    pub fn add_temporary_notification<S: Into<String>>(&self, message: S) -> u64 {
        self.add_notification_with_persistence(message, false)
    }
    /// Adds a notification while explicitly controlling whether it persists across reloads.
    pub fn add_notification_with_persistence<S: Into<String>>(
        &self,
        message: S,
        persistent: bool,
    ) -> u64 {
        self.add_notification_action(message, persistent, None, None)
    }
    /// Inserts a notification if an identical message is not already active.
    pub fn add_notification_action<S: Into<String>>(
        &self,
        message: S,
        persistent: bool,
        action_label: Option<String>,
        action_cmd: Option<String>,
    ) -> u64 {
        let message = message.into();
        let mut notifications = self.notifications.lock().unwrap();
        if let Some(existing) = notifications
            .iter()
            .find(|n| persistent && n.message == message)
        {
            return existing.id;
        }
        let id = self.next_notification_id.fetch_add(1, Ordering::Relaxed) + 1;
        let notification = PersistentNotification {
            id,
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            message,
            persistent,
            action_label,
            action_cmd,
        };
        // Keep recent events for Notification Center, including events a client
        // missed while offline. Only the live WS event may create a popup.
        notifications.push(notification);
        if notifications.len() > 200 {
            let excess = notifications.len() - 200;
            notifications.drain(..excess);
        }
        let snapshot = notifications.clone();
        drop(notifications);
        let _ = self.notifications_tx.send(snapshot);
        id
    }
    /// Removes a notification by id and broadcasts the updated list.
    pub fn dismiss_notification(&self, id: u64) -> bool {
        let mut notifications = self.notifications.lock().unwrap();
        let before = notifications.len();
        notifications.retain(|n| n.id != id);
        if notifications.len() == before {
            return false;
        }
        let snapshot = notifications.clone();
        drop(notifications);
        let _ = self.notifications_tx.send(snapshot);
        true
    }
    /// Adds a telemetry/backend message and returns its assigned id.
    pub fn add_backend_message<S: Into<String>>(&self, message: S) -> (u64, bool) {
        let message = message.into();
        let mut messages = self.messages.lock().unwrap();
        if let Some(existing) = messages.iter().find(|n| n.message == message) {
            return (existing.id, false);
        }
        let id = self.next_message_id.fetch_add(1, Ordering::Relaxed) + 1;
        messages.push(PersistentNotification {
            id,
            timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
            message,
            persistent: false,
            action_label: None,
            action_cmd: None,
        });
        messages.sort_by_key(|n| -n.timestamp_ms);
        if messages.len() > 200 {
            messages.truncate(200);
        }
        let snapshot = messages.clone();
        drop(messages);
        let _ = self.messages_tx.send(snapshot);
        (id, true)
    }
    /// Returns the latest action-policy snapshot used by the dashboard and command gate.
    pub fn action_policy_snapshot(&self) -> ActionPolicyMsg {
        let mut local = self.action_policy.lock().unwrap().clone();
        if !crate::rrls::is_rrls() {
            crate::board_abort::block_policy(self, &mut local);
            crate::fc_command_gate::block_policy(self, &mut local);
            crate::fc_kalman::block_policy(self, &mut local);
            crate::ignition_pair::project_fresh_proof(self, &mut local);
            crate::operator_phase::project(self, &mut local);
            crate::operator_phase::project_reset_flight_state(self, &mut local);
            local.launch_zero = crate::auto_zero::before_launch::status(self);
            local.station_recovery =
                crate::board_recovery::coordinator::station_recover::policy_view(self);
            local.hitl_launch_reset = self
                .hitl_launch_watch
                .warning(crate::runtime_mode::is_hitl());
            if self.operator_queue.fill_launch_active() {
                for control in &mut local.controls {
                    if crate::sequences::is_fill_system_control(&control.cmd) {
                        control.enabled = false;
                        control.disabled_reason = Some("Fill-system manual control is unavailable while the launch sequence is active.".into());
                        control.blink = crate::sequences::BlinkMode::None;
                    }
                }
            }
            crate::sequence_access::project_policy(self, &mut local);
            crate::sequences::explain_disabled_policy(&mut local);
            // After the reasons above: during a launch this one is the reason.
            crate::launch_lock::project_policy(self, &mut local);
            // After the reasons above: the lock adds its own (proximity_lock).
            crate::proximity_lock::project_policy(self, &mut local);
            if let Some(control) = local
                .controls
                .iter_mut()
                .find(|c| c.cmd == "RetractPlumbing")
            {
                control.progress = crate::actuator_plumbing::retract_progress(self);
            }
            crate::sequences::offer_abort(&mut local);
            return local;
        }
        if crate::rrls::takeover_active() {
            let mut takeover = rrls_takeover_policy(local);
            crate::sequences::offer_abort(&mut takeover);
            return takeover;
        }
        let mut mirrored =
            crate::primary_mirror::action_policy(self).unwrap_or_else(|| ActionPolicyMsg {
                command_flags: Default::default(),
                local_phase_controls: false,
                local_phase_controls_reason: None,
                launch_zero: None,
                station_recovery: None,
                hitl_launch_reset: None,
                key_enabled: false,
                software_buttons_enabled: false,
                controls: Vec::new(),
            });
        if mirrored.local_phase_controls
            || crate::station_mode::snapshot().effective_mode
                == Some(crate::station_mode::Mode::Hitl)
        {
            mirrored.local_phase_controls = false;
            mirrored.local_phase_controls_reason =
                Some("Phase steps require the primary GroundStation connection.".into());
            for control in &mut mirrored.controls {
                if matches!(
                    control.cmd.as_str(),
                    "AdvanceFlightState" | "RewindFlightState"
                ) {
                    control.enabled = false;
                    control.blink = crate::sequences::BlinkMode::None;
                }
            }
        }
        // The durable clock reset retains its separate local path.
        mirrored.controls.extend(
            local
                .controls
                .into_iter()
                .filter(|control| matches!(control.cmd.as_str(), "ResetTClock")),
        );
        crate::board_abort::block_policy(self, &mut mirrored);
        crate::sequences::explain_disabled_policy(&mut mirrored);
        // The primary projects its own devices; this RRLS adds those that
        // report here, and refuses forwarding their blocked commands.
        crate::proximity_lock::project_policy(self, &mut mirrored);
        // A stale or absent primary observation must not grey ABORT: the
        // RRLS keeps its own stop and forwards it (command_proxy::submit).
        crate::sequences::offer_abort(&mut mirrored);
        mirrored
    }
    /// Returns the latest fill-target snapshot used by the dashboard.
    pub fn fill_targets_snapshot(&self) -> FillTargetsConfig {
        let targets = self.fill_targets.lock().unwrap().clone();
        let flight_state = *self.state.lock().unwrap();
        crate::flight_sim::effective_fill_targets(targets, flight_state)
    }
    /// Broadcasts the current fill-target snapshot if runtime-derived values changed.
    pub fn broadcast_fill_targets_snapshot(&self) {
        let _ = self.fill_targets_tx.send(self.fill_targets_snapshot());
    }
    /// Records an operator request to continue the fill sequence.
    pub fn request_fill_sequence_continue(&self) {
        self.fill_sequence_continue_requests
            .fetch_add(1, Ordering::Relaxed);
    }
    /// Consumes any queued fill-sequence continue requests and reports whether one existed.
    pub fn consume_fill_sequence_continue_requests(&self) -> bool {
        let prev = self
            .fill_sequence_continue_requests
            .swap(0, Ordering::Relaxed);
        prev > 0
    }
    /// Replaces the current action policy and broadcasts it if it changed.
    pub fn set_action_policy(&self, policy: ActionPolicyMsg) {
        let mut policy = policy;
        if crate::runtime_mode::is_hitl() {
            let button_interlock_ok = self.hitl_button_interlock_satisfied();
            let launch_interlock_ok = self.hitl_launch_interlock_satisfied();
            policy.key_enabled = true;
            policy.software_buttons_enabled = true;
            for control in &mut policy.controls {
                control.enabled = true;
                control.blink = crate::sequences::BlinkMode::None;
                let cmd = control.cmd.as_str();
                let button_interlock_exempt = matches!(
                    cmd,
                    "Abort"
                        | "Postinit"
                        | "ToggleButtonInterlock"
                        | "ToggleLaunchInterlock"
                        | "TogglePlumbingDelayInterlock"
                        | "ToggleChecklistInterlock"
                        | "ToggleSupplyInterlock"
                        | "ToggleBoardStateProofInterlock"
                        | "TogglePhysicalLaunchMode"
                        | "ResetLaunchLatch"
                );
                if !button_interlock_ok && !button_interlock_exempt {
                    control.enabled = false;
                }
                if !launch_interlock_ok && matches!(cmd, "Launch" | "GroundStationLaunch") {
                    control.enabled = false;
                }
            }
        }
        for control in &mut policy.controls {
            if let Some(view) = crate::sequences::network_output_view(&control.cmd)
                && (!crate::rrls::is_rrls() || crate::rrls::takeover_active())
            {
                control.requested = Some(view.requested);
                control.actuated = view.confirmed;
                control.network_note = crate::sequences::network_output_note(view);
            }
            if control.cmd == "Abort" && self.abort_indicator_latched() {
                control.actuated = Some(true);
            }
            if crate::runtime_mode::is_hitl() {
                match control.cmd.as_str() {
                    "ToggleButtonInterlock" => {
                        control.actuated = Some(self.hitl_button_interlock_enabled())
                    }
                    "ToggleLaunchInterlock" => {
                        control.actuated = Some(self.hitl_launch_interlock_enabled())
                    }
                    "TogglePlumbingDelayInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(0));
                    }
                    "ToggleChecklistInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(1));
                    }
                    "ToggleBoardStateProofInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(3));
                    }
                    "ToggleSupplyInterlock" => {
                        control.actuated = Some(self.hitl_safety_interlock_enabled(2));
                    }
                    "TogglePhysicalLaunchMode" => {
                        control.actuated = Some(self.hitl_physical_launch_uses_ground_station())
                    }
                    "ResetLaunchLatch" => control.actuated = Some(self.launch_indicator_latched()),
                    "Launch" | "GroundStationLaunch" if self.launch_indicator_latched() => {
                        control.actuated = Some(true);
                    }
                    _ => {}
                }
            }
        }
        crate::gse::decorate_policy(self, &mut policy);
        crate::igt::decorate_policy(self, &mut policy);
        // Expose idempotent supply closes using their backend command gate
        // before unknown feedback disables ambiguous toggles.
        for (toggle, close) in [("Nitrogen", "NitrogenClose"), ("Nitrous", "NitrousClose")] {
            if !policy.controls.iter().any(|control| control.cmd == close)
                && let Some(mut control) = policy
                    .controls
                    .iter()
                    .find(|control| control.cmd == toggle)
                    .cloned()
            {
                control.cmd = close.into();
                control.enabled = self.is_command_allowed(match close {
                    "NitrogenClose" => &TelemetryCommand::NitrogenClose,
                    _ => &TelemetryCommand::NitrousClose,
                });
                control.actuated = None;
                policy.controls.push(control);
            }
        }
        for control in &mut policy.controls {
            let close_key = match control.cmd.as_str() {
                "NitrogenClose" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "NitrousClose" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8)
                }
                _ => None,
            };
            if let Some(key) = close_key {
                // Explicit closes describe the independently observed CLOSED position.
                // Pending intent and absent/expired feedback never confirm that position.
                control.actuated = if self.get_pending_umbilical_valve_state(key).is_none() {
                    self.get_umbilical_valve_state(key).map(|open| !open)
                } else {
                    None
                };
            }
        }
        for control in &mut policy.controls {
            let key = match control.cmd.as_str() {
                "Pilot" => Some(crate::rocket_commands::ValveBoardCommands::PilotOpen as u8),
                "NormallyOpen" => {
                    Some(crate::rocket_commands::ValveBoardCommands::NormallyOpenOpen as u8)
                }
                "Igniter" => Some(crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8),
                "RetractPlumbing" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8)
                }
                "Nitrogen" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "Nitrous" => Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8),
                _ => None,
            };
            if let Some(key) = key
                && self.get_pending_umbilical_valve_state(key).is_none()
                && self.get_umbilical_valve_state(key).is_none()
            {
                control.enabled = false;
                control.actuated = None;
                control.blink = crate::sequences::BlinkMode::None;
            }
        }
        // Commanded vs confirmed: while a valve command awaits its owner
        // board's report, `requested` carries the commanded position (open =
        // true); `actuated` stays the last confirmed one. No pending command
        // leaves `requested` as it was (None for valves).
        for control in &mut policy.controls {
            let key = match control.cmd.as_str() {
                "Pilot" => Some(crate::rocket_commands::ValveBoardCommands::PilotOpen as u8),
                "NormallyOpen" => {
                    Some(crate::rocket_commands::ValveBoardCommands::NormallyOpenOpen as u8)
                }
                "Dump" => Some(crate::rocket_commands::ValveBoardCommands::DumpOpen as u8),
                "Igniter" => Some(crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8),
                "RetractPlumbing" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8)
                }
                "Nitrogen" => {
                    Some(crate::rocket_commands::ActuatorBoardCommands::NitrogenOpen as u8)
                }
                "Nitrous" => Some(crate::rocket_commands::ActuatorBoardCommands::NitrousOpen as u8),
                _ => None,
            };
            if let Some(pending) = key.and_then(|key| self.get_pending_umbilical_valve_state(key)) {
                control.requested = Some(pending);
            }
        }
        for control in &mut policy.controls {
            if crate::sequences::is_station_utility_command(&control.cmd) {
                control.enabled = true;
                control.blink = crate::sequences::BlinkMode::None;
            }
        }
        if let Some(reason) =
            crate::checklists::launch_block().filter(|_| self.checklist_enforcement_enabled())
        {
            for control in &mut policy.controls {
                if matches!(control.cmd.as_str(), "Launch" | "GroundStationLaunch") {
                    control.enabled = false;
                    control.disabled_reason = Some(reason.clone());
                    control.blink = crate::sequences::BlinkMode::None;
                }
            }
        }
        crate::ignition_pair::project_policy(self, &mut policy);
        let mut slot = self.action_policy.lock().unwrap();
        if *slot == policy {
            return;
        }
        *slot = policy.clone();
        drop(slot);
        // RRLS-local sequence policy is not the paired primary's policy. Keep
        // WebSocket and HTTP presentation on the same authoritative projection.
        let published = self.action_policy_snapshot();
        crate::policy_change_log::note_policy(&published);
        let _ = self.action_policy_tx.send(published);
    }
    /// Rebroadcasts the current action-policy snapshot without requiring a state change.
    pub fn broadcast_action_policy_snapshot(&self) {
        let published = self.action_policy_snapshot();
        crate::policy_change_log::note_policy(&published);
        let _ = self.action_policy_tx.send(published);
    }
    #[cfg(test)] // Test publication helper; production saves use the atomic API transaction.
    pub fn set_fill_targets(&self, targets: FillTargetsConfig) {
        let mut slot = self.fill_targets.lock().unwrap();
        if *slot == targets {
            return;
        }
        let source_changed = slot.fill_source != targets.fill_source;
        *slot = targets;
        drop(slot);
        if source_changed {
            *self.latest_fill_mass_kg.lock().unwrap() = None;
            self.gse.lock().unwrap().observe_mass(None);
        }
        self.broadcast_fill_targets_snapshot();
    }
    /// Applies the current software-action policy to decide whether a command can run.
    pub fn is_command_allowed(&self, cmd: &TelemetryCommand) -> bool {
        crate::launch_lock::command_refusal(self, cmd).is_none()
            && self.is_command_allowed_unlocked(cmd)
    }
    /// The station's own supply close (`AutomaticNitrogenClose`,
    /// `AutomaticNitrousClose`): the launch lock is for commands by hand.
    pub(crate) fn is_automatic_close_allowed(&self, cmd: &TelemetryCommand) -> bool {
        self.is_command_allowed_unlocked(cmd)
    }
    fn is_command_allowed_unlocked(&self, cmd: &TelemetryCommand) -> bool {
        if crate::sequence_access::refusal(self, cmd).is_some() {
            return false;
        }
        // Kalman stop/reset after a station Launch, Kalman start outside HITL.
        if crate::fc_kalman::refusal(self, cmd).is_some() {
            return false;
        }
        // Ground test controls (integrated ground test, or HITL with the
        // replay) and FcSdRetry: own gates.
        if let Some(gate) = crate::igt::command_gate(self, cmd) {
            return gate.is_ok();
        }
        // The ground-test image Launch latch, the IGT Launch gate, and the HITL
        // replay's GroundStationLaunch and phase-step refusals.
        if crate::igt::launch_command_refusal(self, cmd).is_some() {
            return false;
        }
        if matches!(
            cmd,
            TelemetryCommand::AdvanceFlightState
                | TelemetryCommand::RewindFlightState
                | TelemetryCommand::OperatorPhase { .. }
        ) && crate::igt::phase_step_refusal(self).is_some()
        {
            return false;
        }
        if self.operator_queue.fill_launch_active()
            && crate::sequences::is_fill_system_control(command_name(cmd))
        {
            return false;
        }
        if let TelemetryCommand::OperatorPhase { intent } = cmd {
            if !intent.validate(self) {
                return false;
            }
            if intent.local() {
                return crate::operator_phase::local_allowed(self)
                    && crate::operator_phase::button_allowed(self)
                    && crate::operator_phase::controls_allowed(self);
            }
        }

        if let Some(enabled) = crate::operator_phase::enabled_for_name(self, command_name(cmd)) {
            return enabled;
        }
        let cmd = match cmd {
            TelemetryCommand::FillWithRecording { .. } => &TelemetryCommand::StartFill,
            TelemetryCommand::FillDumpRequest { request } => request.plain(),
            other => other,
        };
        if !crate::rrls::is_rrls()
            && crate::ignition_pair::command_requires_pair(cmd)
            && crate::ignition_pair::command_readiness(self, cmd).is_err()
        {
            return false;
        }
        if crate::board_abort::launch_command(command_name(cmd))
            && (self.board_abort.launch_abort_mask(self) != 0
                || !crate::actuator_plumbing::retraction_gate(self).allowed)
        {
            return false;
        }
        if crate::rrls::is_rrls() {
            if crate::rrls::takeover_active()
                && crate::command_proxy::takeover_operation(command_name(cmd))
            {
                return true;
            }
            return matches!(cmd, TelemetryCommand::ResetTClock);
        }
        if crate::sequences::is_station_utility_command(command_name(cmd)) {
            // These utilities have no flight-state or physical-interlock
            // restriction; retain the explicit software-control disable.
            return self.action_policy.lock().unwrap().software_buttons_enabled;
        }
        if let Some(allowed) = crate::gse::command_allowed(self, cmd) {
            return allowed;
        }
        if crate::runtime_mode::is_hitl() {
            let exempt = matches!(
                cmd,
                TelemetryCommand::Abort
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::ToggleButtonInterlock
                    | TelemetryCommand::ToggleGroundStationControl
                    | TelemetryCommand::ToggleLaunchInterlock
                    | TelemetryCommand::TogglePlumbingDelayInterlock
                    | TelemetryCommand::ToggleChecklistInterlock
                    | TelemetryCommand::ToggleSupplyInterlock
                    | TelemetryCommand::ToggleBoardStateProofInterlock
                    | TelemetryCommand::TogglePhysicalLaunchMode
                    | TelemetryCommand::ToggleAvBayUnderglow
                    | TelemetryCommand::ToggleFlightBuzzer
                    | TelemetryCommand::ResetLaunchLatch
            );
            if !exempt && !self.hitl_button_interlock_satisfied() {
                return false;
            }
            if matches!(
                cmd,
                TelemetryCommand::Launch | TelemetryCommand::GroundStationLaunch
            ) && !self.hitl_launch_interlock_satisfied()
            {
                return false;
            }
            true
        } else {
            if crate::flight_sim::sim_mode_enabled() {
                return true;
            }
            if matches!(
                cmd,
                TelemetryCommand::Abort
                    | TelemetryCommand::Postinit
                    | TelemetryCommand::NitrogenClose
                    | TelemetryCommand::NitrousClose
                    | TelemetryCommand::ContinueFillSequence
            ) {
                return true;
            }
            let name = command_name(cmd);
            let policy = self.action_policy.lock().unwrap();
            if !policy.software_buttons_enabled {
                return false;
            }
            policy
                .controls
                .iter()
                .find(|c| c.cmd == name)
                .map(|c| c.enabled)
                .unwrap_or(false)
        }
    }
    /// Records when a command was last accepted by the backend.
    pub fn record_command_accepted(&self, cmd: &TelemetryCommand, ts_ms: u64) {
        let mut map = self.last_command_ms.lock().unwrap();
        map.insert(command_name(cmd).to_string(), ts_ms);
    }
    /// Read-only duplicate classification: cannot refresh the dedup clock or
    /// invalidate an already admitted operator request.
    pub(crate) fn software_command_is_duplicate(
        &self,
        cmd: &TelemetryCommand,
        ts_ms: u64,
        window_ms: u64,
    ) -> bool {
        !matches!(cmd, TelemetryCommand::Abort)
            && self
                .last_command_ms
                .lock()
                .unwrap()
                .get(&command_dedup_key(cmd))
                .is_some_and(|last| ts_ms.saturating_sub(*last) < window_ms)
    }
    /// Records a software command only if it is not an immediate duplicate.
    pub fn record_software_command_if_fresh(
        &self,
        cmd: &TelemetryCommand,
        ts_ms: u64,
        duplicate_window_ms: u64,
    ) -> bool {
        if matches!(cmd, TelemetryCommand::Abort) {
            return true;
        }
        let mut map = self.last_command_ms.lock().unwrap();
        let key = command_dedup_key(cmd);
        if map
            .get(&key)
            .is_some_and(|last_ms| ts_ms.saturating_sub(*last_ms) < duplicate_window_ms)
        {
            return false;
        }
        map.insert(key, ts_ms);
        true
    }
}
