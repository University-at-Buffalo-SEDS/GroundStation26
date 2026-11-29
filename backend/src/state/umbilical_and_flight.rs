//! `AppState`: umbilical valve states, shutdown, local flight state and phase publication.

use super::*;

impl AppState {
    /// Stores a board-confirmed umbilical valve state, never a requested target.
    #[cfg(test)]
    pub fn set_umbilical_valve_state(&self, cmd_id: u8, on: bool) {
        self.gse.lock().unwrap().observe_valve(cmd_id, on);
        let mut map = self.umbilical_valve_states.lock().unwrap();
        map.insert(
            cmd_id,
            ConfirmedUmbilicalValveState {
                on,
                received_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        );
    }
    /// Physical source freshness controls ACK admission; display storage and
    /// requested targets never upgrade an old capture into a new confirmation.
    #[cfg(test)]
    pub(crate) fn set_umbilical_valve_state_source(
        &self,
        cmd_id: u8,
        on: bool,
        source_ms: i64,
        receipt_ms: i64,
        packet_id: u64,
    ) -> bool {
        self.set_umbilical_valve_state_captured(
            cmd_id,
            on,
            source_ms,
            packet_id,
            crate::gse::ValveReceipt {
                source_epoch: 0,
                network_ms: receipt_ms,
                monotonic_at: std::time::Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            },
        )
    }
    /// Apply one source capture using its original ingress clocks, not the time
    /// spent waiting for probes, discovery or a contended state lock.
    pub(crate) fn set_umbilical_valve_state_captured(
        &self,
        cmd_id: u8,
        on: bool,
        source_ms: i64,
        packet_id: u64,
        receipt: crate::gse::ValveReceipt,
    ) -> bool {
        let receipt_at = receipt.monotonic_at;
        let receipt_simulation_ms = receipt.simulation_ms;
        // GSE → pending → confirmed matches controller command insertion.
        // Keep preparation and commit under this short ordered scope.
        let mut runtime = self.gse.lock().unwrap();
        let Some(prepared) =
            runtime.prepare_valve_source(cmd_id, on, source_ms, packet_id, receipt)
        else {
            return false;
        };
        let Some(capture) = ConfirmedUmbilicalValveState::source_capture(
            on,
            receipt_at,
            receipt_simulation_ms,
            prepared.age_ms,
        ) else {
            return false;
        };
        // Serialize target insertion with source confirmation using the same
        // short pending→confirmed order as timeout/reconciliation paths.
        let pending = self.pending_umbilical_valve_states.lock().unwrap();
        let now = std::time::Instant::now();
        let simulation_ms = crate::simulation_clock_ms();
        if !capture.fresh_at(now, simulation_ms) {
            return false;
        }
        if pending
            .get(&cmd_id)
            .is_some_and(|target| !capture.after_pending(target, now, simulation_ms))
        {
            runtime.commit_valve_source(prepared, false);
            return false;
        }
        runtime.commit_valve_source(prepared, true);
        self.umbilical_valve_states
            .lock()
            .unwrap()
            .insert(cmd_id, capture);
        true
    }
    /// Records when any telemetry packet last reached the backend router.
    pub fn mark_packet_received(&self, timestamp_ms: u64) {
        self.last_packet_rx_ms
            .fetch_max(timestamp_ms, Ordering::Relaxed);
    }
    /// Returns the timestamp of the most recent telemetry packet seen by the backend.
    #[allow(dead_code)]
    pub fn last_packet_received_ms(&self) -> u64 {
        self.last_packet_rx_ms.load(Ordering::Relaxed)
    }
    /// Conservative capture-time estimate for remote presentation barriers.
    /// A report received after a barrier may still represent an older capture;
    /// this comparison never establishes causal command execution.
    pub(crate) fn umbilical_report_after(&self, cmd_id: u8, barrier: std::time::Instant) -> bool {
        self.umbilical_valve_states
            .lock()
            .unwrap()
            .get(&cmd_id)
            .is_some_and(|sample| sample.received_at > barrier)
    }
    /// One bounded same-frame copy of fresh board output evidence. Never a
    /// requested target, SDK ACK, valve-position or fluid-flow measurement.
    pub(crate) fn umbilical_stream_outputs(
        &self,
    ) -> [Option<crate::sequence_stream::CapturedOutput>; 6] {
        let now = std::time::Instant::now();
        let simulation = crate::simulation_clock_ms();
        let map = self.umbilical_valve_states.lock().unwrap();
        [
            0,
            1,
            2,
            9,
            10,
            crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8,
        ]
        .map(|key| {
            let observed = map.get(&key)?;
            if !observed.fresh_at(now, simulation) {
                return None;
            }
            let age = match (observed.simulation_ms, simulation) {
                (Some(at), Some(now)) => now.checked_sub(at)?,
                (None, None) => now
                    .checked_duration_since(observed.received_at)?
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                _ => return None,
            };
            Some(crate::sequence_stream::CapturedOutput {
                value: observed.on,
                age_ms: age,
            })
        })
    }
    /// Pending targets are inserted only after the existing station/model
    /// queue accepts the command. They are never board ACK or motion evidence.
    pub(crate) fn umbilical_stream_commands(
        &self,
    ) -> [Option<crate::sequence_stream::CapturedOutput>; 6] {
        let now = std::time::Instant::now();
        let simulation = crate::simulation_clock_ms();
        let pending = self.pending_umbilical_valve_states.lock().unwrap();
        [
            0,
            1,
            2,
            9,
            10,
            crate::rocket_commands::ActuatorBoardCommands::IgniterOn as u8,
        ]
        .map(|key| {
            let target = pending.get(&key)?;
            let age = match (target.simulation_ms, simulation) {
                (Some(at), Some(now)) => now.checked_sub(at)?,
                (None, None) => now
                    .checked_duration_since(target.set_at)?
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
                _ => return None,
            };
            if age > 2000 {
                return None;
            }
            Some(crate::sequence_stream::CapturedOutput {
                value: target.target,
                age_ms: age,
            })
        })
    }
    /// Looks up the cached state for a specific umbilical valve command id.
    pub fn get_umbilical_valve_state(&self, cmd_id: u8) -> Option<bool> {
        let map = self.umbilical_valve_states.lock().unwrap();
        let observed = map.get(&cmd_id)?;
        let fresh = match (crate::simulation_clock_ms(), observed.simulation_ms) {
            (Some(now), Some(then)) => now
                .checked_sub(then)
                .is_some_and(|age| age <= UMBILICAL_PENDING_VALVE_TIMEOUT.as_millis() as u64),
            _ => observed.received_at.elapsed() <= UMBILICAL_PENDING_VALVE_TIMEOUT,
        };
        fresh.then_some(observed.on)
    }
    /// Subscribes a task to the app-wide shutdown broadcast channel.
    pub fn shutdown_subscribe(&self) -> broadcast::Receiver<()> {
        // Subscribe before checking the latch so a request racing with worker
        // startup is either received normally or replayed below. Shutdown is
        // idempotent; late workers must not wait forever for another request.
        let receiver = self.shutdown_tx.subscribe();
        if self.shutdown_requested.load(Ordering::SeqCst) {
            let _ = self.shutdown_tx.send(());
        }
        receiver
    }
    /// Broadcasts a shutdown request to all long-running tasks.
    pub fn request_shutdown(&self) -> bool {
        let first = self
            .shutdown_requested
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();
        if first {
            self.ignition_observer.invalidate();
            self.control_ingress.seal();
            let _ = self.shutdown_tx.send(());
        }
        first
    }
    /// Updates local flight state, notifies subscribers, and persists the transition asynchronously.
    pub fn set_local_flight_state(&self, next_state: FlightState) {
        if next_state == FlightState::Launch {
            self.request_local_launch_state(None);
            return;
        }
        self.set_local_flight_state_inner(next_state, None, true);
    }
    pub(crate) fn request_local_launch_state(&self, launch_revision: Option<u64>) {
        if self.local_flight_state_snapshot() == FlightState::Launch {
            return;
        }
        let result = self
            .topology_router
            .get()
            .ok_or_else(|| "Router unavailable; Launch was not admitted".to_string())
            .and_then(|router| crate::gse::queue_state_launch(self, router, launch_revision));
        if let Err(error) = result {
            crate::web::emit_notification_warning(self, error);
        }
    }
    /// Unit-fixture phase setup, not a production Launch authority shortcut.
    #[cfg(test)]
    pub(crate) fn set_preexisting_flight_state_for_test(&self, next: FlightState) {
        self.set_local_flight_state_inner(next, None, false);
    }
    /// Moves the RAM state only; `observe_local_flight_state_change` is owed
    /// for the returned previous state. None: it was there already.
    pub(crate) fn move_local_flight_state(&self, next_state: FlightState) -> Option<FlightState> {
        let mut slot = self.state.lock().unwrap();
        (*slot != next_state).then(|| std::mem::replace(&mut *slot, next_state))
    }
    pub(super) fn set_local_flight_state_inner(
        &self,
        next_state: FlightState,
        clock_claim: Option<&crate::gse::OperatorDispatchClaim>,
        publish_managed: bool,
    ) {
        if let Some(previous_state) = self.move_local_flight_state(next_state) {
            self.observe_local_flight_state_change(
                previous_state,
                next_state,
                clock_claim,
                publish_managed,
            );
        }
    }
    /// Everything a local flight-state change publishes after the RAM state
    /// moved: the simulator, the managed FLIGHT_STATE, the dashboard, the
    /// T-clock and the recording. `set_local_flight_state` and Recover station
    /// (which moves the RAM state under its own guards) share it.
    pub(crate) fn observe_local_flight_state_change(
        &self,
        previous_state: FlightState,
        next_state: FlightState,
        clock_claim: Option<&crate::gse::OperatorDispatchClaim>,
        publish_managed: bool,
    ) {
        if next_state == FlightState::Launch
            && matches!(
                previous_state,
                FlightState::Startup
                    | FlightState::Idle
                    | FlightState::PreFill
                    | FlightState::FillTest
                    | FlightState::NitrogenFill
                    | FlightState::NitrousFill
                    | FlightState::Armed
            )
        {
            if let Some(claim) = clock_claim {
                self.confirm_new_launch_cycle_admitted(claim);
            } else {
                self.confirm_new_launch_cycle();
            }
        }
        // Keep the simulator in lock-step with the real backend state machine.
        crate::flight_sim::sync_local_flight_state(next_state);
        if publish_managed {
            self.queue_router_flight_state_update(next_state);
        }

        let _ = self.state_tx.send(FlightStateMsg { state: next_state });
        self.broadcast_fill_targets_snapshot();
        let ts_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
        let clock_timestamp =
            telemetry_task::procedure_clock::for_wall(ts_ms as u64).timestamp_ms();
        if let Some(claim) = clock_claim {
            self.update_launch_clock_for_state_admitted(next_state, clock_timestamp, claim);
        } else {
            self.update_launch_clock_for_state(next_state, clock_timestamp);
        }
        let tx = self.db_queue_tx.clone();
        self.db_write_runtime.spawn(async move {
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms: ts_ms,
                        state_code: next_state as i64,
                    },
                ))
                .await;
        });
    }
    /// The Aborted FLIGHT_STATE of an admitted LOCAL explicit Stop, handed to
    /// the SDK before anything is saved. None: this station writes none.
    pub(crate) fn publish_local_manual_stop(
        &self,
        router: &Router,
    ) -> anyhow::Result<Option<sedsnet::packet::Packet>> {
        // An RRLS in takeover is the AV bay's station: its own Abort writes the
        // Aborted FLIGHT_STATE like the primary's (only RF and PB's way to take
        // it). Its projections of the primary's state still never publish.
        if crate::rrls::is_rrls() && !crate::rrls::takeover_active() {
            return Ok(None);
        }
        crate::network_variables::publish_aborted(router).map(Some)
    }
    /// Tell the dashboards at once; `record_local_manual_stop` tells them
    /// again once every earlier record is written.
    pub(crate) fn show_local_manual_stop(&self) {
        let _ = self.state_tx.send(FlightStateMsg {
            state: FlightState::Aborted,
        });
    }
    /// Observations of an admitted LOCAL explicit Stop; never a state finalizer.
    /// The live Recording still prevents reset completion during this work.
    pub(crate) fn record_local_manual_stop(
        &self,
        flight_state: anyhow::Result<Option<sedsnet::packet::Packet>>,
    ) {
        let saved = flight_state.and_then(|packet| match (self.topology_router.get(), packet) {
            (Some(router), Some(packet)) => {
                crate::network_variables::record_aborted(router, &packet)
            }
            _ => Ok(()),
        });
        if let Err(err) = saved {
            log::warn!("failed to persist or publish the Aborted flight state: {err}");
        }
        // A Launch the SDK took before the press finishes its own records
        // under the dispatch gate; show the Abort after it, never before.
        crate::gse::with_command_gate(|| {
            let actual = self.local_flight_state_snapshot();
            crate::flight_sim::sync_local_flight_state(actual);
            let _ = self.state_tx.send(FlightStateMsg { state: actual });
        });
        self.broadcast_fill_targets_snapshot();
        let tx = self.db_queue_tx.clone();
        let timestamp_ms = telemetry_task::get_current_timestamp_ms() as i64;
        self.db_write_runtime.spawn(async move {
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: FlightState::Aborted as i64,
                    },
                ))
                .await;
        });
    }
    /// Post-admission observations only. Re-read current phase so a later Stop
    /// or reset is never overwritten by a stale Idle notification. Startup->Idle
    /// does not change any valid Idle/T-/T+ clock (launch_clock_for_transition).
    pub(crate) fn observe_automatic_idle_admission(
        self: &Arc<Self>,
        claim: crate::gse::OperatorDispatchClaim,
    ) {
        let actual = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: actual });
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_now(self);
        self.broadcast_action_policy_snapshot();
        // Historical admitted event, never a desired-state/control finalizer.
        // Preserve the existing cancellation-independent recording enqueue;
        // the counted owner survives until the DB queue accepts or closes.
        // Actual actor fsync remains the existing recording contract.
        let timestamp_ms = telemetry_task::get_current_timestamp_ms() as i64;
        let tx = self.db_queue_tx.clone();
        self.db_write_runtime.spawn(async move {
            let _claim = claim;
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: FlightState::Idle as i64,
                    },
                ))
                .await;
        });
    }
    /// Historical observation of an ALREADY admitted automatic original. This
    /// cannot run another state producer, change model/clock, or write desired JSON.
    pub(crate) fn observe_automatic_phase_admission(
        self: &Arc<Self>,
        claim: crate::gse::OperatorDispatchClaim,
        admitted: FlightState,
        original_utc: u64,
    ) {
        let actual = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: actual });
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
        let tx = self.db_queue_tx.clone();
        let timestamp_ms = original_utc.min(i64::MAX as u64) as i64;
        self.db_write_runtime.spawn(async move {
            let _claim = claim;
            let _ = tx
                .send(DbQueueItem::Write(
                    crate::telemetry_db::DbWrite::FlightState {
                        timestamp_ms,
                        state_code: admitted as i64,
                    },
                ))
                .await;
        });
    }
    /// Pure RAM/broadcast publication under the verified original Stop gate.
    /// The coordinator already persisted/queued the original managed packet;
    /// do not call the generic setter or mutate T0/session here.
    pub(crate) fn publish_verified_startup_under_gate(&self, current: &mut FlightState) {
        *current = FlightState::Startup;
        self.abort_indicator_latched.store(false, Ordering::SeqCst);
        self.launch_indicator_latched.store(false, Ordering::SeqCst);
    }
    pub(crate) fn publish_verified_startup_observation(self: &Arc<Self>) {
        // Notify the actual current state only after final owner/Stop guards.
        let _ = self.state_tx.send(FlightStateMsg {
            state: self.local_flight_state_snapshot(),
        });
        crate::gse::progress::publish_verified_reset_after_guards(self);
        crate::flight_sim::sync_local_flight_state(self.local_flight_state_snapshot());
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
    }
    pub(crate) fn publish_operator_phase_observation(self: &Arc<Self>) {
        let current = self.local_flight_state_snapshot();
        let _ = self.state_tx.send(FlightStateMsg { state: current });
        crate::flight_sim::sync_local_flight_state(current);
        self.broadcast_fill_targets_snapshot();
        crate::sequences::refresh_action_policy_projection(self);
        self.broadcast_action_policy_snapshot();
    }
    /// Returns the current locally tracked flight state.
    pub fn local_flight_state_snapshot(&self) -> FlightState {
        *self.state.lock().unwrap()
    }
    /// Returns the number of async database writes still in progress.
    pub fn pending_db_write_count(&self) -> usize {
        self.pending_db_writes.load(Ordering::SeqCst)
    }
    /// Waits until all tracked async database writes have completed or the timeout expires.
    pub async fn wait_for_db_writes(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.pending_db_write_count() == 0 {
                return true;
            }

            let now = Instant::now();
            if now >= deadline {
                return false;
            }

            let remaining = deadline.saturating_duration_since(now);
            if tokio::time::timeout(remaining, self.db_write_notify.notified())
                .await
                .is_err()
            {
                return self.pending_db_write_count() == 0;
            }
        }
    }
}
