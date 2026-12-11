// Native contact preludes, policy-owner refresh and wire waits (R12-R17).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreludeGoal {
    ReceivedAndIntentionalRefusal,
    ReturnedAndActualGbReceipt,
    ActualPreparedHook,
}
impl PreludeGoal {
    fn label(self) -> &'static str {
        match self {
            Self::ReceivedAndIntentionalRefusal => "actual_GB_receipt_and_intentional_peer_refusal",
            Self::ReturnedAndActualGbReceipt => "automatic_return_and_actual_GB_receipt",
            Self::ActualPreparedHook => "actual_prepared_commit_Notify",
        }
    }
}
// Caller-owned finite stimulus only: each packet retains its newly sampled
// original UTC/ID. No captured publisher or unadmitted old packet is retried.
async fn native_contact_window(
    f: &Fixture,
    p: &Probe,
    goal: PreludeGoal,
    deadline: Option<tokio::time::Instant>,
    inputs: &mut Vec<(String, u64, u64)>,
    stopped: &mut bool,
) {
    for board in FILL {
        if f.state().local_flight_state_snapshot() != crate::types::FlightState::Startup
            || goal == PreludeGoal::ActualPreparedHook && !p.block_commit.load(Ordering::Acquire)
        {
            // The original flag is consumed AT the actual prepared hook, before
            // its Notify. Stop minting now, but NEVER credit this flag as Notify.
            *stopped = true;
            break;
        }
        if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            break;
        }
        let peer = &f.native_peers.iter().find(|(b, _)| *b == board).unwrap().1;
        assert_eq!(peer.sender().as_ref(), board.sender_id());
        let utc = f
            .state()
            .topology_router
            .get()
            .unwrap()
            .network_time_ms()
            .unwrap();
        let packet = Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            board.sender_id(),
            utc,
            Arc::<[u8]>::from([]),
        )
        .unwrap();
        assert!(inputs.len() < 48);
        assert!(
            !inputs.iter().any(|(_, id, _)| *id == packet.packet_id()),
            "fresh modeled contact must have a distinct original identity"
        );
        inputs.push((
            board.sender_id().into(),
            packet.packet_id(),
            packet.timestamp(),
        ));
        peer.tx_queue(packet).unwrap();
    }
}
async fn native_contact_prelude(
    f: &Fixture,
    p: &Probe,
    goal: PreludeGoal,
) -> Result<(), tokio::time::error::Elapsed> {
    native_contact_prelude_gated(f, p, goal, None).await
}
/// As `native_contact_prelude`, but a later window is sent only once `gate`
/// is set. A caller that must act between the first window and the next one
/// fences that order explicitly instead of racing the 250 ms window timer,
/// which a loaded host can overrun.
async fn native_contact_prelude_gated(
    f: &Fixture,
    p: &Probe,
    goal: PreludeGoal,
    gate: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), tokio::time::error::Elapsed> {
    let state = f.state();
    let required: Vec<_> = Board::ALL
        .iter()
        .copied()
        .filter(|board| state.board_required_for_progression(*board))
        .collect();
    assert!(required.contains(&Board::GatewayBoard));
    assert!(required.iter().all(|board| FILL.contains(board)));
    if goal == PreludeGoal::ActualPreparedHook {
        assert!(
            p.block_commit.load(Ordering::Acquire),
            "prepared goal requires the original armed hook"
        );
    }
    let mut inputs = Vec::with_capacity(48);
    let mut stopped = false;
    // Same original initial window, BEFORE each original three-second wait.
    native_contact_window(f, p, goal, None, &mut inputs, &mut stopped).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut windows = 1usize;
    let mut next_send = tokio::time::Instant::now() + Duration::from_millis(250);
    let entered = p.commit_entered.notified();
    tokio::pin!(entered);
    let mut actual_prepared_notify = false;
    let result = tokio::time::timeout_at(deadline, async {
        loop {
            if state.local_flight_state_snapshot() != crate::types::FlightState::Startup
                || goal == PreludeGoal::ActualPreparedHook
                    && !p.block_commit.load(Ordering::Acquire)
            {
                stopped = true;
            }
            let ready = match goal {
                PreludeGoal::ReceivedAndIntentionalRefusal => {
                    !p.received.lock().unwrap().is_empty()
                        && p.refusal_errors.load(Ordering::Acquire) > 0
                }
                PreludeGoal::ReturnedAndActualGbReceipt => {
                    p.automatic_completed.load(Ordering::Acquire)
                        && !p.received.lock().unwrap().is_empty()
                }
                PreludeGoal::ActualPreparedHook => false,
            };
            if ready {
                break;
            }
            if !stopped
                && windows < 12
                && tokio::time::Instant::now() >= next_send
                && gate.is_none_or(|gate| gate.load(Ordering::Acquire))
            {
                windows += 1;
                native_contact_window(f, p, goal, Some(deadline), &mut inputs, &mut stopped).await;
                // Schedule from NOW, never catch up an old due time in a burst.
                next_send = tokio::time::Instant::now() + Duration::from_millis(250);
            }
            tokio::select! {
                biased;
                _=&mut entered,if goal==PreludeGoal::ActualPreparedHook=>{
                    actual_prepared_notify=true;
                    stopped=true;
                    break;
                }
                _=tokio::time::sleep(Duration::from_millis(20))=>{}
            }
        }
    })
    .await;
    if result.is_ok() && goal == PreludeGoal::ActualPreparedHook {
        assert!(
            actual_prepared_notify,
            "only the original actual Notify proves prepared entry"
        );
        assert!(!p.block_commit.load(Ordering::Acquire));
        // R9/R10/R11 use a fresh Probe and serial actual packet worker. This
        // exact publisher is STILL held in the original synchronous pause;
        // callers release it only AFTER this function returns. Earlier safe
        // preparation refusals may have returned, so their boolean completion
        // cannot certify this paused original's subsequent Stop/refusal.
        // Reset ONLY the observer flag, never counters/owners/IDs/epochs/Store.
        p.automatic_completed.store(false, Ordering::Release);
    }
    eprintln!(
        "NATIVE_FINITE_CONTACT_PRELUDE goal={} windows={windows} fresh_inputs={} producer_stopped={stopped} actual_prepared_notify={actual_prepared_notify} already_queued_residuals=NOT_DRAINED inputs={inputs:?}",
        goal.label(),
        inputs.len()
    );
    assert!(windows <= 12 && inputs.len() <= 48);
    if result.is_err() {
        r12_failure_snapshot(goal.label(), f, p);
    }
    result
}
async fn r12_healthy_contacts(f: &Fixture, p: &Probe) {
    native_contact_prelude(f, p, PreludeGoal::ReturnedAndActualGbReceipt)
        .await
        .expect("original three-second automatic/GB prerequisite failed");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r12_healthy_actual_sdk_idle_is_live_only_one_original() {
    crate::mode_suite!(TestFire);
    if separate("r12_healthy_actual_sdk_idle_is_live_only_one_original") {
        return;
    }
    let (f, p) = native(None, false).await;
    let before = crate::network_variables::automatic_idle_test_snapshot();
    r12_healthy_contacts(&f, &p).await;
    r12_until("original_FSTATE_owner_retirement", &f, &p, || {
        pending(&f).is_empty()
    })
    .await;
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    assert_eq!(crate::network_variables::flight_state(), 0);
    assert!(crate::network_variables::automatic_idle_test_snapshot().durable_unchanged(&before));
    let cache = cached_fstate(&f).unwrap();
    assert_eq!(cache.payload(), &[1]);
    let rows = p.received.lock().unwrap();
    assert!(rows.iter().all(|row| row.id == cache.packet_id()
        && row.utc == cache.timestamp()
        && row.value == Some(1)));
    assert!(cache.timestamp() > 0);
    assert_eq!(p.observations_dropped.load(Ordering::Acquire), 0);
    assert_eq!(
        crate::recovery_pending_probe::final_outcome_observer_losses(),
        0
    );
    assert_eq!(
        p.final_commit_counts()[0],
        1,
        "exactly one accepted original final commit"
    );
    assert!(!f.pump.is_finished() && !f.receiver.is_finished());
}
// A real policy owner controls the actual final try-lock. The bounded thread
// auto-releases only for cleanup; a release before refusal invalidates proof.
struct R12PolicyOwner {
    release: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    released: Arc<std::sync::atomic::AtomicBool>,
}
impl R12PolicyOwner {
    fn start(state: Arc<AppState>) -> Self {
        let (release, rx) = std::sync::mpsc::channel();
        let (held, ready) = std::sync::mpsc::channel();
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = released.clone();
        let thread = std::thread::spawn(move || {
            let guard = state.sequence_policy_state.lock().unwrap();
            held.send(()).unwrap();
            let _ = rx.recv_timeout(Duration::from_secs(3));
            drop(guard);
            observed.store(true, Ordering::Release);
        });
        let mut owner = Self {
            release: Some(release),
            thread: Some(thread),
            released,
        };
        if let Err(error) = ready.recv_timeout(Duration::from_secs(2)) {
            owner.finish();
            panic!("real R12 policy owner missing: {error}");
        }
        owner
    }
    fn finish(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(thread) = self.thread.take() {
            let end = Instant::now() + Duration::from_secs(1);
            while !thread.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                thread.is_finished(),
                "R12 policy owner did not terminate in cleanup-only 1s"
            );
            thread.join().unwrap();
        }
    }
}
impl Drop for R12PolicyOwner {
    fn drop(&mut self) {
        self.finish();
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r12b_actual_policy_busy_refuses_one_prepared_original_without_effects() {
    crate::mode_suite!(TestFire);
    if separate("r12b_actual_policy_busy_refuses_one_prepared_original_without_effects") {
        return;
    }
    let (f, p) = native(None, false).await;
    let state = f.state();
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    let receipts = f.managed_state_receipts.lock().unwrap().len();
    let original_epochs = (
        crate::gse::automatic_generation(&state),
        state.manual_abort_intent.epoch(),
        state.deferred_abort.manual_epoch(),
    );
    p.block_commit.store(true, Ordering::Release);
    hold_last_required(&f, &p).await;
    p.auto_release.notify_one();
    // Consume the existing real prepared-commit pause, not a synthetic Busy flag.
    tokio::time::timeout(Duration::from_secs(3), p.commit_entered.notified())
        .await
        .expect("actual original must reach prepared commit before policy contention");
    let mut owner = R12PolicyOwner::start(state.clone());
    p.release();
    r12_until("real_policy_Busy_original_return", &f, &p, || {
        p.automatic_completed.load(Ordering::Acquire)
    })
    .await;
    assert!(
        !owner.released.load(Ordering::Acquire),
        "refusal must precede owner release/cleanup"
    );
    assert_eq!(
        crate::recovery_pending_probe::final_outcome_observer_losses(),
        0
    );
    assert_eq!(
        p.final_commit_counts(),
        [0, 1, 0, 0, 0, 0],
        "actual final Error::Busy exactly once"
    );
    assert_eq!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(pending(&f).is_empty());
    assert!(p.received.lock().unwrap().is_empty());
    assert_eq!(f.managed_state_receipts.lock().unwrap().len(), receipts);
    assert_eq!(
        (
            crate::gse::automatic_generation(&state),
            state.manual_abort_intent.epoch(),
            state.deferred_abort.manual_epoch()
        ),
        original_epochs
    );
    assert_eq!(p.observations_dropped.load(Ordering::Acquire), 0);
    owner.finish();
    assert_eq!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(p.final_commit_counts(), [0, 1, 0, 0, 0, 0]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r13_policy_refresh_cannot_promote_cached_contacts_while_stop_is_retained() {
    crate::mode_suite!(TestFire);
    if separate("r13_policy_refresh_cannot_promote_cached_contacts_while_stop_is_retained") {
        return;
    }
    let (f, p) = native(None, true).await;
    let release = Release(p.clone());
    hold_last_required(&f, &p).await;
    assert!(f.state().all_required_boards_seen());
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    let stop = f.state().manual_abort_intent.request();
    crate::sequences::refresh_action_policy_now(&f.state());
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    p.release();
    drop(release);
    until(Duration::from_secs(3), || {
        p.automatic_completed.load(Ordering::Acquire)
    })
    .await;
    assert_eq!(f.state().manual_abort_intent.pending_epoch(), Some(stop));
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(p.received.lock().unwrap().is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r14_policy_refresh_is_observational_without_eligible_fresh_receipt() {
    crate::mode_suite!(TestFire);
    if separate("r14_policy_refresh_is_observational_without_eligible_fresh_receipt") {
        return;
    }
    let (f, _p) = native(None, true).await;
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    // Actual authenticated QUERY replies establish cached contacts in this
    // native fixture; no HEARTBEAT is submitted to the dequeue owner.
    let _unconfirmed = prepare_selected_reset(&f).await;
    assert!(f.state().all_required_boards_seen());
    crate::sequences::refresh_action_policy_now(&f.state());
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(cached_fstate(&f), cache);
    let generation = crate::gse::automatic_generation(&f.state());
    crate::gse::reset_generation::close_operator_admission(&f.state(), generation, 77).unwrap();
    crate::sequences::refresh_action_policy_now(&f.state());
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(pending(&f).is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r15_actual_200ms_sequence_loop_cannot_publish_readiness_from_cached_contacts() {
    crate::mode_suite!(TestFire);
    if separate("r15_actual_200ms_sequence_loop_cannot_publish_readiness_from_cached_contacts") {
        return;
    }
    let (f, p) = native(None, true).await;
    let _unconfirmed = prepare_selected_reset(&f).await;
    assert!(f.state().all_required_boards_seen());
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let cache = cached_fstate(&f);
    let (shutdown, receiver) = tokio::sync::broadcast::channel(2);
    let worker = crate::sequences::start_sequence_task(f.state(), receiver);
    until(Duration::from_secs(2), || {
        p.sequence_ticks.load(Ordering::Acquire) >= 3
    })
    .await;
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    let stop = f.state().manual_abort_intent.request();
    let after_stop = p.sequence_ticks.load(Ordering::Acquire);
    until(Duration::from_secs(2), || {
        p.sequence_ticks.load(Ordering::Acquire) >= after_stop + 3
    })
    .await;
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    let generation = crate::gse::automatic_generation(&f.state());
    crate::gse::reset_generation::close_operator_admission(&f.state(), generation, 77).unwrap();
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(!worker.is_finished());
    assert_eq!(f.state().manual_abort_intent.pending_epoch(), Some(stop));
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    assert_eq!(
        crate::network_variables::automatic_idle_test_snapshot(),
        before
    );
    assert_eq!(cached_fstate(&f), cache);
    assert!(p.received.lock().unwrap().is_empty());
    assert!(pending(&f).is_empty());
    shutdown.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}
fn decoded_wire(
    p: &Probe,
    stage: &str,
    ty: sedsnet::config::DataType,
) -> Vec<(crate::recovery_pending_probe::WireObservation, Packet)> {
    let rows = p.wire.lock().unwrap().clone();
    rows.into_iter()
        .filter_map(|row| {
            if row.stage != stage || row.board != Board::GatewayBoard {
                return None;
            }
            // These are actual native fixture SDK frames, not a radio/modem decoder.
            let envelope = sedsnet::wire_format::peek_envelope(&row.bytes).ok()?;
            if envelope.ty != ty {
                return None;
            }
            let packet = sedsnet::wire_format::unpack_packet(&row.bytes)
                .expect("matched native SDK wire frame must decode");
            Some((row, packet))
        })
        .collect()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r16_single_public_get_wire_waits_for_gs_then_returns_original_observation() {
    crate::mode_suite!(TestFire);
    if separate("r16_single_public_get_wire_waits_for_gs_then_returns_original_observation") {
        return;
    }
    let (f, p) = native(None, false).await;
    r12_healthy_contacts(&f, &p).await;
    until(Duration::from_secs(3), || pending(&f).is_empty()).await;
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let request_ty = sedsnet::config::DataType::ManagedVariableRequest;
    let original = cached_fstate(&f).expect("actual healthy original cached observation");
    assert_eq!(original.payload(), &[1]);
    assert!(original.timestamp() > 0);
    assert!(
        !p.refresh.load(Ordering::Acquire),
        "single public request, no periodic API attempts"
    );
    let peer = &f
        .native_peers
        .iter()
        .find(|(board, _)| *board == Board::GatewayBoard)
        .unwrap()
        .1;
    assert_eq!(peer.sender().as_ref(), "GB");
    let release = Release(p.clone());
    p.hold_get.store(true, Ordering::Release);
    p.trace_wire.store(true, Ordering::Release);
    // The official SDK builds the request and chooses its own ID/raw clock stamp.
    peer.request_managed_variable(ty).unwrap();
    until(Duration::from_secs(2), || {
        p.held_get_id.lock().unwrap().is_some()
    })
    .await;
    let held = p
        .held_get_id
        .lock()
        .unwrap()
        .expect("actual held GET identity");
    let emitted = decoded_wire(&p, "peer_emit", request_ty);
    assert_eq!(emitted.len(), 1, "exactly one real GET reached the wire");
    let (request_wire, request) = &emitted[0];
    assert_eq!(request.packet_id(), held);
    assert_eq!(
        sedsnet::discovery::decode_managed_variable_request(request).unwrap(),
        ty
    );
    let request_source = sedsnet::wire_format::peek_envelope(&request_wire.bytes)
        .unwrap()
        .source_address;
    let state = f.state();
    let host = state.topology_router.get().unwrap();
    assert_eq!(
        host.resolve_address(request_source)
            .expect("actual discovered request identity")
            .hostname
            .as_ref(),
        "GB"
    );
    assert!(
        decoded_wire(&p, "host_ingress_accepted", request_ty).is_empty(),
        "withheld original never entered GS SDK"
    );
    assert!(
        decoded_wire(&p, "host_emit", ty).is_empty(),
        "no response before the original GET reaches GS"
    );
    assert!(
        pending(&f).is_empty(),
        "no retained state retry can explain the response"
    );
    p.hold_get.store(false, Ordering::Release);
    until(Duration::from_secs(3), || {
        decoded_wire(&p, "host_ingress_accepted", request_ty)
            .iter()
            .any(|(_, packet)| packet.packet_id() == held)
            && decoded_wire(&p, "host_emit", ty)
                .iter()
                .any(|(_, packet)| packet.packet_id() == original.packet_id())
            && decoded_wire(&p, "peer_ingress_accepted", ty)
                .iter()
                .any(|(_, packet)| packet.packet_id() == original.packet_id())
    })
    .await;
    let accepted = decoded_wire(&p, "host_ingress_accepted", request_ty);
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].1.packet_id(), held);
    assert_eq!(
        accepted[0].1.timestamp(),
        request.timestamp(),
        "raw request-clock stamp unchanged"
    );
    assert_eq!(
        accepted[0].0.bytes, request_wire.bytes,
        "same captured original frame released, no rebuilding"
    );
    let responses = decoded_wire(&p, "host_emit", ty);
    assert_eq!(
        responses.len(),
        1,
        "one processed GET returns one original observation"
    );
    let (response_wire, response) = &responses[0];
    assert!(response_wire.sequence > request_wire.sequence);
    assert_eq!(response.packet_id(), original.packet_id());
    assert_eq!(
        response.timestamp(),
        original.timestamp(),
        "original value/source UTC, not request raw clock"
    );
    assert_eq!(response.payload(), original.payload());
    let response_source = sedsnet::wire_format::peek_envelope(&response_wire.bytes)
        .unwrap()
        .source_address;
    assert_eq!(
        peer.resolve_address(response_source)
            .expect("actual discovered writer identity")
            .hostname
            .as_ref(),
        "GS"
    );
    let received = decoded_wire(&p, "peer_ingress_accepted", ty);
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].1.packet_id(), original.packet_id());
    assert_eq!(received[0].1.timestamp(), original.timestamp());
    assert!(received[0].0.sequence > response_wire.sequence);
    assert_eq!(p.wire_dropped.load(Ordering::Acquire), 0);
    assert_eq!(p.observations_dropped.load(Ordering::Acquire), 0);
    assert_eq!(p.entries_dropped.load(Ordering::Acquire), 0);
    assert!(!f.pump.is_finished() && !f.receiver.is_finished());
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    assert!(pending(&f).is_empty());
    eprintln!(
        "R16_ACTUAL_GET requestID={held:#x} rawRequestClock={} originalValueID={:#x} originalValueUTC={}; GS SDK processing/response only, no echoed request-ID or physical effect proof",
        request.timestamp(),
        original.packet_id(),
        original.timestamp()
    );
    drop(release);
}
// A new coverage case, scoped to the exact non-HITL contract: DAQ is required
// and is last in the original FILL window. Thus the first actual Busy return
// proves all four initial contacts have been processed, leaving no optional
// first-window event that could publish after owner release. Existing HITL
// cases/bodies are untouched; their optional-DAQ contract is not claimed here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r17_real_policy_busy_then_later_fresh_window_accepts_one_original() {
    crate::mode_suite!(TestFire);
    if separate("r17_real_policy_busy_then_later_fresh_window_accepts_one_original") {
        return;
    }
    let (f, p) = native(None, false).await;
    let state = f.state();
    assert!(
        state.board_required_for_progression(Board::DaqBoard),
        "exact last-required initial-window premise"
    );
    let before = crate::network_variables::automatic_idle_test_snapshot();
    let epochs = (
        crate::gse::automatic_generation(&state),
        state.manual_abort_intent.epoch(),
        state.deferred_abort.manual_epoch(),
    );
    p.capture_entries.store(true, Ordering::Release);
    let mut owner = R12PolicyOwner::start(state.clone());
    let began = Instant::now();
    // Poll ONE original shared positive future. Its original 3s timeout is
    // created once, never refreshed by this external observational controller.
    // The next window waits for the owner release below, so the first Busy
    // is observed with exactly the four initial contacts processed.
    let next_window = std::sync::atomic::AtomicBool::new(false);
    let healthy = native_contact_prelude_gated(
        &f,
        &p,
        PreludeGoal::ReturnedAndActualGbReceipt,
        Some(&next_window),
    );
    tokio::pin!(healthy);
    let mut busy_proof = None;
    let mut released_at = None;
    let result = loop {
        tokio::select! {
            biased;
            result=&mut healthy=>break result,
            _=tokio::time::sleep(Duration::from_millis(1))=>{
                if released_at.is_none() {
                    let outcomes=p.final_commit_counts();
                    let completed=p.automatic_completed.load(Ordering::Acquire);
                    if outcomes[1]>0 && completed {
                        // DAQ-last + its real Busy return fences the entire
                        // initial four-contact processing before owner release.
                        assert_eq!(outcomes,[0,1,0,0,0,0]);
                        assert!(!owner.released.load(Ordering::Acquire));
                        let entries=p.entries.lock().unwrap();
                        let unique=entries.iter().map(|r|r.0).collect::<std::collections::HashSet<_>>();
                        assert_eq!(entries.len(),4);
                        assert_eq!(unique.len(),4);
                        drop(entries);
                        assert_eq!(state.local_flight_state_snapshot(),crate::types::FlightState::Startup);
                        assert!(p.received.lock().unwrap().is_empty(),"no real accepted Idle receipt may be invented from an early returned flag");
                        busy_proof=Some(json!({"counts":outcomes,"automatic_completed":completed,
                            "initial_processed_unique_ids":unique,"elapsed_us":began.elapsed().as_micros()}));
                        owner.finish();
                        let released=began.elapsed();
                        assert!(owner.released.load(Ordering::Acquire));
                        // Only now may the next fresh window be sent: the real
                        // owner is released before any later contact arrives.
                        next_window.store(true,Ordering::Release);
                        released_at=Some(released);
                    } else {
                        // No later window is sent before the release, so the
                        // premise holds however slowly the host runs; only the
                        // original 3s shared positive bounds the wait.
                        assert!(began.elapsed()<Duration::from_secs(3),
                            "first real Busy/processed-window premise was not observed within the original 3s window");
                    }
                }
            }
        }
    };
    let accepted_elapsed = began.elapsed();
    result.expect("same original 3s shared positive must recover using fresh contacts");
    assert!(
        busy_proof.is_some() && released_at.is_some(),
        "an old returned flag/other receipt cannot prematurely complete the healthy goal"
    );
    assert!(accepted_elapsed < Duration::from_secs(3));
    r12_until(
        "later_window_original_FSTATE_owner_retirement",
        &f,
        &p,
        || pending(&f).is_empty(),
    )
    .await;
    assert_eq!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    assert_eq!(crate::network_variables::flight_state(), 0);
    assert!(crate::network_variables::automatic_idle_test_snapshot().durable_unchanged(&before));
    assert_eq!(
        (
            crate::gse::automatic_generation(&state),
            state.manual_abort_intent.epoch(),
            state.deferred_abort.manual_epoch()
        ),
        epochs
    );
    let counts = p.final_commit_counts();
    assert_eq!(
        [counts[0], counts[1], counts[2], counts[3], counts[4]],
        [1, 1, 0, 0, 0],
        "one actual Busy followed by exactly one accepted original: {counts:?}"
    );
    // A later fresh contact may meet the SDK core or schema momentarily held
    // elsewhere; that nonwaiting attempt changes nothing and the next fresh
    // contact qualifies. Any other SDK refusal still fails.
    assert_eq!(
        counts[5],
        p.sdk_contention_count(),
        "only transient SDK lock contention may refuse a later fresh contact: {counts:?}"
    );
    assert_eq!(
        crate::recovery_pending_probe::final_outcome_observer_losses(),
        0
    );
    let cache = cached_fstate(&f).expect("actual later-window original cache");
    assert_eq!(cache.payload(), &[1]);
    assert!(cache.timestamp() > 0);
    let rows = p.received.lock().unwrap();
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r.id == cache.packet_id() && r.utc == cache.timestamp() && r.value == Some(1))
    );
    drop(rows);
    let entries = p.entries.lock().unwrap();
    let unique = entries
        .iter()
        .map(|r| r.0)
        .collect::<std::collections::HashSet<_>>();
    // The unchanged shared producer emits <=4 per window. More than four
    // ACTUAL unique dequeued inputs proves >=2 real windows, not a timer tick.
    assert!(unique.len() > 4 && unique.len() <= 48);
    assert_eq!(entries.len(), unique.len());
    let actual_inputs = unique.len();
    drop(entries);
    assert_eq!(p.entries_dropped.load(Ordering::Acquire), 0);
    assert_eq!(p.observations_dropped.load(Ordering::Acquire), 0);
    assert_eq!(p.wire_dropped.load(Ordering::Acquire), 0);
    assert!(!f.pump.is_finished() && !f.receiver.is_finished());
    eprintln!(
        "R17_LATER_WINDOW_PROOF {}",
        json!({"actual_first_busy":busy_proof,
        "released_elapsed_us":released_at.unwrap().as_micros(),
        "accepted_elapsed_us":accepted_elapsed.as_micros(),
        "final_commit_counts":p.final_commit_counts(),"actual_unique_dequeued_inputs":actual_inputs,
        "accepted_original_id":cache.packet_id(),"accepted_original_utc":cache.timestamp(),
        "source":"same shared helper/new fresh contacts; no state seeding, packet replay, queue clear or timeout renewal"})
    );
}
