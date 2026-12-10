//! Dedicated board queries, final-proof queries and the board exchange.

use super::*;

pub(super) const DEDICATED_QUERY_TIMEOUT: &str =
    "Dedicated query timed out; SDK ACK is not readback";
/// Asks of one read-only recovery query within its window (the first and up
/// to three more after the SDK dropped one without a reply).
pub(super) const QUERY_ASKS: usize = 4;
/// After the SDK stops holding a query (its receipt came, or it ran out of
/// retries, or it was cancelled), the reply gets this long before the query
/// counts as dropped.
pub(super) const QUERY_REPLY_GRACE: Duration = Duration::from_millis(1500);
/// A query never seen in the SDK's pending rows may still wait in its TX
/// queue for this long.
pub(super) const QUERY_UNSEEN: Duration = Duration::from_secs(3);
/// Whether the SDK dropped a read-only recovery query without a reply.
/// BOARD_RECOVERY_REQUEST is one Ordered stream: when the query at its head
/// (often an AV-bay board's, its ACKs lost on the radio) runs out of retries,
/// the SDK cancels every query queued behind it, the umbilical boards'
/// included (pair-dev/pair-all: every failed Reset all). Waiting out the
/// whole window for a reply that cannot come failed the recovery.
pub(super) struct QueryWatch {
    pub(super) sent: WallInstant,
    pub(super) checked: Option<WallInstant>,
    pub(super) seen: bool,
    pub(super) gone: Option<WallInstant>,
}
impl QueryWatch {
    pub(super) fn new() -> Self {
        Self {
            sent: WallInstant::now(),
            checked: None,
            seen: false,
            gone: None,
        }
    }
    pub(super) fn dropped(&mut self, state: &AppState, board: Board, nonce: u64) -> bool {
        let now = WallInstant::now();
        if self
            .checked
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(100))
        {
            return false;
        }
        self.checked = Some(now);
        let (Some(router), Some(id)) = (
            state.topology_router.get(),
            super::super::query_packet(state, board, nonce),
        ) else {
            return false;
        };
        let pending = router
            .export_reliable_pending_stats()
            .iter()
            .any(|row| row.packet_id == id);
        query_dropped(self, pending, now)
    }
}
/// The decision, apart from the SDK: pending holds the query; a query never
/// seen pending gets QUERY_UNSEEN to be dispatched; one no longer pending
/// gets QUERY_REPLY_GRACE for its reply.
pub(super) fn query_dropped(watch: &mut QueryWatch, pending: bool, now: WallInstant) -> bool {
    if pending {
        watch.seen = true;
        watch.gone = None;
        return false;
    }
    if !watch.seen && now.duration_since(watch.sent) < network_wait(QUERY_UNSEEN) {
        return false;
    }
    let gone = *watch.gone.get_or_insert(now);
    now.duration_since(gone) >= network_wait(QUERY_REPLY_GRACE)
}
/// Owners `advance_verified_recovery` only try-locks, refusing before any
/// change when one is held for a moment (a tare sample, a journal write).
pub(super) const ADVANCE_BUSY: [&str; 2] = ["Tare capture/commit is busy", "Clock journal busy"];
/// How long a recovery waits out such an owner before it refuses.
pub(super) const ADVANCE_BUSY_WAIT: Duration = Duration::from_millis(500);
/// `advance_verified_recovery`, waiting out an owner that is busy for a
/// moment instead of failing the whole recovery (G-relaycut: "Tare
/// capture/commit is busy" refused two recoveries). Each attempt takes and
/// drops the dispatch gate itself; nothing is held while waiting. An owner
/// that stays busy ends in a clear refusal, before anything was sent.
pub(super) async fn advance_verified_recovery_waiting(
    state: &Arc<AppState>,
    token: Token,
    fence: &crate::launch_history::RecoveryFence,
) -> Result<u64, &'static str> {
    let start = WallInstant::now();
    loop {
        match crate::gse::reset_generation::advance_verified_recovery(state, token, fence) {
            Err(busy) if ADVANCE_BUSY.contains(&busy) => {
                if start.elapsed() >= ADVANCE_BUSY_WAIT {
                    return Err(intern(format!(
                        "{busy} for {} ms; no board was sent anything. Run it again.",
                        ADVANCE_BUSY_WAIT.as_millis()
                    )));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            other => return other,
        }
    }
}
/// Test override (ms) for how long a dedicated query waits for its reply.
#[cfg(test)]
pub(super) static DEDICATED_QUERY_WAIT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
pub(super) fn dedicated_query_wait() -> Duration {
    #[cfg(test)]
    {
        let ms = DEDICATED_QUERY_WAIT_MS.load(Ordering::Relaxed);
        if ms != 0 {
            return Duration::from_millis(ms);
        }
    }
    network_wait(QUERY_TTL)
}
/// Dedicated queries a board's post-apply proof may take. A reply lost over
/// the radio would otherwise fail a recovery every board already applied.
pub(super) const FINAL_PROOF_ATTEMPTS: usize = 3;
/// A final proof with less than a fifth of READBACK_TTL left (3 s) is asked
/// again before finalization.
pub(super) fn final_proof_margin() -> Duration {
    readback_ttl() / 5
}
/// A board's final proof readback after it applied the request: a fresh
/// dedicated query, asked again (each time with a new nonce) when one gets no
/// reply, up to FINAL_PROOF_ATTEMPTS. Any other failure ends it at once. If
/// every attempt times out, the reason names the board and says the request
/// was applied but is not yet proven.
pub(super) async fn final_proof_query(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    token: Token,
    board: Board,
    router: &Arc<sedsnet::router::Router>,
    applied: &str,
) -> Result<Observation, &'static str> {
    for attempt in 1..=FINAL_PROOF_ATTEMPTS {
        if attempt > 1 {
            state.board_recovery.coordinator.note_progress(format!(
                "Waiting for {} proof (query {attempt} of {FINAL_PROOF_ATTEMPTS})",
                board.sender_id()
            ));
        }
        match fresh_query(state, headers, ticket, token, board, router).await {
            Err(DEDICATED_QUERY_TIMEOUT) if attempt < FINAL_PROOF_ATTEMPTS => {
                log::warn!(
                    "{} final proof query {attempt} got no reply; asking again",
                    board.sender_id()
                );
            }
            Err(DEDICATED_QUERY_TIMEOUT) => {
                let name = board.sender_id();
                return Err(intern(format!(
                    "{name} applied the {applied}, but its proving readback got no reply to {FINAL_PROOF_ATTEMPTS} queries, so it is not yet proven. Query {name}, then run it again."
                )));
            }
            other => return other,
        }
    }
    unreachable!("the last attempt always returns")
}
pub(super) async fn fresh_query(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    token: Token,
    board: Board,
    router: &Arc<sedsnet::router::Router>,
) -> Result<Observation, &'static str> {
    authorize(state, headers, ticket).await?;
    if !endpoint_verified(state, board, &router.export_topology()) {
        return Err("Dedicated hardened endpoint disappeared");
    }
    let start = WallInstant::now();
    let mut asks = 0usize;
    'ask: loop {
        asks += 1;
        let nonce = random()?;
        let now = Stamp::now();
        let mut wire = [0u8; 32];
        wire[0] = 1;
        wire[4..12].copy_from_slice(&nonce.to_le_bytes());
        wire[24..32]
            .copy_from_slice(&issuer(&state.board_recovery.identity.unwrap()).to_le_bytes());
        let packet = Packet::new(
            crate::telemetry_schema::data_type(QUERY_TYPE),
            &[crate::telemetry_schema::endpoint(endpoint(board))],
            &router.sender(),
            crate::system_clock::required_control_network_utc_ms(router)
                .map_err(|_| "Network UTC unavailable")?,
            Arc::from(wire),
        )
        .map_err(|_| "Query packet rejected")?;
        let packet_id = packet.packet_id();
        state.board_recovery.coordinator.expected(board, nonce);
        {
            let mut inner = state.board_recovery.inner.lock().unwrap();
            inner.queries[index(board).unwrap()] = Some(Query {
                abort_revision: state.board_abort.query_revision(board),
                nonce,
                sent: now,
                received: false,
            });
            // A recovery's own query never accepts an older reply in its place.
            inner.previous[index(board).unwrap()] = None;
        }
        send(state, headers, ticket, router, token, packet, || {
            Stamp::now()
                .checked_duration_since(now)
                .filter(|age| *age <= QUERY_TTL)
                .map(|_| ())
                .ok_or("Original dedicated query expired before SDK ownership")
        })
        .await?;
        super::super::note_query_packet(state, board, nonce, packet_id);
        let mut watch = QueryWatch::new();
        loop {
            if crate::gse::with_closed_operator_queue(state, token, || ()).is_none() {
                return Err("Stop superseded dedicated query");
            }
            if let Some(packet) = state.board_recovery.coordinator.pop(board) {
                let row = Readback::decode(packet.payload()).ok_or("Malformed query reply")?;
                if row.issuer != issuer(&state.board_recovery.identity.unwrap()) {
                    return Err("Query issuer changed");
                }
                let observation = Observation {
                    value: row,
                    received: Stamp::now(),
                    observed_after: now,
                };
                if !observation.fresh(Stamp::now()) {
                    return Err("Dedicated query exceeded actual readback freshness");
                }
                return Ok(observation);
            }
            if start.elapsed() > dedicated_query_wait() {
                return Err(DEDICATED_QUERY_TIMEOUT);
            }
            // Dropped by the SDK without a reply: ask again (read-only) within
            // the same wait instead of waiting it out.
            if asks < QUERY_ASKS && watch.dropped(state, board, nonce) {
                log::warn!(
                    "{} dedicated query dropped without a reply; asking again ({} of {QUERY_ASKS})",
                    board.sender_id(),
                    asks + 1
                );
                continue 'ask;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
pub(super) enum BoardResult {
    Applied(Readback),
    Io(Readback),
}
/// One target's whole exchange: its own original PREPARE query (or a fresh
/// dedicated query for commissioning), the context check, then the request.
pub(super) async fn exchange_target(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    token: Token,
    target: &Target,
    router: Arc<sedsnet::router::Router>,
) -> Result<BoardResult, &'static str> {
    // NORMAL completion is armed by the dedicated PREPARE query A.
    // CONFIRM seals immutable source B>A. A new QUERY C after confirmation
    // would overwrite that proof and make B<C permanently stale on-device.
    // Do not renew the original observation or confirmation clock after IO.
    let query = if let Some(original) = normal_pre_exchange_query(target, Stamp::now())? {
        original
    } else {
        fresh_query(state, headers, ticket, token, target.board, &router).await?
    };
    if !context_same(&target.context, &query.value) {
        return Err("Fresh query differs from immutable board confirmation context");
    }
    exchange(state, headers, ticket, token, target, &query, router).await
}
pub(super) async fn exchange(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    token: Token,
    target: &Target,
    row: &Observation,
    router: Arc<sedsnet::router::Router>,
) -> Result<BoardResult, &'static str> {
    use super::super::exchange::{Exchange, Outcome};
    let intent = target
        .intent
        .as_ref()
        .ok_or("Sealed durable request missing")?;
    let boundary = ticket.boundary.ok_or("Confirm boundary unavailable")?;
    let mut exchange = if let Some(binding) = &target.first_binding {
        Exchange::prepare_first_reconciliation_at(
            target.board,
            row,
            intent.nonce(),
            target.desired,
            Stamp::now(),
            router.clone(),
            boundary,
            binding,
        )?
    } else {
        Exchange::prepare_operation_at(
            target.board,
            row,
            intent.nonce(),
            target.operation,
            target.desired,
            Stamp::now(),
            router.clone(),
            boundary,
        )?
    };
    if exchange.packet(Stamp::now())?.payload() != intent.body
        || exchange.packet(Stamp::now())?.timestamp() != intent.source_utc_ms
        || exchange.packet(Stamp::now())?.time_epoch() != intent.source_epoch
    {
        return Err("Prepared SDK request differs from sealed durable intent");
    }
    state.board_recovery.note_apply_requested(target.board);
    state
        .board_recovery
        .coordinator
        .expected(target.board, exchange.nonce);
    state.board_recovery.coordinator.note_request(
        target.board,
        exchange.nonce,
        row.value.boot,
        row.value.epoch,
    );
    authorize(state, headers, ticket).await?;
    send(
        state,
        headers,
        ticket,
        &router,
        token,
        exchange.packet(Stamp::now())?.clone(),
        || {
            if !row.fresh(Stamp::now()) {
                return Err("Original preparation query expired before SDK admission");
            }
            exchange.packet(Stamp::now()).map(|_| ())
        },
    )
    .await?;
    let mut next_poll = WallInstant::now() + network_wait(POLL);
    loop {
        if crate::gse::with_closed_operator_queue(state, token, || ()).is_none() {
            return Err("Stop superseded board recovery");
        }
        while let Some(packet) = state.board_recovery.coordinator.pop(target.board) {
            match exchange.observe(&packet, Stamp::now())? {
                Outcome::Pending => (),
                Outcome::Applied => {
                    return Readback::decode(packet.payload())
                        .map(BoardResult::Applied)
                        .ok_or("Malformed terminal reply");
                }
                Outcome::Rejected(7) => {
                    return Readback::decode(packet.payload())
                        .map(BoardResult::Io)
                        .ok_or("Malformed commissioning IO reply");
                }
                Outcome::Rejected(code) => {
                    log::warn!(
                        "{:?} rejected recovery with board result {code}",
                        target.board
                    );
                    return Err(match code {
                        2 => {
                            "Board rejected recovery as UNSUPPORTED (2); this board was not reset."
                        }
                        3 => {
                            "Board rejected recovery as UNAUTHORIZED (3); this board was not reset."
                        }
                        4 => {
                            "Board rejected recovery as STALE (4): it holds no fresh recorded Query for this request (check board network time sync), or a launch owner is still active. This board was not reset."
                        }
                        5 => {
                            "Board rejected recovery as UNSAFE (5); outputs or owner not stopped. This board was not reset."
                        }
                        6 => {
                            "Board rejected recovery as INVALID (6); request did not match its recorded recovery. This board was not reset."
                        }
                        _ => {
                            "Board rejected recovery with an unknown result; this board was not reset."
                        }
                    });
                }
            }
        }
        exchange.packet(Stamp::now())?;
        if WallInstant::now() >= next_poll {
            // One RECOVER copy in the SDK at a time: a poll queued behind a
            // copy still pending in the one Ordered stream cannot overtake it,
            // and every copy left there keeps going on air after an Abort ends
            // this loop (the SDK cannot cancel one packet).
            if !recover_copy_pending(&router, &exchange) {
                authorize(state, headers, ticket).await?;
                let packet = exchange.poll_packet(Stamp::now())?;
                send(state, headers, ticket, &router, token, packet, || {
                    exchange.packet(Stamp::now()).map(|_| ())
                })
                .await?;
            }
            next_poll = WallInstant::now() + network_wait(POLL);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
