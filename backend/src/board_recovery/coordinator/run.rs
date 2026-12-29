//! Running a recovery operation end to end.

use super::*;

/// Why an operator command found host admission closed, with what to do.
pub(crate) fn admission_closed_message(state: &AppState, action: &str) -> String {
    if state.board_recovery.coordinator.busy() {
        return format!("A board recovery is running. {action} is available when it finishes.");
    }
    let pending = state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .filter(|p| !p.published);
    if pending.is_some() {
        let blockers = super::super::pending_blockers(state);
        if blockers.unsatisfied == 0 {
            return format!(
                "The unfinished board recovery is finishing now that its boards read back healthy. Retry {action} in a moment."
            );
        }
        let names = super::super::board_names(blockers.unsatisfied).join(", ");
        let absent = blockers.unsatisfied & blockers.absent;
        if absent != 0 && blockers.unsatisfied & !absent & 0x7f == 0 {
            let verb = if absent.count_ones() == 1 {
                "is"
            } else {
                "are"
            };
            let absent = super::super::board_names(absent).join(", ");
            return format!(
                "Board recovery is unfinished for {absent}, which {verb} not on the network. Bring {absent} back and use Reset all boards, or have an administrator use Finish without absent boards in Board recovery; {action} is available afterwards."
            );
        }
        return format!(
            "Board recovery is unfinished for {names}. Recover {} with Review recovery or use Reset all boards; {action} is available afterwards.",
            if blockers.unsatisfied.count_ones() == 1 {
                "it"
            } else {
                "them"
            }
        );
    }
    if state.operator_admission_barrier.load(Ordering::Acquire) != 0 {
        return format!(
            "Commands are closed by an unfinished board recovery. Use Reset all boards; {action} is available afterwards."
        );
    }
    format!(
        "The station's state changed while this request was being sent (a reset or Stop). Retry {action}."
    )
}
/// How an admitted recovery that did not fail ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum RunOutcome {
    /// Verified and published; the station reopened.
    Published,
    /// Its own boards recovered and verified, but boards of an earlier
    /// unfinished recovery that it carried still need recovery, so the
    /// station stays closed. The text names them and the next action.
    StillPending(&'static str),
}
/// Where an admitted recovery got to before it failed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RunStage {
    /// Only host admission and the proxy were closed: no journal write, no
    /// board traffic. A failure here is undone so the station is not left
    /// closed by a recovery that never started.
    Admission,
    /// The journal or a board may have been touched: stay closed.
    Committed,
}
pub(super) async fn run(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
) -> Result<RunOutcome, &'static str> {
    let mut stage = RunStage::Admission;
    let mut proxy = None;
    let mut opened_admission = false;
    let result = run_inner(
        state,
        headers,
        ticket,
        &mut stage,
        &mut proxy,
        &mut opened_admission,
    )
    .await;
    if result.is_err() && stage == RunStage::Admission && opened_admission {
        undo_admission_close(state, ticket.token.owner, proxy.take());
    }
    result
}
/// Reopen host admission and the proxy that a recovery closed before it
/// touched the journal or any board, so a refused quiesce (for example) does
/// not leave Clear GSE abort and every command refused with no recovery to
/// finish. Never reopens anything another owner closed.
pub(super) fn undo_admission_close(
    state: &AppState,
    owner: u64,
    proxy: Option<crate::command_proxy::recovery::Barrier>,
) {
    if crate::gse::reset_generation::reopen_unstarted_recovery_admission(state, owner).is_err() {
        return;
    }
    if let Some(proxy) = proxy {
        let nonce = crate::command_proxy::recovery::Barrier::prepare_reopen_nonce();
        if let Ok(mut owner) = proxy.try_prepare_reopen(nonce) {
            owner.commit();
        }
    }
}
pub(super) async fn run_inner(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    stage: &mut RunStage,
    proxy: &mut Option<crate::command_proxy::recovery::Barrier>,
    opened_admission: &mut bool,
) -> Result<RunOutcome, &'static str> {
    authorize(state, headers, ticket).await?;
    if !origin_current(state, ticket.token) {
        return Err("Original recovery Stop/generation changed");
    }
    let router = state
        .topology_router
        .get()
        .ok_or("Router unavailable")?
        .clone();
    let previous_owner = state.operator_admission_barrier.load(Ordering::Acquire);
    if previous_owner == 0 {
        crate::gse::reset_generation::close_operator_admission(
            state,
            ticket.token.generation,
            ticket.token.owner,
        )?;
        *opened_admission = true;
    }
    *proxy =
        crate::command_proxy::begin_primary_recovery().map_err(|_| "Proxy revocation failed")?;
    let start = WallInstant::now();
    while state.operator_dispatch_inflight.load(Ordering::Acquire) != 0
        || proxy.as_ref().is_some_and(|p| !p.is_quiescent())
    {
        if !origin_current(state, ticket.token) || start.elapsed() > QUIESCE_TTL {
            return Err("Host/proxy lease timeout or new Stop; admission stays closed");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let quiesce = QuiesceScope::of(&ticket.targets);
    wait_sdk(state, &router, ticket.token, quiesce).await?;
    *stage = RunStage::Committed;
    let mut fence = {
        let mut history = state.launch_history.lock().unwrap();
        history
            .inhibit_for_recovery()
            .map_err(|_| "Durable primary journal unavailable")?;
        history
            .close_for_recovery(if previous_owner == 0 {
                ticket.token.owner
            } else {
                previous_owner
            })
            .map_err(|_| "Journal recovery owner unavailable")?
    };
    if previous_owner != 0 {
        fence = crate::gse::reset_generation::transfer_closed_recovery_owner(
            state,
            ticket.token.generation,
            previous_owner,
            ticket.token.owner,
            &fence,
        )?;
    }
    // This is an explicit newly confirmed retry, never automatic repair of a
    // pending writer. Only an actual terminal failed known snapshot can retry.
    if state
        .launch_history
        .lock()
        .unwrap()
        .recovery_quiescent(&fence)
        .is_err()
    {
        fence = state
            .launch_history
            .lock()
            .unwrap()
            .retry_recovery_save(&fence)
            .map_err(|_| "Prior journal failed; explicit known-snapshot retry refused")?;
    }
    wait_prefix(state, &fence).await?;
    let receipt = state
        .operator_queue
        .request(ticket.token)
        .map_err(|_| "Receiver administrative queue unavailable")?;
    tokio::time::timeout(QUERY_TTL, receipt)
        .await
        .map_err(|_| "Receiver drain timed out")?
        .map_err(|_| "Receiver drain owner stopped")??;
    // Pending is durable BEFORE the first board mutation, and startup restores
    // it closed. The marker is not a substitute for actual board completion.
    let pending = RecoveryPending {
        reset_policy: ticket.reset_selection.map(|s| s.policy()),
        owner: ticket.token.owner,
        backend: ticket.backend.clone(),
        generation: ticket
            .token
            .generation
            .checked_add(1)
            .filter(|g| *g != u64::MAX)
            .ok_or("Host generation exhausted")?,
        manual_epoch: ticket.token.manual_epoch,
        observed_manual_epoch: ticket.token.observed_manual_epoch,
        origin_utc_ms: ticket.boundary.ok_or("Confirm boundary unavailable")?.utc(),
        origin_epoch: ticket
            .boundary
            .ok_or("Confirm boundary unavailable")?
            .stamp()
            .epoch,
        prior_automatic_actions_inhibited: ticket.prior_inhibition,
        targets: ticket
            .targets
            .iter()
            .map(|t| {
                Ok(RecoveryTarget {
                    board: t.board.sender_id().into(),
                    desired: t.desired,
                    boot: if t.first_binding.is_some() {
                        u64::MAX
                    } else {
                        t.context.boot
                    },
                    epoch: t.context.epoch,
                    intent: t.intent.clone().ok_or("Immutable intent missing")?,
                    kind: if t.first_binding.is_some() {
                        RecoveryIntentKind::ReconcileFirst
                    } else if t.context.boot == u64::MAX {
                        RecoveryIntentKind::First
                    } else {
                        RecoveryIntentKind::Normal
                    },
                    original_first: t.original_first.clone(),
                    uncertain_first: t.uncertain_first.clone(),
                })
            })
            .chain(ticket.carried.iter().cloned().map(Ok))
            .collect::<Result<Vec<_>, &'static str>>()?,
        verified: false,
        published: false,
    };
    fence = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_pending(&fence, pending)
        .map_err(|_| "Recovery pending marker could not be staged")?;
    verify_marker(state, &fence).await?;
    let generation = advance_verified_recovery_waiting(state, ticket.token, &fence).await?;
    let token = Token {
        generation,
        ..ticket.token
    };
    let reconcile_only = ticket
        .targets
        .iter()
        .any(|target| target.first_binding.is_some());
    // Every board receives its request immediately after CONFIRM, concurrently.
    // Each request carries the one canonical CONFIRM timestamp, and the boards
    // refuse a request that is too old by their own clock, so exchanging the
    // targets one after another made later boards miss that window on real
    // CAN/radio links. Each exchange keeps its own proofs: the board's own
    // fresh PREPARE query, its own nonce (expected-reply slot and inbox keyed
    // by board), its own terminal reply, and the shared Stop/authority fences
    // checked on every step. All exchanges are driven to their own end before
    // any failure is reported, so no board is left half-observed.
    //
    // A commissioning leg (FIRST identity) never completes in the same
    // attempt: its IO reply keeps the operation closed. Those legs run first,
    // and the other boards are exchanged only if they did not fail, so a
    // commissioning attempt never also resets the rest.
    let selected = ticket
        .targets
        .iter()
        .filter(|target| !reconcile_only || target.first_binding.is_some())
        .collect::<Vec<_>>();
    let (commissioning, normal): (Vec<_>, Vec<_>) = selected
        .iter()
        .copied()
        .partition(|target| target.first_binding.is_some() || target.context.boot == u64::MAX);
    let mut results = Vec::new();
    for wave in [commissioning, normal] {
        if wave.is_empty() {
            continue;
        }
        let outcomes =
            futures::future::join_all(wave.iter().map(|target| {
                exchange_target(state, headers, ticket, token, target, router.clone())
            }))
            .await;
        let wave_failed = outcomes.iter().any(|outcome| match outcome {
            Ok(BoardResult::Applied(_)) => reconcile_only,
            Ok(BoardResult::Io(row)) => !(reconcile_only && matches!(row.boot, 0 | 1)),
            Err(_) => true,
        });
        results.extend(wave.into_iter().zip(outcomes));
        if wave_failed {
            break;
        }
    }
    // Per-board outcome for the operation result, so a partial reset is
    // reported as one: which boards were reset, which refused and why, and
    // which were not reached.
    let board_results = ticket
        .targets
        .iter()
        .map(|target| {
            let outcome = results
                .iter()
                .find(|(t, _)| t.board == target.board)
                .map(|(_, result)| result);
            let (status, detail) = match outcome {
                Some(Ok(BoardResult::Applied(_))) if !reconcile_only => ("reset", None),
                Some(Ok(BoardResult::Applied(_))) => {
                    ("refused", Some("identity reconciliation applies no reset"))
                }
                Some(Ok(BoardResult::Io(_))) => ("commissioning", None),
                Some(Err(message)) => ("refused", Some(*message)),
                None => ("not_attempted", None),
            };
            json!({"board": target.board.sender_id(), "result": status, "detail": detail})
        })
        .collect::<Vec<_>>();
    // A Valve Board actually reset ends its launch sequence, and with it the
    // launch lock. A recovery without it (an FC reset), one it refused or did
    // not reach, a resync and identity reconciliation do not (launch_lock).
    if !reconcile_only
        && results.iter().any(|(target, result)| {
            target.board == Board::ValveBoard
                && target.operation != OP_RESYNC
                && matches!(result, Ok(BoardResult::Applied(_)))
        })
    {
        crate::launch_lock::valve_board_recovered(state);
    }
    if let Some(operation) = state
        .board_recovery
        .coordinator
        .0
        .lock()
        .unwrap()
        .operation
        .as_mut()
    {
        operation["board_results"] = json!(board_results);
    }
    let mut completed = Vec::new();
    let mut failure = None;
    for (target, result) in results {
        match result {
            Ok(BoardResult::Applied(row)) if !reconcile_only => completed.push((target.board, row)),
            Ok(BoardResult::Applied(_)) => {
                failure.get_or_insert("Identity reconciliation cannot apply/reset any target");
            }
            Ok(BoardResult::Io(row)) if reconcile_only && matches!(row.boot, 0 | 1) => (),
            Ok(BoardResult::Io(_)) => {
                failure.get_or_insert(
                    "Commissioning/IO is not success: remain closed; explicit fresh QUERY and NEW confirmation required",
                );
            }
            Err(message) => {
                failure.get_or_insert(message);
            }
        }
    }
    if let Some(message) = failure {
        return Err(message);
    }
    if reconcile_only {
        return Err(
            "Identity reconciliation only; no target was reset/applied. Remain closed. Fresh Query and another distinct human intent are required.",
        );
    }
    let reset_all = matches!(
        ticket.action.as_str(),
        "reset_startup" | "reset_startup_all7"
    );
    if reset_all {
        // Persist/prebuild outside DISPATCH/Stop/SDK locks. Queue admission is
        // bounded and Stop-fenced; SDK callbacks run later in telemetry owner.
        let owned = state.clone();
        let source = router.clone();
        let packet = tokio::task::spawn_blocking(move || {
            crate::gse::prepare_verified_startup(&owned)?;
            crate::network_variables::prepare_verified_recovery_startup(&source)
                .map_err(|_| "Managed Startup persistence failed")
        })
        .await
        .map_err(|_| "Startup publication worker failed")??;
        send(state, headers, ticket, &router, token, packet, || Ok(())).await?;
        wait_sdk(state, &router, token, quiesce).await?;
    }
    if !ticket.carried.is_empty() {
        // Its own boards applied; verify each by a fresh final readback, then
        // stay closed for the carried boards. Their recovery (or a fresh
        // healthy readback of them) finishes the marker later.
        authorize(state, headers, ticket).await?;
        let finals = futures::future::join_all(completed.iter().map(|(board, _)| {
            final_proof_query(state, headers, ticket, token, *board, &router, "recovery")
        }))
        .await;
        for ((_, terminal), query) in completed.iter().zip(finals) {
            if !context_same(terminal, &query?.value) {
                return Err("Fresh final QUERY differs from owned terminal completion");
            }
        }
        let names = ticket
            .carried
            .iter()
            .map(|t| t.board.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Ok(RunOutcome::StillPending(intern(format!(
            "Selected board recovered and verified by a fresh final readback. The earlier unfinished recovery still needs {names}: recover {} with Review recovery (or Reset all boards). The station stays closed until {} back healthy.",
            if ticket.carried.len() == 1 {
                "it"
            } else {
                "them"
            },
            if ticket.carried.len() == 1 {
                "it reads"
            } else {
                "they read"
            }
        ))));
    }
    authorize(state, headers, ticket).await?;
    #[cfg(test)]
    if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
        tests::pause_clock_marker(state).await;
    }
    fence = state
        .launch_history
        .lock()
        .unwrap()
        .stage_recovery_verified(&fence)
        .map_err(|_| "Verified terminal marker could not be staged")?;
    verify_marker(state, &fence).await?;
    authorize(state, headers, ticket).await?;
    // Durability can take seconds. Refresh ALL final proofs AFTER its wait;
    // never claim old observations remain fresh merely because IO finished.
    // Final readbacks are concurrent too, so the first proof cannot age out
    // while later boards answer. Each is a distinct dedicated query per board.
    let applied = if reset_all { "reset" } else { "recovery" };
    let finals = futures::future::join_all(completed.iter().map(|(board, _)| {
        final_proof_query(state, headers, ticket, token, *board, &router, applied)
    }))
    .await;
    let mut rows = Vec::new();
    for ((board, terminal), query) in completed.iter().zip(finals) {
        let query = query?;
        if !context_same(terminal, &query.value) {
            return Err("Fresh final QUERY differs from owned terminal completion");
        }
        rows.push((*board, query));
    }
    // A proof asked again (above) can take long enough that the boards which
    // answered first no longer have a fresh proof at finalization. Ask those
    // once more, together, so every proof is fresh when it is used.
    let aged = |observation: &Observation| {
        observation.age(Stamp::now()) + final_proof_margin() > readback_ttl()
    };
    let stale = rows
        .iter()
        .enumerate()
        .filter(|(_, (_, observation))| aged(observation))
        .map(|(at, (board, _))| (at, *board))
        .collect::<Vec<_>>();
    if !stale.is_empty() {
        authorize(state, headers, ticket).await?;
        let again = futures::future::join_all(stale.iter().map(|(_, board)| {
            final_proof_query(state, headers, ticket, token, *board, &router, applied)
        }))
        .await;
        for ((at, _), query) in stale.into_iter().zip(again) {
            let query = query?;
            if !context_same(&completed[at].1, &query.value) {
                return Err("Fresh final QUERY differs from owned terminal completion");
            }
            rows[at].1 = query;
        }
    }
    let proofs = FinalProofs {
        owner: token.owner,
        generation: token.generation,
        rows,
    };
    authorize(state, headers, ticket).await?;
    #[cfg(test)]
    tests::pause_finalization(state).await;
    // Source IO is outside all admission/Stop/history locks. Busy never creates
    // a new confirmation/query/owner or a new proof observation timestamp.
    let clock = crate::final_proof_clock::Prepared::capture(
        ticket
            .boundary
            .ok_or("Original confirmation boundary missing")?
            .clock_failure(),
    )
    .map_err(|error| error.message())?;
    #[cfg(test)]
    if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
        tests::pause_clock_ready(state).await;
    }
    let mut admission = None;
    let proxy = proxy;
    loop {
        authorize(state, headers, ticket).await?;
        // Start the NEW 100ms contention-only budget exactly once, immediately
        // before the first final attempt. Prior durability/auth is not a new
        // universal confirmation lifetime, and original proof clocks stay put.
        let clock_admission =
            admission.get_or_insert_with(|| crate::final_proof_clock::Admission::new(clock));
        let publication = match (reset_all, ticket.reset_selection) {
            (true, Some(selection)) => {
                crate::gse::reset_generation::StartupPublication::ModeAware(selection)
            }
            (true, None) => crate::gse::reset_generation::StartupPublication::LegacyAllSeven,
            (false, _) => crate::gse::reset_generation::StartupPublication::TargetedRecovery,
        };
        match crate::gse::reset_generation::finalize_verified_recovery(
            state,
            token,
            &fence,
            proxy,
            &proofs,
            publication,
            clock_admission,
        ) {
            Ok(()) => break,
            Err(crate::gse::reset_generation::FinalizeError::ClockBusy) => {
                #[cfg(test)]
                if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
                    tests::notify_final_clock_busy(state);
                }
                clock_admission
                    .note_busy()
                    .map_err(|error| error.message())?;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(crate::gse::reset_generation::FinalizeError::Refused(message)) => {
                return Err(message);
            }
        }
    }
    if reset_all {
        state.publish_verified_startup_observation();
    }
    let (path, expected, writer, write_ticket) = state
        .launch_history
        .lock()
        .unwrap()
        .acknowledge_recovery_publication(token.owner)
        .map_err(|_| "Publication acknowledgement could not be staged")?;
    let ack = tokio::task::spawn_blocking(move || {
        writer.wait(write_ticket)?;
        crate::launch_history::Store::verify_recovery_file(&path, &expected)
    })
    .await
    .map_err(|_| "Publication acknowledgement worker failed")?;
    if ack.is_err() {
        let _ = crate::gse::reset_generation::close_operator_admission(
            state,
            token.generation,
            token.owner,
        );
        return Err("Publication acknowledgement durability failed; host admission closed");
    }
    state
        .launch_history
        .lock()
        .unwrap()
        .activate_acknowledged_recovery(token.owner)
        .map_err(|_| "Durable recovery activation changed")?;
    if reset_all {
        finish_operator_reset(
            state,
            ticket.targets.iter().fold(0, |mask, target| {
                mask | index(target.board).map_or(0, |i| 1 << i)
            }),
        );
        // A NEW legitimate Normal policy owner starts only after the durable
        // publication acknowledgement is verified and activation succeeds.
        // It captures the current finite Stop/epoch before any observations;
        // an intervening or retained Stop still vetoes automatic publication.
        crate::sequences::refresh_action_policy_now(state);
        state.broadcast_action_policy_snapshot();
    }
    Ok(RunOutcome::Published)
}
