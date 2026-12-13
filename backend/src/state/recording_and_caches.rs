//! `AppState`: pending work, router flight state, recording status, alert acknowledgements, pending umbilical states and recent caches.

use super::*;

impl AppState {
    // HITL has no Abort-delivery gate that needs both ledgers at once.
    #[cfg(test)]
    pub(crate) fn has_pending_recovery_control_tx(&self) -> bool {
        self.has_pending_umbilical_control_tx() || self.has_pending_radio_control_tx()
    }
    /// A controller frame still owned by the umbilical writer (fill boards).
    pub(crate) fn has_pending_umbilical_control_tx(&self) -> bool {
        self.transport_tx_activity.has_pending_control()
    }
    /// A controller frame still owned by the AV-bay radio writer or the RRLS relay.
    pub(crate) fn has_pending_radio_control_tx(&self) -> bool {
        self.radio_tx_activity.has_pending_control() || crate::rrls::has_pending_recovery_control()
    }
    #[cfg(test)]
    pub(crate) fn has_pending_transport_tx(&self) -> bool {
        self.transport_tx_activity.has_pending()
            || self.radio_tx_activity.has_pending()
            || crate::rrls::status().queued_frames != 0
    }
    /// Reset derived samples after a physical KG50 input change. The caller
    /// invalidates GSE mass under its own sequence lock.
    pub fn clear_kg50_samples(&self) {
        self.loadcell_processing.reset_kg50_input();
        self.auto_zero.lock().unwrap().reset_kg50_input();
        self.recent_telemetry_cache.lock().unwrap().retain(|r| {
            !matches!(
                r.data_type.as_str(),
                "KG50" | "LOADCELL_50_WEIGHT_KG" | "LOADCELL_FILL_PERCENT"
            )
        });
        *self.latest_fill_mass_kg.lock().unwrap() = None;
        for data_type in ["KG50", "LOADCELL_50_WEIGHT_KG", "LOADCELL_FILL_PERCENT"] {
            let row = crate::types::TelemetryRow {
                timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
                data_type: data_type.into(),
                sender_id: "DAQ".into(),
                values: vec![None],
                over_range: 0,
                over_range_low: 0,
            };
            self.cache_recent_telemetry(row.clone());
            let _ = self.ws_tx.send(row);
        }
    }
    /// Reset derived samples after a physical KG1000 input change, as
    /// `clear_kg50_samples` does for KG50.
    pub fn clear_kg1000_samples(&self) {
        self.loadcell_processing.reset_input("KG1000");
        self.auto_zero.lock().unwrap().reset_kg1000_input();
        let kinds = ["KG1000", "LOADCELL_WEIGHT_KG"];
        self.recent_telemetry_cache
            .lock()
            .unwrap()
            .retain(|r| !kinds.contains(&r.data_type.as_str()));
        for data_type in kinds {
            let row = crate::types::TelemetryRow {
                timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
                data_type: data_type.into(),
                sender_id: "DAQ".into(),
                values: vec![None],
                over_range: 0,
                over_range_low: 0,
            };
            self.cache_recent_telemetry(row.clone());
            let _ = self.ws_tx.send(row);
        }
    }
    pub(crate) fn board_from_network_sender(&self, sender: &str) -> Option<Board> {
        if let Some(board) = Board::from_sender_id(canonical_sender_id(sender)) {
            return Some(board);
        }

        let address = sender
            .strip_prefix("@addr:")
            .and_then(|value| value.parse::<u32>().ok())?;
        if let Some(hostname) = self
            .topology_router
            .get()
            .and_then(|router| router.resolve_address(address))
            .map(|resolved| resolved.hostname)
        {
            return Board::from_sender_id(canonical_sender_id(hostname.as_ref()));
        }
        // Not yet resolved (an RRLS that has only listened, or before the
        // address advertisement): the compact source is the deterministic wire
        // identity of the board's sender name.
        Board::ALL
            .iter()
            .copied()
            .find(|board| sedsnet::packet::sender_address_u32(board.sender_id()) == address)
    }
    /// Converts compact on-wire address senders back to the stable board ID
    /// used by telemetry layout filters, persistence, and UI grouping.
    pub(crate) fn canonical_network_sender_id(&self, sender: &str) -> String {
        self.board_from_network_sender(sender)
            .map(|board| board.sender_id().to_string())
            .unwrap_or_else(|| canonical_sender_id(sender).to_string())
    }
    pub(super) fn queue_router_flight_state_update(&self, next_state: FlightState) {
        // RRLS projects the primary's state locally; observing it is not a
        // request to publish that state back through its read-only router.
        if crate::rrls::is_rrls() {
            return;
        }
        self.publish_router_flight_state(next_state);
    }
    pub(super) fn publish_router_flight_state(&self, next_state: FlightState) {
        let Some(router) = self.topology_router.get() else {
            log::warn!(
                "flight-state change not dispatched because topology router is not initialized state={next_state:?}"
            );
            return;
        };
        if let Err(err) = crate::network_variables::set_flight_state(router, next_state as u8) {
            log::warn!("failed to persist or publish flight-state network variable: {err}");
        }
    }
    pub fn sequence_policy_state_snapshot(&self) -> SequencePolicyState {
        *self.sequence_policy_state.lock().unwrap()
    }
    #[cfg(test)]
    pub fn set_sequence_policy_state(&self, snapshot: SequencePolicyState) {
        *self.sequence_policy_state.lock().unwrap() = snapshot;
    }
    pub fn telemetry_db_pool(&self) -> SqlitePool {
        self.db.lock().unwrap().clone()
    }
    /// The live recording for HTTP readers: read-only connections beside
    /// the DB worker's own (`telemetry_db::read_pool`).
    pub fn telemetry_read_pool(&self) -> SqlitePool {
        let path = self.telemetry_db_path();
        crate::telemetry_db::read_pool::reader(&path, self.telemetry_db_pool())
    }
    pub fn telemetry_db_path(&self) -> String {
        self.db_path.lock().unwrap().clone()
    }
    pub fn replace_telemetry_db(&self, db: SqlitePool, path: String) {
        *self.db.lock().unwrap() = db;
        *self.db_path.lock().unwrap() = path.clone();
        let mut recording = self.recording_status.lock().unwrap();
        recording.db_path = Some(path);
    }
    /// The DB actor owns mode/path; capture fields are kept from the current
    /// status (owned by `update_recording_captures`).
    pub fn set_recording_status(&self, mut status: RecordingStatusMsg) {
        {
            let mut current = self.recording_status.lock().unwrap();
            status.captures = current.captures.clone();
            status.always_on = self.recording_store.rolling_enabled();
            *current = status.clone();
        }
        let _ = self.recording_status_tx.send(status);
        let current_policy = self.action_policy_snapshot();
        self.set_action_policy(current_policy);
    }
    /// Publishes the in-progress event captures to every client.
    pub fn update_recording_captures(&self, captures: Vec<crate::recording_store::CaptureBrief>) {
        let status = {
            let mut current = self.recording_status.lock().unwrap();
            if current.captures == captures {
                return;
            }
            current.captures = captures;
            current.always_on = self.recording_store.rolling_enabled();
            current.clone()
        };
        let _ = self.recording_status_tx.send(status);
    }
    pub fn recording_status_snapshot(&self) -> RecordingStatusMsg {
        self.recording_status.lock().unwrap().clone()
    }
    pub fn broadcast_dashboard_reset(&self) {
        let _ = self.dashboard_reset_tx.send(());
    }
    /// Returns the shared backend-driven alert-ack snapshot.
    pub fn alert_ack_state_snapshot(&self) -> AlertAckStateMsg {
        self.alert_ack_state.lock().unwrap().clone()
    }
    /// Updates warning and error ack timestamps together and broadcasts once if either changed.
    pub fn acknowledge_alerts_through(
        &self,
        warning_timestamp_ms: i64,
        error_timestamp_ms: i64,
    ) -> AlertAckStateMsg {
        let mut slot = self.alert_ack_state.lock().unwrap();
        let next_warning_ts = warning_timestamp_ms.max(slot.warning_ack_timestamp_ms);
        let next_error_ts = error_timestamp_ms.max(slot.error_ack_timestamp_ms);
        let changed = next_warning_ts != slot.warning_ack_timestamp_ms
            || next_error_ts != slot.error_ack_timestamp_ms;

        slot.warning_ack_timestamp_ms = next_warning_ts;
        slot.error_ack_timestamp_ms = next_error_ts;
        let snapshot = slot.clone();
        drop(slot);

        if changed {
            let _ = self.alert_ack_tx.send(snapshot.clone());
        }

        snapshot
    }
    /// Hide events at or before `cutoff_ms` from history and the alarm cache,
    /// and tell every viewer. Acknowledgments and active conditions are unchanged.
    pub fn clear_alert_history_through(&self, cutoff_ms: i64) -> AlertAckStateMsg {
        let mut slot = self.alert_ack_state.lock().unwrap();
        let changed = cutoff_ms > slot.history_cleared_through_ms;
        slot.history_cleared_through_ms = slot.history_cleared_through_ms.max(cutoff_ms);
        let snapshot = slot.clone();
        drop(slot);
        self.recent_alerts_cache
            .lock()
            .unwrap()
            .retain(|alert| alert.timestamp_ms > snapshot.history_cleared_through_ms);
        if changed {
            let _ = self.alert_ack_tx.send(snapshot.clone());
        }
        snapshot
    }
    pub fn set_pending_umbilical_valve_state(&self, cmd_id: u8, value: bool) {
        // An old report cannot become confirmation again when a command times
        // out. Preserve the requested target separately for operator reversal.
        let mut pending = self.pending_umbilical_valve_states.lock().unwrap();
        self.umbilical_valve_states.lock().unwrap().remove(&cmd_id);
        pending.insert(
            cmd_id,
            PendingUmbilicalValveState {
                target: value,
                set_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        );
    }
    pub fn get_pending_umbilical_valve_state(&self, cmd_id: u8) -> Option<bool> {
        self.pending_umbilical_valve_states
            .lock()
            .unwrap()
            .get(&cmd_id)
            .map(|pending| pending.target)
    }
    pub fn reconcile_pending_umbilical_valve_state(
        &self,
        cmd_id: u8,
        actual: bool,
        mismatch_timeout: std::time::Duration,
    ) -> bool {
        let retract_running =
            cmd_id == RETRACT_PLUMBING_KEY && crate::actuator_plumbing::retract_motion_active(self);
        let mut pending = self.pending_umbilical_valve_states.lock().unwrap();
        let Some(entry) = pending.get(&cmd_id).copied() else {
            return false;
        };
        let mut confirmed = self.umbilical_valve_states.lock().unwrap();
        let now = std::time::Instant::now();
        let simulation_ms = crate::simulation_clock_ms();
        let post_target = confirmed.get(&cmd_id).is_some_and(|capture| {
            capture.on == actual && capture.after_pending(&entry, now, simulation_ms)
        });
        if entry.target == actual && post_target {
            pending.remove(&cmd_id);
            return true;
        }
        if entry.expired(mismatch_timeout) && !(retract_running && entry.target) {
            pending.remove(&cmd_id);
            confirmed.remove(&cmd_id);
            return true;
        }
        false
    }
    /// Appends a telemetry row to the in-memory reseed cache and prunes old entries.
    pub fn cache_recent_telemetry(&self, row: TelemetryRow) {
        // Live GPS is observed at packet decoding with its source timestamp.
        // Receipt-only cache/history rows cannot establish a receiver lock.
        if !crate::gps_fix::is_rocket_gps_type(&row.data_type) {
            crate::antenna::observe(&row);
        }
        crate::flight_maxima::observe_row(self, &row);
        crate::los_predict::observe_row(&row);
        crate::live_prediction::observe_row(&row);
        crate::motor_prediction::observe_row(&row);
        const CACHE_WINDOW_MS: i64 = 20 * 60 * 1000;
        const CACHE_MAX_ROWS: usize = 250_000;

        // The cache is a bridge for startup/reconnect reseeds, not a second source of truth.
        let mut q = self.recent_telemetry_cache.lock().unwrap();
        q.push_back(row);

        let newest_ts = q.back().map(|r| r.timestamp_ms).unwrap_or(0);
        let cutoff = newest_ts.saturating_sub(CACHE_WINDOW_MS);
        while let Some(front) = q.front() {
            if front.timestamp_ms < cutoff {
                q.pop_front();
            } else {
                break;
            }
        }

        while q.len() > CACHE_MAX_ROWS {
            q.pop_front();
        }
    }
    /// Returns a point-in-time clone of the recent telemetry cache.
    pub fn recent_telemetry_snapshot(&self) -> Vec<TelemetryRow> {
        self.recent_telemetry_cache
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }
    /// Appends an alert to the in-memory reseed cache and prunes old entries.
    pub fn cache_recent_alert(&self, alert: AlertDto) {
        const CACHE_WINDOW_MS: i64 = 20 * 60 * 1000;
        const CACHE_MAX_ROWS: usize = 4_096;

        let mut q = self.recent_alerts_cache.lock().unwrap();
        q.push_back(alert);

        let newest_ts = q.back().map(|r| r.timestamp_ms).unwrap_or(0);
        let cutoff = newest_ts.saturating_sub(CACHE_WINDOW_MS);
        while let Some(front) = q.front() {
            if front.timestamp_ms < cutoff {
                q.pop_front();
            } else {
                break;
            }
        }

        while q.len() > CACHE_MAX_ROWS {
            q.pop_front();
        }
    }
    /// Returns a point-in-time clone of the recent alert cache.
    pub fn recent_alerts_snapshot(&self) -> Vec<AlertDto> {
        self.recent_alerts_cache
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .collect()
    }
    pub fn clear_runtime_data_for_sim_reset(&self) {
        self.igniter_sense
            .lock()
            .unwrap()
            .reset_reception(std::time::Instant::now());
        self.network_health.lock().unwrap().clear();
        self.ring_buffer.lock().unwrap().clear();
        self.recent_telemetry_cache.lock().unwrap().clear();
        self.recent_alerts_cache.lock().unwrap().clear();
        self.latest_gps_fix_by_sender.lock().unwrap().clear();
        self.latest_gps_satellites_by_sender.lock().unwrap().clear();
        self.umbilical_valve_states.lock().unwrap().clear();
        for status in self.board_status.lock().unwrap().values_mut() {
            status.last_seen_ms = None;
            status.last_seen_instant = None;
            status.ema_gap_ms = None;
            status.warned = false;
        }
        *self.latest_ox_tank_pressure.lock().unwrap() = None;
        crate::gse::progress::replace_runtime_for_sim_reset(self);
        *self.latest_fill_mass_kg.lock().unwrap() = None;
        self.last_command_ms.lock().unwrap().clear();
        self.fill_sequence_continue_requests
            .store(0, Ordering::Relaxed);
    }
}
