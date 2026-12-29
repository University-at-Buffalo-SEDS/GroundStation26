//! RX workers, refusal backoff, exhaustion accounting and the router worker.

use super::*;

pub(super) fn spawn_rx_priority_comms_worker_thread(
    router: Arc<Router>,
    state: Arc<AppState>,
    mut comms_handle: CommsWorkerHandle,
) -> std::io::Result<Vec<thread::JoinHandle<()>>> {
    state.ignition_observer.register_connection(
        comms_handle.side_id,
        comms_handle.comms.lock().unwrap().connection_generation(),
    );
    let worker_name = comms_handle.name;
    let side_id = comms_handle.side_id;
    let comms = comms_handle.comms;
    let worker = thread::Builder::new()
        .name(format!("{}_comms_worker", worker_name))
        .spawn(move || {
            let mut comms_shutdown_rx = state.shutdown_subscribe();
            let transport_observation = crate::ignition_pair::observer::SideWatcher::new(&state,side_id);
            let mut last_send_error_log_ms = 0;
            let mut suppressed_send_errors = 0;
            let mut last_recv_error_log_ms = 0;
            let mut suppressed_recv_errors = 0;
            let mut next_tx_allowed_at = std::time::Instant::now();

            let mut pending_tx = None;
            let mut peer_watch = PeerLinkWatch::default();
            loop {
                match comms_shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                let tap_state = state.clone();
                let mut packet_tap = |pkt: &Packet| {
                    let ingress_generation = crate::gse::automatic_generation(&tap_state);
                    tap_state.mark_board_seen(pkt.sender(), get_current_timestamp_ms());
                    tap_state.mark_packet_received(get_current_timestamp_ms());
                    // Overpressure protection reads every tank pressure as received.
                    crate::gse::overpressure::watch::receive(&tap_state, pkt);
                    let mut rb = tap_state.ring_buffer.lock().unwrap();
                    rb.push(crate::ring_buffer::ReceivedPacket::Telemetry { packet: pkt.clone(), ingress_generation });
                };

                let mut comms = comms.lock().expect("failed to get lock");
                let recv_result = comms.recv_packet(&router, &mut packet_tap);
                if let Err(error)=&recv_result {transport_observation.receive_error(error);}
                match recv_result {
                    Ok(()) => {
                        let now = std::time::Instant::now();
                        // Absent peer: no write attempts; queued frames wait in order.
                        if now >= next_tx_allowed_at
                            && peer_watch.allows_write(worker_name, &**comms, &transport_observation)
                            && let Some((priority, payload)) = pending_tx.take().or_else(|| comms_handle.tx_rx.try_recv().ok())
                        {
                            if discard_retired_write(comms_handle.tx_budget.as_deref(), comms_handle.transport_activity.as_deref(), priority, &payload) { continue; }
                            match send_owned_write(&mut **comms, comms_handle.tx_budget.as_deref(), priority, &payload) {
                                Ok(()) => {
                                    if let Some(budget) = &comms_handle.tx_budget { budget.complete(priority, &payload); }
                                    if let Some(activity) = &comms_handle.transport_activity { activity.complete_frame(&payload); }
                                    log_radio_command_event("radio TX sent", worker_name, &payload);
                                    if suppressed_send_errors > 0 {
                                        eprintln!(
                                            "{worker_name} comms worker send_data recovered after suppressing {suppressed_send_errors} repeated errors"
                                        );
                                        suppressed_send_errors = 0;
                                        last_send_error_log_ms = 0;
                                    }
                                    next_tx_allowed_at = std::time::Instant::now()
                                        + Duration::from_millis(COMMS_TX_GAP_MS);
                                }
                                Err(e) => {
                                    transport_observation.send_error(e.as_ref());
                                    pending_tx = Some((priority, payload));
                                    if !peer_watch.absorbs_send_error(worker_name, &**comms, e.as_ref()) {
                                        log_repeated_worker_error(
                                            &format!("{worker_name} comms worker send_data failed"),
                                            &e.to_string(),
                                            &mut last_send_error_log_ms,
                                            &mut suppressed_send_errors,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        if !handle_worker_recv_error(
                            &format!("{worker_name} comms worker recv_packet failed"),
                            &format!("{e:?}"),
                            &mut last_recv_error_log_ms,
                            &mut suppressed_recv_errors,
                        ) {
                            break;
                        }
                    }
                }
                drop(comms);
                thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
            }
        })?;

    Ok(vec![worker])
}
pub(super) fn log_repeated_worker_error(
    context: &str,
    detail: &str,
    last_log_ms: &mut u64,
    suppressed_count: &mut u64,
) {
    let now_ms = get_current_timestamp_ms();
    if *last_log_ms == 0 || now_ms.saturating_sub(*last_log_ms) >= COMMS_ERROR_LOG_INTERVAL_MS {
        if *suppressed_count > 0 {
            eprintln!("{context}: {detail} (suppressed {suppressed_count} repeated errors)");
        } else {
            eprintln!("{context}: {detail}");
        }
        *last_log_ms = now_ms;
        *suppressed_count = 0;
    } else {
        *suppressed_count += 1;
    }
}
pub(super) fn testing_should_disable_rx_loop(detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    [
        "no such file",
        "not found",
        "device not configured",
        "input/output error",
        "broken pipe",
        "disconnected",
        "timed out waiting",
    ]
    .iter()
    .any(|needle| detail.contains(needle))
}
pub(super) fn handle_worker_recv_error(
    context: &str,
    detail: &str,
    last_log_ms: &mut u64,
    suppressed_count: &mut u64,
) -> bool {
    if crate::runtime_mode::is_testing() {
        if testing_should_disable_rx_loop(detail) {
            gs_debug_println!("{context}: disabling RX loop in testing mode after {detail}");
            return false;
        }
        let _ = (context, detail, last_log_ms, suppressed_count);
        true
    } else {
        // A CRC-rejected radio frame is a receive-quality event, not a worker
        // fault: log one summary line per interval with the good-frame count.
        if detail.contains("crc32 mismatch") {
            if let Some(line) = crate::comms::link_quality::crc_summary(
                std::time::Duration::from_millis(COMMS_ERROR_LOG_INTERVAL_MS),
            ) {
                let worker = context.split_whitespace().next().unwrap_or(context);
                eprintln!("{worker} radio receive: {line}");
            }
            return true;
        }
        log_repeated_worker_error(context, detail, last_log_ms, suppressed_count);
        true
    }
}
/// Router TX passes while the radio writer is full. The SDK offers every
/// refused frame again on its next pass (one router millisecond later), so a
/// saturated radio turned each waiting frame into about a thousand refusals
/// per second: 2,400 per wall second in the full-network simulation, while
/// the queued frames could not move anyway. After a pass in which the radio
/// only refused, the next TX pass waits until the radio writer finishes a
/// frame (room may exist), the router's TX queue changes (new work, such as
/// an umbilical command), or RADIO_REFUSAL_BACKOFF_MS passes. RX processing
/// is never held back, and nothing changes while the radio accepts frames.
pub(in crate::telemetry_task) const RADIO_REFUSAL_BACKOFF_MS: u64 = 8;
/// Consecutive refusal-only passes double the wait, up to this.
pub(super) const RADIO_REFUSAL_BACKOFF_MAX_MS: u64 = 64;
#[derive(Default)]
pub(in crate::telemetry_task) struct RadioRefusalBackoff {
    /// (TX queue length, radio completions, deadline) when the radio last
    /// refused everything it was offered in a pass.
    pub(super) held: Option<(u32, u64, TxDeadline)>,
    /// Current wait after a refusal-only pass.
    pub(super) wait_ms: u64,
    /// A model's virtual clock in place of the station clock.
    #[cfg(test)]
    pub(super) model_clock: Option<Arc<std::sync::atomic::AtomicU64>>,
}
impl RadioRefusalBackoff {
    #[cfg(test)]
    pub(in crate::telemetry_task) fn with_model_clock(
        clock: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            held: None,
            wait_ms: 0,
            model_clock: Some(clock),
        }
    }
    pub(super) fn now(&self) -> TxDeadline {
        #[cfg(test)]
        if let Some(clock) = &self.model_clock {
            return TxDeadline {
                wall: std::time::Instant::now(),
                simulated_ms: Some(clock.load(Ordering::Acquire)),
            };
        }
        TxDeadline::now()
    }
    pub(super) fn queue_len(router: &Router) -> u32 {
        router.queue_counters()[2]
    }
    /// Whether a TX pass should run now.
    pub(in crate::telemetry_task) fn tx_due(
        &mut self,
        router: &Router,
        budget: Option<&TxQueueBudget>,
    ) -> bool {
        let (Some((queued, completions, until)), Some(budget)) = (self.held, budget) else {
            return true;
        };
        let due = until.ready_at(std::time::Instant::now(), self.now().simulated_ms)
            || budget.activity_counters().2 != completions
            || Self::queue_len(router) != queued;
        if due {
            self.held = None;
        }
        due
    }
    /// Run one TX pass, recording whether the radio only refused.
    pub(in crate::telemetry_task) fn run_tx(
        &mut self,
        router: &Router,
        budget: Option<&TxQueueBudget>,
        pass: impl FnOnce(),
    ) {
        let before = budget.map(TxQueueBudget::activity_counters);
        pass();
        if let (Some(budget), Some((refused, admitted, _))) = (budget, before) {
            let (refused_after, admitted_after, completions) = budget.activity_counters();
            if refused_after > refused && admitted_after == admitted {
                self.wait_ms = (self.wait_ms * 2)
                    .clamp(RADIO_REFUSAL_BACKOFF_MS, RADIO_REFUSAL_BACKOFF_MAX_MS);
                self.held = Some((
                    Self::queue_len(router),
                    completions,
                    self.now().after(Duration::from_millis(self.wait_ms)),
                ));
            } else if admitted_after != admitted {
                self.wait_ms = 0;
            }
        }
    }
}
/// The SDK reports "ordered end-to-end delivery exhausted retries" without
/// the stream. Retried deliveries are sampled up to once a second; when the
/// error comes, the sampled ones that are gone (type and pending owners) are
/// logged and counted per type for `/api/network_diagnostics`. A FLIGHT_STATE
/// stream that gave up also dropped any newer write queued behind it, which
/// is then sent again.
pub(super) struct OrderedExhaustion {
    pub(super) state: Mutex<ExhaustionState>,
}
/// Per router (keyed by address): when it was last sampled and the retrying
/// deliveries seen then; plus the per-type counts.
pub(super) type ExhaustionState = (
    std::collections::BTreeMap<
        usize,
        (
            std::time::Instant,
            Vec<(u64, sedsnet::config::DataType, Vec<u64>)>,
        ),
    >,
    std::collections::BTreeMap<String, u64>,
);
pub(super) static ORDERED_EXHAUSTION: OrderedExhaustion = OrderedExhaustion {
    state: Mutex::new((
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    )),
};
impl OrderedExhaustion {
    pub(super) fn refresh(&self, router: &Router) {
        let key = router as *const Router as usize;
        // Several samples per retry span, so a write is always seen retrying
        // before it can exhaust.
        let tuning = sedsnet::config::runtime_tuning_config();
        let span =
            u64::from(tuning.reliable_retransmit_ms) * u64::from(tuning.reliable_max_retries + 1);
        let every = Duration::from_millis((span / 4).clamp(50, 1_000));
        let mut state = self.state.lock().unwrap();
        if state
            .0
            .get(&key)
            .is_some_and(|(at, _)| at.elapsed() < every)
        {
            return;
        }
        // Routers that stopped sampling (dropped ones) are forgotten.
        state
            .0
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        let rows = router
            .export_reliable_pending_stats()
            .into_iter()
            .filter(|row| row.retries > 0)
            .map(|row| (row.packet_id, row.data_type, row.pending_destinations))
            .collect();
        state.0.insert(key, (std::time::Instant::now(), rows));
    }
    pub(super) fn note_exhausted(&self, router: &Router) {
        let key = router as *const Router as usize;
        let pending: std::collections::BTreeSet<u64> = router
            .export_reliable_pending_stats()
            .iter()
            .map(|row| row.packet_id)
            .collect();
        let flight_state = crate::telemetry_schema::data_type("FLIGHT_STATE");
        let flight_command = crate::telemetry_schema::data_type("FLIGHT_COMMAND");
        let command_heads: Vec<u64>;
        let flight_state_gone: Vec<(u64, Vec<u64>)>;
        let heads = {
            let mut guard = self.state.lock().unwrap();
            let (sampled, counts) = &mut *guard;
            let gone: Vec<_> = sampled.get_mut(&key).map_or_else(Vec::new, |(_, rows)| {
                let gone = rows
                    .iter()
                    .filter(|(id, _, _)| !pending.contains(id))
                    .cloned()
                    .collect();
                rows.retain(|(id, _, _)| pending.contains(id));
                gone
            });
            for (id, ty, owners) in &gone {
                log::warn!(
                    "ordered end-to-end delivery exhausted: type={ty:?} packet={id} pending_owners={owners:?}"
                );
                *counts.entry(format!("{ty:?}")).or_default() += 1;
            }
            if gone.is_empty() {
                *counts.entry("unsampled".into()).or_default() += 1;
            }
            command_heads = gone
                .iter()
                .filter(|(_, ty, _)| *ty == flight_command)
                .map(|(id, _, _)| *id)
                .collect();
            // Prompt Abort readback queries queued behind a retired
            // BOARD_RECOVERY_REQUEST were dropped with it: ask again at once.
            let recovery_request = crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST");
            if gone.is_empty() || gone.iter().any(|(_, ty, _)| *ty == recovery_request) {
                crate::board_recovery::abort_confirm::note_query_stream_retired();
            }
            // A drive SET queued behind a retired AB_FILL_DRIVE_SETTINGS head
            // was dropped with it: the tracked change checks and re-sends.
            let drive_settings = crate::telemetry_schema::data_type("AB_FILL_DRIVE_SETTINGS");
            if gone.is_empty() || gone.iter().any(|(_, ty, _)| *ty == drive_settings) {
                crate::actuator_plumbing::note_drive_stream_retired(router);
            }
            flight_state_gone = gone
                .iter()
                .filter(|(_, ty, _)| *ty == flight_state)
                .map(|(id, _, owners)| (*id, owners.clone()))
                .collect();
            gone.iter()
                .filter(|(_, ty, _)| *ty == flight_state)
                .map(|(id, _, _)| *id)
                .collect::<Vec<_>>()
        };
        // An owed AV-bay board that never acknowledged the station's own
        // Aborted FLIGHT_STATE: the Abort re-send sends it again.
        crate::manual_abort_resend::note_flight_state_exhausted(router, &flight_state_gone);
        // An operator flight command queued behind a retired one was dropped
        // with it; the telemetry task decides whether to send it again.
        crate::operator_command_resend::note_retired(router, &command_heads);
        match crate::network_variables::resend_dropped_flight_state(router, &heads) {
            Ok(true) => log::warn!(
                "FLIGHT_STATE: the latest value was dropped behind an exhausted write; sent it again"
            ),
            Ok(false) => {}
            Err(err) => {
                log::warn!("FLIGHT_STATE: could not resend the dropped latest value: {err}")
            }
        }
    }
    pub(super) fn counts(&self) -> serde_json::Value {
        serde_json::json!(self.state.lock().unwrap().1)
    }
}
/// Unordered reliable deliveries the SDK gave up after their last retry, by
/// type. It drops such a delivery alone and returns no error, so without
/// this nothing showed it (an Ordered one surfaces as the TX pass's error).
pub(super) static UNORDERED_EXHAUSTED: Mutex<std::collections::BTreeMap<String, u64>> =
    Mutex::new(std::collections::BTreeMap::new());
/// Actuator commands SEDSnet gave up so far (Unordered and Ordered, with the
/// Ordered ones it could not attribute to a type). Only grows; the fill mass
/// limit compares it before and after its close (`gse::mass_lock`).
pub(crate) fn actuator_commands_gave_up() -> u64 {
    let key = format!(
        "{:?}",
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND")
    );
    let unordered = UNORDERED_EXHAUSTED
        .lock()
        .unwrap()
        .get(&key)
        .copied()
        .unwrap_or(0);
    let ordered = {
        let state = ORDERED_EXHAUSTION.state.lock().unwrap();
        state.1.get(&key).copied().unwrap_or(0) + state.1.get("unsampled").copied().unwrap_or(0)
    };
    unordered + ordered
}
pub(super) fn unordered_exhausted_counts() -> serde_json::Value {
    serde_json::json!(*UNORDERED_EXHAUSTED.lock().unwrap())
}
/// Log and count the Unordered deliveries `router` gave up since the last
/// call. Ordered ones are logged and counted by ORDERED_EXHAUSTION.
pub(in crate::telemetry_task) fn note_unordered_exhausted(router: &Router) {
    for exhausted in router.take_exhausted_reliable() {
        if exhausted.ordered {
            continue;
        }
        let ty = exhausted
            .data_type
            .map_or_else(|| "unknown".to_owned(), |ty| format!("{ty:?}"));
        log::warn!(
            "unordered {} delivery exhausted: type={ty} packet={}",
            if exhausted.end_to_end {
                "end-to-end"
            } else {
                "hop"
            },
            exhausted.packet_id
        );
        *UNORDERED_EXHAUSTED.lock().unwrap().entry(ty).or_default() += 1;
    }
    note_silent_owner_retirements(router);
}
/// The SDK's silent-owner counts as last logged: owners retired after
/// missing every retry of a frame (Ordered, Unordered) and frames completed
/// only after such a retirement (Ordered, Unordered).
pub(super) static SILENT_OWNERS: Mutex<(Option<std::time::Instant>, [u64; 4])> =
    Mutex::new((None, [0; 4]));
pub(super) fn silent_owner_counts() -> serde_json::Value {
    let counts = SILENT_OWNERS.lock().unwrap().1;
    serde_json::json!({
        "retired_ordered": counts[0], "retired_unordered": counts[1],
        "completed_ordered": counts[2], "completed_unordered": counts[3],
    })
}
/// Logs, next to the exhaustion lines, when the SDK retired a silent owner (a
/// station that stopped answering): at most one stats read per second.
pub(super) fn note_silent_owner_retirements(router: &Router) {
    let mut last = SILENT_OWNERS.lock().unwrap();
    if last
        .0
        .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    {
        return;
    }
    last.0 = Some(std::time::Instant::now());
    let e = router.export_runtime_stats().reliable.exhausted;
    let now = [
        e.silent_owner_retired_ordered,
        e.silent_owner_retired_unordered,
        e.silent_owner_completed_ordered,
        e.silent_owner_completed_unordered,
    ];
    if now != last.1 {
        log::warn!(
            "silent end-to-end owner retired: owners retired ordered={} unordered={}; frames completed after retirement ordered={} unordered={}",
            now[0],
            now[1],
            now[2],
            now[3]
        );
        last.1 = now;
    }
}
/// The router worker's queue service: TX (unless the radio backoff holds
/// it), then RX, which is never held back. A TX error (one frame's delivery
/// expiring or exhausting its retries) ends only this TX pass; RX still
/// runs, since skipping it would also hold back the ACKs that let every
/// other side's ordered streams advance.
pub(in crate::telemetry_task) fn process_router_queues_with_backoff(
    router: &Router,
    budget: Option<&TxQueueBudget>,
    backoff: &mut RadioRefusalBackoff,
) {
    // The radio slot grid follows this router's network time.
    crate::comms::slot_grid::note_network_time(router);
    crate::comms::slot_grid::note_link_estimate(
        router,
        crate::comms::slot_grid::local_ms(std::time::Instant::now(), crate::simulation_clock_ms()),
    );
    if backoff.tx_due(router, budget) {
        backoff.run_tx(router, budget, || {
            ORDERED_EXHAUSTION.refresh(router);
            crate::comms::retire_abort_gap_copies(router);
            if let Err(err) = router.process_tx_queue_with_timeout(super::super::ROUTER_TX_BUDGET_MS) {
                if matches!(&err, sedsnet::TelemetryError::HandlerError(m) if m.contains("exhausted retries")) {
                    ORDERED_EXHAUSTION.note_exhausted(router);
                }
                log_telemetry_error("router tx queue processing failed", err);
            }
            note_unordered_exhausted(router);
        });
    }
    if super::super::ROUTER_RX_BUDGET_MS > 0
        && let Err(err) = router.process_rx_queue_with_timeout(super::super::ROUTER_RX_BUDGET_MS)
    {
        super::super::log_router_rx_error(err);
    }
}
/// The router worker's queue service, for tests outside this module.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RouterServiceForTest(pub(super) RadioRefusalBackoff);
#[cfg(test)]
impl RouterServiceForTest {
    pub(crate) fn pump(&mut self, router: &Router) {
        process_router_queues_with_backoff(router, None, &mut self.0);
    }
}
pub(in crate::telemetry_task) fn spawn_router_worker_thread(
    router: Arc<Router>,
    state: Arc<AppState>,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("router_worker".to_string())
        .spawn(move || {
            let mut shutdown_rx = state.shutdown_subscribe();
            let mut last_clock_refresh = std::time::Instant::now();
            let mut radio_backoff = RadioRefusalBackoff::default();
            loop {
                match shutdown_rx.try_recv() {
                    Ok(_)
                    | Err(broadcast::error::TryRecvError::Closed)
                    | Err(broadcast::error::TryRecvError::Lagged(_)) => break,
                    Err(broadcast::error::TryRecvError::Empty) => {}
                }

                let mut did_work = false;
                if std::env::var("GS_SIM_DISABLE_PERIODIC_DISCOVERY")
                    .ok()
                    .as_deref()
                    != Some("1")
                {
                    match router.poll_discovery() {
                        Ok(queued) => {
                            did_work |= queued;
                        }
                        Err(e) => {
                            log_telemetry_error("router discovery polling failed", e);
                        }
                    }
                }
                if timesync_enabled() {
                    if last_clock_refresh.elapsed() >= Duration::from_secs(1) {
                        // The station's host clock (the simulator clock under
                        // simulation), not the UI wall clock.
                        crate::system_clock::refresh_network_source_now(&router);
                        last_clock_refresh = std::time::Instant::now();
                    }
                    if let Ok(queued) = router.poll_timesync() {
                        did_work |= queued;
                    }
                }
                process_router_queues_with_backoff(
                    &router,
                    RADIO_TX_BUDGET.get().map(Arc::as_ref),
                    &mut radio_backoff,
                );
                state.mark_discovered_relays_seen();
                if !did_work {
                    thread::sleep(Duration::from_millis(COMMS_IDLE_SLEEP_MS));
                } else {
                    thread::yield_now();
                }
            }
        })
}
