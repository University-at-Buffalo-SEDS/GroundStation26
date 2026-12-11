//! Preparing a recovery: disarm, prepare queries and admission.

use super::*;

impl Runtime {
    pub(in crate::board_recovery) fn seal_shutdown_and_take_owner(&self) -> Option<JoinHandle<()>> {
        let mut control = self.0.lock().unwrap();
        control.shutdown_closed = true;
        control.ticket = None; // Only a proposal, never an admitted operation.
        control.task.take()
    }
    pub(in crate::board_recovery) fn shutdown_clean_eligible(&self) -> bool {
        let control = self.0.lock().unwrap();
        control.shutdown_closed && !control.shutdown_failure
    }
    pub(in crate::board_recovery) fn operation(&self) -> Option<Value> {
        self.0.lock().unwrap().operation.clone()
    }
    /// One line of progress on the running operation (replaced by its
    /// terminal message when it ends).
    pub(in crate::board_recovery) fn note_progress(&self, message: String) {
        let mut control = self.0.lock().unwrap();
        if let Some(operation) = control.operation.as_mut()
            && operation["completed"] != json!(true)
        {
            operation["message"] = json!(message);
        }
    }
    pub(in crate::board_recovery) fn confirmation(
        &self,
        state: &AppState,
        principal: &str,
    ) -> Option<Value> {
        let control = self.0.lock().unwrap();
        if control.shutdown_closed {
            return None;
        }
        let ticket = control.ticket.as_ref()?;
        let remaining = CONFIRM_TTL
            .checked_sub(ticket.created.elapsed())?
            .min(original_query_remaining(&ticket.targets, Stamp::now()));
        if remaining.is_zero() {
            return None;
        }
        if ticket.principal != principal
            || !origin_current(state, ticket.token)
            || ticket.reset_selection.is_some_and(|selection| selection.current(state).is_err())
        || ticket.mode != crate::station_mode::local_mode()
            // A held SDK core decided nothing; Confirm checks again.
            || ticket_host_admission(state, ticket) == HostAdmission::Refused
            || state.launch_history.lock().unwrap().snapshot() != ticket.clock
        {
            return None;
        }
        Some(
            json!({"ticket":ticket.id,"backend_instance":ticket.backend,"principal_context":ticket.principal,"reset_epoch":format!("{:016x}",ticket.token.generation),"action":ticket.action,"targets":ticket.targets.iter().map(|target|target.board.sender_id()).collect::<Vec<_>>(),"expires_in_ms":remaining.as_millis() as u64}),
        )
    }
    pub(in crate::board_recovery) fn busy(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .operation
            .as_ref()
            .is_some_and(|v| v["completed"] == false)
    }
    pub(super) fn expected(&self, board: Board, nonce: u64) {
        let Some(at) = index(board) else {
            return;
        };
        let mut control = self.0.lock().unwrap();
        control.expected[at] = Some(nonce);
        control.inbox[at].clear();
    }
    pub(in crate::board_recovery) fn note_request(
        &self,
        board: Board,
        nonce: u64,
        boot: u64,
        epoch: u32,
    ) {
        if let Some(at) = index(board) {
            self.0.lock().unwrap().requested[at] = Some((nonce, boot, epoch));
        }
    }
    /// A PENDING reply to the running operation's own request: the board
    /// holds its Abort latch while it applies it, which is no new Abort. An
    /// Abort that interrupts the recovery advances the board's abort epoch,
    /// so a reply with any other epoch, boot or nonce is not this one.
    pub(in crate::board_recovery) fn is_own_progress(&self, board: Board, row: &Readback) -> bool {
        row.result == 1
            && index(board).is_some_and(|at| {
                self.0.lock().unwrap().requested[at] == Some((row.nonce, row.boot, row.epoch))
            })
    }
    pub(super) fn pop(&self, board: Board) -> Option<Packet> {
        let at = index(board)?;
        self.0.lock().unwrap().inbox[at].pop_front()
    }
}
pub(in crate::board_recovery) fn retain_status(state: &AppState, packet: &Packet) {
    let Some(board) = state.board_from_network_sender(packet.sender()) else {
        return;
    };
    if packet.data_type() != crate::telemetry_schema::data_type(STATUS_TYPE)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return;
    }
    let Some(row) = Readback::decode(packet.payload()) else {
        return;
    };
    let Some(at) = index(board) else {
        return;
    };
    let mut control = state.board_recovery.coordinator.0.lock().unwrap();
    if control.expected[at] == Some(row.nonce) && control.inbox[at].len() < 16 {
        control.inbox[at].push_back(packet.clone());
    }
}
pub(in crate::board_recovery) async fn prepare(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    // Recovery can be explicitly retried while CLOSED. Do not use the ordinary
    // ingress helper that deliberately returns no origin in that state.
    let token = Token::capture(&state, 0);
    // Capture immutable policy before authentication can wait, but preserve
    // authorization response precedence for malformed/unsupported requests.
    let parsed = serde_json::from_value::<Prepare>(body);
    let selected = match parsed.as_ref() {
        Ok(request) if request.action == "reset_startup" => {
            super::super::scope::Selection::capture(&state, &request.boards).map(Some)
        }
        Ok(request) if !request.boards.is_empty() => {
            Err("Optional proof targets apply only to the explicit global Startup reset")
        }
        _ => Ok(None),
    };
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    if let Err(response) = primary_only() {
        return response;
    }
    // No operator Abort re-send may start once a recovery is being prepared;
    // one already in flight is drained below before the fresh queries. A
    // refused prepare resets nothing, so it re-arms the re-send.
    state
        .abort_resend
        .disarm("a board recovery is being prepared");
    let response = prepare_after_disarm(&state, &headers, parsed, selected, token, principal).await;
    if !response.status().is_success() {
        state.abort_resend.resume();
    }
    response
}
pub(super) async fn prepare_after_disarm(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    parsed: Result<Prepare, serde_json::Error>,
    selected: Result<Option<super::super::scope::Selection>, &'static str>,
    token: Token,
    principal: crate::auth::AuthPrincipal,
) -> Response {
    let request = match parsed {
        Ok(request) => request,
        Err(_) => {
            return error(
                StatusCode::CONFLICT,
                "invalid_intent",
                "A complete explicit recovery intent is required.",
            );
        }
    };
    let reset_selection = match selected {
        Ok(selection) => selection,
        Err(message) => return error(StatusCode::CONFLICT, "reset_policy_unavailable", message),
    };
    // Say why in plain language before any query. prepare_inner rechecks.
    if request.action == "resync" {
        // The router check is a try-lock; busy is not a refusal reason.
        let reason = crate::core_busy::retry(
            || match resync_host_block_reason(&state) {
                Some(reason) if reason == crate::gse::ROUTER_CORE_BUSY => Err(reason),
                reason => Ok(reason),
            },
            |_| true,
        )
        .await
        .unwrap_or_else(Some);
        if let Some(reason) = reason {
            return error(StatusCode::CONFLICT, "resync_unavailable", &reason);
        }
    }
    if let Err(message) = crate::manual_abort_utc::before_prepare(&state).await {
        return error(StatusCode::CONFLICT, "manual_utc_pending", message);
    }
    // Ceiling waiting can consume the two-second observation window. Refresh
    // dedicated queries now, under the same explicit request's original origin.
    let refreshing = PrepareQueries::begin(&state);
    let refreshed =
        refresh_prepare_queries(&state, &headers, &request, token, reset_selection).await;
    drop(refreshing);
    if let Err(message) = refreshed {
        return error(StatusCode::CONFLICT, "fresh_query_required", message);
    }
    // A held SDK core decided nothing: run the same checks again, briefly.
    let result = crate::core_busy::retry(
        || {
            prepare_inner(
                &state,
                &headers,
                &principal,
                request.clone(),
                token,
                reset_selection,
            )
        },
        |message| *message == crate::gse::ROUTER_CORE_BUSY,
    )
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(message) => error(StatusCode::CONFLICT, "recovery_unavailable", message),
    }
}
pub(super) async fn refresh_prepare_queries(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    request: &Prepare,
    token: Token,
    reset_selection: Option<super::super::scope::Selection>,
) -> Result<(), &'static str> {
    if let Some(selection) = reset_selection {
        selection.current(state)?;
    }
    let boards = match request.action.as_str() {
        "reset_startup" if request.board.is_none() => {
            reset_selection.ok_or("Reset policy missing")?.boards()
        }
        "reset_startup_all7" if request.board.is_none() && request.boards.is_empty() => {
            BOARDS.to_vec()
        }
        "recover_abort" => vec![
            Board::from_sender_id(
                request
                    .board
                    .as_deref()
                    .ok_or("Select a supported MCU board")?,
            )
            .filter(|board| targeted_recovery_state(*board).is_some())
            .ok_or("Unsupported board")?,
        ],
        FC_RESET_ACTION if request.board.as_deref() == Some("FC") && request.boards.is_empty() => {
            vec![Board::FlightComputer]
        }
        "resync" => vec![
            Board::from_sender_id(request.board.as_deref().ok_or("Select a board to resync")?)
                .filter(|board| resync_board(*board))
                .ok_or("Resync is available only for the Actuator Board and the Valve Board")?,
        ],
        _ => return Err("Unsupported recovery action"),
    };
    // A board's abort epoch can still move while copies of an ABORT are being
    // delivered to it (or re-served to it by its relay). Take the prepared
    // queries only after that ABORT is delivered or expires, so CONFIRM is not
    // sealed against an epoch the board is about to leave (refused as STALE).
    if let Some(router) = state.topology_router.get() {
        let scope = QuiesceScope {
            targets: boards
                .iter()
                .fold(0, |mask, board| mask | index(*board).map_or(0, |i| 1 << i)),
        };
        let start = WallInstant::now();
        let mut waited = false;
        loop {
            // A busy SDK core is unknown, so it counts as a pending Abort.
            let blockers = quiesce_blockers(state, router, scope);
            if !blockers
                .iter()
                .any(|b| b.is_abort() || *b == Blocker::RouterBusy)
            {
                break;
            }
            if start.elapsed() >= network_wait(ABORT_DRAIN) {
                log::warn!(
                    "Recovery PREPARE refused: an Abort is still being delivered: {blockers:?}"
                );
                // A copy delivered after the prepared queries would move that
                // board's abort epoch under the confirmed intent.
                return Err(
                    "An Abort is still being delivered to a board; try again once it reads Aborted",
                );
            }
            if !origin_current(state, token) {
                return Err("Recovery origin changed while an Abort was still being delivered");
            }
            waited = true;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if waited {
            log::info!(
                "Recovery PREPARE waited {} ms for an Abort to be delivered before its fresh queries",
                start.elapsed().as_millis()
            );
        }
    }
    // BOARD_RECOVERY_REQUEST is Unordered: every board's query goes at once,
    // the AV-bay boards' included, none waiting behind another. Asked one
    // after another (when it was one Ordered stream), two AV-bay re-asks at
    // 50% radio loss outlasted the readback freshness (pair-reset2 cycles 1
    // and 3: "Explicit fresh dedicated QUERY is required").
    let deadline = WallInstant::now() + network_wait(PREPARE_QUERY_BUDGET);
    // `recheck`: a re-ask of a readback past half its freshness. At the
    // budget it stops waiting and prepare_inner decides on what is fresh;
    // a first ask that gets no reply refuses.
    let query_one = |board: Board, recheck: bool| async move {
        // Background status collection may already own this read-only slot.
        // Replace it at once with a DISTINCT nonce instead of waiting for it:
        // on a slow link that wait alone could use most of the window. The
        // background query's reply then no longer matches and is rejected,
        // so it is never reused as this preparation's proof.
        if !origin_current(state, token) {
            return Err("Recovery origin changed before query");
        }
        let admit = || {
            admit_prepare_query(
                || {
                    if !origin_current(state, token) {
                        return Err("Recovery origin changed while admitting query");
                    }
                    // Read-only: finish the frozen cohort so one refusal reveals every
                    // Abort episode. prepare_inner still fences the changed selection.
                    Ok(())
                },
                // Same session check as the read-only query route, every offer.
                || async move {
                    match crate::web::authorize_headers(state, headers, Permission::ViewData).await
                    {
                        Ok(_) => super::super::prepare_board_query(state, board),
                        Err(response) => response,
                    }
                },
            )
        };
        let current_nonce = || -> Result<u64, &'static str> {
            Ok(
                state.board_recovery.inner.lock().unwrap().queries[index(board).unwrap()]
                    .as_ref()
                    .ok_or("Query missing")?
                    .nonce,
            )
        };
        admit().await?;
        let mut nonce = current_nonce()?;
        let start = WallInstant::now();
        let mut watch = QueryWatch::new();
        let mut asks = 1usize;
        loop {
            if !origin_current(state, token) {
                return Err("Stop/epoch changed before challenge");
            }
            let now = Stamp::now();
            let fresh = state.board_recovery.inner.lock().unwrap().values[index(board).unwrap()]
                .as_ref()
                .is_some_and(|row| row.value.nonce == nonce && row.fresh(now));
            if fresh {
                break;
            }
            if recheck && WallInstant::now() >= deadline {
                break;
            }
            if start.elapsed() > network_wait(QUERY_TTL) || WallInstant::now() >= deadline {
                return Err(if AV_BAY_MASK & index(board).map_or(0, |i| 1 << i) != 0 {
                    "An AV-bay board's fresh query got no reply within 15 s over the radio (the radio round trip is the limit); run Reset all again"
                } else {
                    "Fresh query timed out before challenge"
                });
            }
            // Dropped without a reply (every copy, or the reply, lost): ask
            // again within the same window. A query is read-only.
            if asks < QUERY_ASKS && watch.dropped(state, board, nonce) {
                log::warn!(
                    "Recovery PREPARE: {} query dropped without a reply; asking again ({} of {QUERY_ASKS})",
                    board.sender_id(),
                    asks + 1
                );
                admit().await?;
                nonce = current_nonce()?;
                watch = QueryWatch::new();
                asks += 1;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok::<(), &'static str>(())
    };
    futures::future::join_all(boards.iter().map(|board| query_one(*board, false)))
        .await
        .into_iter()
        .collect::<Result<Vec<()>, _>>()?;
    // Re-ask, all at once, every readback past half its freshness, until none
    // is or the budget is spent: one answered early (or a re-ask that took a
    // while) would otherwise expire before prepare_inner reads it, or before
    // CONFIRM reaches it ("Original preparation query expired").
    loop {
        let aging: Vec<Board> = boards
            .iter()
            .copied()
            .filter(|board| {
                state.board_recovery.inner.lock().unwrap().values[index(*board).unwrap()]
                    .as_ref()
                    .is_none_or(|row| row.age(Stamp::now()) > readback_ttl() / 2)
            })
            .collect();
        if aging.is_empty() || WallInstant::now() >= deadline {
            break;
        }
        futures::future::join_all(aging.into_iter().map(|board| query_one(board, true)))
            .await
            .into_iter()
            .collect::<Result<Vec<()>, _>>()?;
    }
    Ok(())
}
// Retry only a rejected, never-owned read-only offer, before Confirm seals UTC.
// Accepted queries, RECOVER and post-confirmation queries never retry here.
pub(super) async fn admit_prepare_query<C, F, Fut>(
    mut current: C,
    mut offer: F,
) -> Result<(), &'static str>
where
    C: FnMut() -> Result<(), &'static str>,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Response>,
{
    let deadline = tokio::time::Instant::now() + crate::core_busy::CORE_BUSY_RETRY_WINDOW;
    loop {
        current()?;
        let response = tokio::time::timeout_at(deadline, offer()).await.map_err(
            |_| "Fresh dedicated QUERY admission remained busy; Query and prepare again",
        )?;
        if response.status() == StatusCode::OK {
            return Ok(());
        }
        if response
            .extensions()
            .get::<super::super::QueryAdmissionCoreBusy>()
            .is_none()
        {
            return Err("Fresh dedicated QUERY could not be admitted; Query and prepare again");
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Fresh dedicated QUERY admission remained busy; Query and prepare again");
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline),
        )
        .await;
    }
}
pub(super) fn prepare_inner(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    principal: &crate::auth::AuthPrincipal,
    request: Prepare,
    token: Token,
    reset_selection: Option<super::super::scope::Selection>,
) -> Result<Value, &'static str> {
    if let Some(selection) = reset_selection {
        selection.current(state)?;
    }
    let identity = state
        .board_recovery
        .identity
        .ok_or("Backend identity unavailable")?;
    if state.board_recovery.coordinator.busy() {
        return Err("Another board recovery is still running; wait for it to finish, then retry.");
    }
    if request.backend_instance != hex(&identity)
        || request.reset_epoch != format!("{:016x}", token.generation)
        || !origin_current(state, token)
        || principal.anonymous
        || request.mode.is_some()
    {
        return Err(
            "The station's recovery session changed (a reset, Stop or restart happened since this page loaded). Reload the board status and prepare the recovery again.",
        );
    }
    match host_admission(state, &request.action) {
        HostAdmission::Allowed => {}
        HostAdmission::RouterBusy => return Err(crate::gse::ROUTER_CORE_BUSY),
        HostAdmission::Refused => {
            return Err(intern(prepare_host_block_reason(state, &request.action)));
        }
    }
    let router = state.topology_router.get().ok_or("Router unavailable")?;
    crate::system_clock::required_control_network_utc_ms(router)
        .map_err(|_| "Network UTC unavailable")?;
    let boards = match request.action.as_str() {
        "reset_startup" if request.board.is_none() => {
            reset_selection.ok_or("Reset policy missing")?.boards()
        }
        "reset_startup_all7" if request.board.is_none() && request.boards.is_empty() => {
            BOARDS.to_vec()
        }
        "recover_abort" => vec![
            Board::from_sender_id(
                request
                    .board
                    .as_deref()
                    .ok_or("Select a supported MCU board")?,
            )
            .filter(|board| targeted_recovery_state(*board).is_some())
            .ok_or("Unsupported targeted application recovery board")?,
        ],
        FC_RESET_ACTION if request.board.as_deref() == Some("FC") && request.boards.is_empty() => {
            vec![Board::FlightComputer]
        }
        "resync" => vec![
            Board::from_sender_id(request.board.as_deref().ok_or("Select a board to resync")?)
                .filter(|board| resync_board(*board))
                .ok_or("Resync is available only for the Actuator Board and the Valve Board")?,
        ],
        _ => return Err("Unsupported recovery action; runtime mode switching is unavailable"),
    };
    // Freeze the station phase now. CONFIRM and every later authorization
    // require the station to still be in exactly this phase.
    let resync_phase = if request.action == "resync" {
        Some(
            resync_target(state.local_flight_state_snapshot())
                .ok_or("Resync is not allowed in the station's current phase")?,
        )
    } else {
        None
    };
    let retained = state.launch_history.lock().unwrap().recovery_pending();
    let now = Stamp::now();
    let topology = router.export_topology();
    let inner = state.board_recovery.inner.lock().unwrap();
    let mut targets = Vec::new();
    for board in boards {
        let row = inner.values[index(board).unwrap()]
            .as_ref()
            .filter(|row| row.fresh(now))
            .ok_or("Explicit fresh dedicated QUERY is required")?;
        let first_binding = retained
            .as_ref()
            .and_then(|pending| FirstBinding::from_pending(pending, board, &row.value));
        if !endpoint_verified(state, board, &topology)
            || !query_domain_consistent(board, &row.value)
            || !matches!(row.value.result, 0 | 7)
            || row.value.flags & 0x24 != 0x24
            || row.value.boot == 0 && first_binding.is_none()
            || row.value.epoch == 0
            || row.value.epoch >= u32::MAX - 1
        {
            return Err("Board does not advertise a usable hardened recovery context");
        }
        let desired = if let Some(phase) = resync_phase {
            // The board refuses all of these too; refuse first with a reason.
            if row.value.flags & RESYNC_IMPLEMENTATION == 0 {
                return Err("This board's firmware does not support Resync");
            }
            if first_binding.is_some() || row.value.boot == u64::MAX || row.value.result != 0 {
                return Err("The board needs commissioning first; use Review recovery");
            }
            if !resync_outputs_ready(board, &row.value, Some(phase)) {
                return Err(if phase <= 1 {
                    "This board's outputs do not read back consistently, so Resync cannot verify them. Query the board again, or use Reset all boards."
                } else {
                    "Resync never moves outputs, and this board's outputs do not read safe. Use Review recovery or Reset all boards."
                });
            }
            if super::super::network_state(row.value.state) == Some(phase)
                && row.value.flags & 1 == 0
            {
                return Err("The board already matches the station's phase; nothing to resync");
            }
            phase
        } else if request.action == "recover_abort" {
            targeted_recovery_state(board)
                .ok_or("Unsupported targeted application recovery board")?
        } else if request.action == FC_RESET_ACTION
            || hitl_reset_all_fc(&request.action, board, &row.value)
        {
            if let Some(reason) = super::super::fc_reset_board_block_reason(Some(&row.value)) {
                return Err(intern(reason));
            }
            if first_binding.is_some() {
                return Err("The flight computer needs commissioning recovery first.");
            }
            if let FcResetPolicy::Refused(reason) = fc_reset_any_state_policy(
                row.value.state.and_then(crate::types::u8_to_flight_state),
                crate::recovery_events::already_deployed(
                    state,
                    crate::recovery_events::Deployment::Drogue,
                ),
            ) {
                return Err(intern(reason));
            }
            0
        } else {
            0
        };
        if row.value.boot == u64::MAX
            && retained
                .as_ref()
                .filter(|pending| !pending.published)
                .and_then(|pending| {
                    pending
                        .targets
                        .iter()
                        .find(|target| target.board == board.sender_id())
                })
                .is_some_and(|target| {
                    target.kind == RecoveryIntentKind::ReconcileFirst
                        || target.uncertain_first.is_some()
                })
        {
            return Err("Retained FIRST uncertainty cannot regain virgin MAX eligibility");
        }
        let uncertain_first = first_binding
            .as_ref()
            .map(|binding| binding.uncertain.clone())
            .or_else(|| {
                retained
                    .as_ref()
                    .filter(|pending| !pending.published)
                    .and_then(|pending| {
                        pending
                            .targets
                            .iter()
                            .find(|target| target.board == board.sender_id())
                    })
                    .and_then(|target| target.uncertain_first.clone())
            });
        let original_first = first_binding
            .as_ref()
            .map(|binding| binding.original.clone())
            .or_else(|| {
                retained
                    .as_ref()
                    .filter(|pending| !pending.published)
                    .and_then(|pending| {
                        pending
                            .targets
                            .iter()
                            .find(|target| target.board == board.sender_id())
                    })
                    .and_then(|target| target.original_first.clone())
            });
        targets.push(Target {
            board,
            desired,
            operation: if resync_phase.is_some() {
                OP_RESYNC
            } else if request.action == FC_RESET_ACTION
                || hitl_reset_all_fc(&request.action, board, &row.value)
            {
                OP_RESET_ANY
            } else {
                OP_RECOVER
            },
            context: row.value.clone(),
            prepared_query: row.clone(),
            intent: None,
            original_first,
            uncertain_first,
            first_binding,
        });
    }
    // An interrupted operation is never forgotten by choosing a smaller set.
    // A board of it that a fresh verified readback shows healthy (not
    // aborted, Startup or Idle, safe outputs, the same boot and the same or
    // a newer recovery epoch) needs nothing more. Any other board of it that
    // this retry leaves out is carried into the new durable marker unchanged,
    // so the operator can recover the remaining boards one at a time and the
    // station stays closed until the last of them reads back healthy.
    let carried = retained
        .as_ref()
        .filter(|p| !p.published)
        .map_or_else(Vec::new, |pending| {
            pending
                .targets
                .iter()
                .filter(|old| {
                    !targets.iter().any(|new| new.board.sender_id() == old.board)
                        && !BOARDS.iter().enumerate().any(|(at, board)| {
                            // A board this mode does not use is never carried.
                            board.sender_id() == old.board
                                && (!super::super::pending_board_expected(at)
                                    || super::super::pending_target_satisfied(
                                        *board,
                                        old,
                                        inner.values[at].as_ref(),
                                        endpoint_verified(state, *board, &topology),
                                        now,
                                    ))
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        });
    drop(inner);
    if !carried.is_empty() {
        let names = carried
            .iter()
            .map(|t| t.board.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if matches!(
            request.action.as_str(),
            "reset_startup" | "reset_startup_all7"
        ) {
            return Err(intern(format!(
                "Reset all boards cannot leave out {names}: the unfinished recovery still needs them and this reset cannot reach them now. Bring them back on the network and retry, or recover the other boards one at a time with Review recovery."
            )));
        }
        if request.action == "resync" || request.action == FC_RESET_ACTION {
            return Err(intern(format!(
                "Finish the unfinished recovery first: {names} still need Review recovery or Reset all boards."
            )));
        }
        if carried.iter().any(|t| {
            t.kind != RecoveryIntentKind::Normal
                || t.original_first.is_some()
                || t.uncertain_first.is_some()
        }) {
            return Err(intern(format!(
                "{names} still need commissioning from the unfinished recovery. Recover {names} first (Review recovery), then the other boards."
            )));
        }
    }
    let history = state.launch_history.lock().unwrap();
    if !history.recovery_available() {
        return Err(
            "Healthy durable primary journal required; unreadable history cannot be repaired by board recovery",
        );
    }
    let prior_inhibition = history
        .recovery_pending()
        .filter(|marker| !marker.published)
        .map_or(history.automatic_actions_inhibited(), |marker| {
            marker.prior_automatic_actions_inhibited
        });
    let clock = history.snapshot();
    drop(history);
    let id = format!("{:016x}{:016x}", random()?, random()?);
    let names = targets
        .iter()
        .map(|t| t.board.sender_id())
        .collect::<Vec<_>>();
    let commissioning = targets
        .iter()
        .any(|t| t.context.boot == u64::MAX || t.context.result == 7 || t.first_binding.is_some());
    let resync_label = resync_phase.map(phase_label);
    let resync_summary = resync_label.as_ref().zip(names.first()).map(|(label, board)| if resync_phase.is_some_and(|phase| phase <= 1) { format!(
        "Resync {board} to {label}. The board leaves whatever state it is in, including Launch, without an Abort: it stops its own launch sequence, drives its outputs to their safe state, and sets its state machine, phase and recovery epoch to match the station.") } else { format!(
        "Resync {board} to {label}. This sets only the board's state machine, phase and recovery epoch to match the station, and clears a latched board Abort. No outputs move: valves, servos, supplies, igniter and stepper stay exactly as they are and must already read safe. Command any output explicitly afterwards.") });
    let fc_reset_warning = (request.action == FC_RESET_ACTION)
        .then(|| {
            let phase = targets
                .first()
                .and_then(|t| t.context.state)
                .and_then(crate::types::u8_to_flight_state);
            match fc_reset_any_state_policy(
                phase,
                crate::recovery_events::already_deployed(
                    state,
                    crate::recovery_events::Deployment::Drogue,
                ),
            ) {
                FcResetPolicy::Allowed { warning } => warning,
                FcResetPolicy::Refused(reason) => Some(reason),
            }
        })
        .flatten();
    let fc_reset_summary = (request.action == FC_RESET_ACTION).then(|| format!(
        "Reset the flight computer to Startup from {}, without an Abort first. It never fires a pyro and refuses while a pulse is running; its deployment history is kept; a new flight is needed before it deploys automatically again. Other boards and the station's phase are not changed.{}",
        targets.first().and_then(|t| t.context.state).and_then(crate::types::u8_to_flight_state)
            .map_or("its current state", crate::mission_phase::detailed_label),
        fc_reset_warning.as_ref().map_or(String::new(), |w| format!(" {w}"))));
    // HITL Reset all boards with the FC past Startup: say what happens to it.
    let reset_all_fc_summary = targets.iter().find(|t| t.operation == OP_RESET_ANY && request.action != FC_RESET_ACTION).map(|t| format!(
        "Explicit GLOBAL Startup broadcast to ALL boards (best effort). Selected boards are verified. The flight computer is reset from {} with its any-state reset: no Abort first, deployment history kept, refused while a pulse runs. Clock, calibration and network power are preserved. Unselected boards remain unverified.",
        t.context.state.and_then(crate::types::u8_to_flight_state).map_or("its current state", crate::mission_phase::detailed_label)));
    let phrase = if request.action == FC_RESET_ACTION {
        FC_RESET_PHRASE.to_string()
    } else if let (Some(label), Some(board)) = (resync_label.as_ref(), names.first()) {
        format!("RESYNC {board} TO {}", label.to_ascii_uppercase())
    } else {
        format!(
            "{} {}{}",
            if matches!(
                request.action.as_str(),
                "reset_startup" | "reset_startup_all7"
            ) {
                "RESET ALL STARTUP; VERIFY"
            } else {
                "RECOVER"
            },
            if names.is_empty() {
                "NONE".into()
            } else {
                names.join(" ")
            },
            if commissioning { " COMMISSION" } else { "" }
        )
    };
    let context = principal_context(&identity, headers, principal);
    let value = json!({"ticket":id,"backend_instance":hex(&identity),"principal_context":context,"reset_epoch":format!("{:016x}",token.generation),"expires_in_ms":original_query_remaining(&targets,Stamp::now()).as_millis() as u64,"action":request.action,"targets":names,"global_startup_best_effort":matches!(request.action.as_str(),"reset_startup"|"reset_startup_all7"),"required_proof_boards":reset_selection.map(|s|s.required_boards()),"unselected_board_verification":"unverified_best_effort","resync_target_state":resync_phase,"resync_target_label":resync_label,"outputs_unchanged":resync_phase.is_some_and(|phase| phase > 1),"reset_fc_startup_warning":fc_reset_warning,"summary":if let Some(text)=resync_summary.as_deref().or(fc_reset_summary.as_deref()).or(reset_all_fc_summary.as_deref()) {text} else if targets.iter().any(|target| target.first_binding.is_some()) {"Identity reconciliation ONLY for retained uncertain FIRST targets. Other targets will not reset/apply in this attempt. IO cannot clear state; a fresh Query and another distinct human confirmation are required."}else if commissioning{"Explicit commissioning leg; IO is not completion. A separate fresh confirmation is required after provisioning."}else if request.action=="recover_abort" {match targets.first().map(|target|target.board) {Some(Board::FlightComputer)=>"Reset/recover FC to Startup with verified evaluator and safe-output ownership. Preserve deployment history; a separate new flight is required. No MCU reboot or output replay.",Some(Board::RFBoard|Board::PowerBoard|Board::GatewayBoard|Board::DaqBoard)=>"Reset only selected cached application metadata to Startup. No physical recovery, power cycling, acquisition reset, reboot or resync.",_=>"Recover selected AB/VB application state to Idle with verified safe outputs. A completed launch can recover directly; active launch work must finish or be explicitly stopped first. No MCU reboot or physical-position proof."}}else{"Explicit GLOBAL Startup broadcast to ALL boards (best effort). Selected boards are verified; active launch work must finish or be explicitly stopped first. Clock, calibration and network power are preserved. Unselected boards remain unverified."},"confirmation":phrase,"still_unfinished_after":carried.iter().map(|t|t.board.as_str()).collect::<Vec<_>>()});
    let mut control = state.board_recovery.coordinator.0.lock().unwrap();
    if control.shutdown_closed || state.shutdown_requested.load(Ordering::Acquire) {
        return Err("Ground station is shutting down");
    }
    if control
        .operation
        .as_ref()
        .is_some_and(|v| v["completed"] == false)
    {
        return Err("Another recovery owns admission");
    }
    control.ticket = Some(Ticket {
        id,
        principal: context,
        backend: hex(&identity),
        mode: crate::station_mode::local_mode(),
        created: WallInstant::now(),
        boundary: None,
        prior_inhibition,
        token,
        clock,
        action: request.action,
        phrase,
        targets,
        carried,
        reset_selection,
    });
    Ok(value)
}
