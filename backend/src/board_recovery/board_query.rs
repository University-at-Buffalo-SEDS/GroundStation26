//! Operator board queries and the query packet.

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryRequest {
    pub(super) board: String,
}
pub(crate) async fn query(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<QueryRequest>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    if let Err(response) = primary_only() {
        return response;
    }
    let Some(board) = Board::from_sender_id(&request.board).filter(|board| index(*board).is_some())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "Select one known board.",
        );
    };
    operator_board_query(&state, board).await
}
/// The operator's Query. A router worker mid-pass holds the SDK core for
/// moments at a time; that offer was never admitted (no nonce, no budget
/// spent), so it is retried briefly instead of refusing the operator. Every
/// other answer, including query_pending and owner refusals, returns at once.
pub(crate) async fn operator_board_query(state: &Arc<AppState>, board: Board) -> Response {
    crate::core_busy::retry(
        || {
            let response = request_board_query(state, board);
            if response
                .extensions()
                .get::<QueryAdmissionCoreBusy>()
                .is_some()
            {
                Err(response)
            } else {
                Ok(response)
            }
        },
        |_| true,
    )
    .await
    .unwrap_or_else(|response| response)
}
/// Internal read-only collection shares EXACT HTTP nonce/correlation/budget rules.
/// It cannot emit RECOVER, change board state or bypass primary identity checks.
// Private admission detail for the pre-confirmation read-only coordinator.
// HTTP clients retain the existing error status/body.
#[derive(Clone, Copy)]
pub(super) struct QueryAdmissionCoreBusy;
pub(super) fn rejected_query_offer(reason: sedsnet::TelemetryError) -> Response {
    let mut response = error(
        StatusCode::SERVICE_UNAVAILABLE,
        "queue_rejected",
        "SDK did not accept query ownership.",
    );
    if matches!(reason, sedsnet::TelemetryError::Io("router core busy")) {
        response.extensions_mut().insert(QueryAdmissionCoreBusy);
    }
    response
}
pub(crate) fn request_board_query(state: &Arc<AppState>, board: Board) -> Response {
    send_board_query(state, board, QueryMode::Background)
}
/// Leaves an unanswered background query outstanding for `board`, so the
/// next background query is refused as still pending.
#[cfg(test)]
pub(crate) fn hold_unanswered_query_for_test(state: &AppState, board: Board) {
    let at = index(board).unwrap();
    state.board_recovery.inner.lock().unwrap().queries[at] = Some(Query {
        abort_revision: 0,
        nonce: 1,
        sent: Stamp::now(),
        received: false,
    });
}
/// A fresh query even while an older one is unanswered; the older query's
/// reply still counts. Used for prompt Abort readback (`abort_confirm`).
pub(super) fn requery_board_query(state: &Arc<AppState>, board: Board) -> Response {
    send_board_query(state, board, QueryMode::Requery)
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QueryMode {
    /// Refused while an earlier query is still waiting for its reply.
    Background,
    /// Replaces a waiting query, which stays acceptable as `previous`.
    Requery,
    /// Replaces a waiting query, whose reply is then rejected.
    Prepare,
}
/// PREPARE's own dedicated query. It replaces an outstanding read-only query
/// at once with a distinct nonce; that query's reply then no longer matches
/// and is rejected, so it can never serve as the preparation's proof.
pub(super) fn prepare_board_query(state: &Arc<AppState>, board: Board) -> Response {
    send_board_query(state, board, QueryMode::Prepare)
}
pub(super) fn send_board_query(state: &Arc<AppState>, board: Board, mode: QueryMode) -> Response {
    if let Err(response) = primary_only() {
        return response;
    }
    if index(board).is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "Select one known board",
        );
    }
    let Some(identity) = state.board_recovery.identity else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "identity_unavailable",
            "Backend recovery identity unavailable.",
        );
    };
    let Some(router) = state.topology_router.get() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "router_unavailable",
            "Telemetry router unavailable.",
        );
    };
    if router.sender().as_ref() != "GS" {
        return error(
            StatusCode::CONFLICT,
            "primary_required",
            "Recovery router identity is not the primary GS.",
        );
    }
    if !endpoint_verified(state, board, &router.export_topology()) {
        return error(
            StatusCode::CONFLICT,
            "endpoint_unverified",
            "Dedicated board endpoint not verified; legacy command endpoints are never probed.",
        );
    }
    let mut bytes = [0; 8];
    if SystemRandom::new().fill(&mut bytes).is_err() || bytes == [0; 8] {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "entropy_unavailable",
            "Query nonce unavailable.",
        );
    }
    let nonce = u64::from_le_bytes(bytes);
    let abort_revision = state.board_abort.query_revision(board);
    let at = index(board).unwrap();
    let now = Stamp::now();
    let mut wire = [0; 32];
    wire[0] = 1;
    wire[4..12].copy_from_slice(&bytes);
    wire[24..32].copy_from_slice(&issuer(&identity).to_le_bytes());
    // QUERY remains inspectable before network UTC synchronization. RECOVER
    // must use required_control_network_utc_ms; this fallback is read-only only.
    let packet = match Packet::new(
        crate::telemetry_schema::data_type(QUERY_TYPE),
        &[crate::telemetry_schema::endpoint(endpoint(board))],
        &router.sender(),
        crate::system_clock::control_packet_timestamp_ms(router),
        Arc::from(wire),
    ) {
        Ok(packet) => packet,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "packet_rejected",
                "Query packet preparation failed.",
            );
        }
    };
    // Packet/clock/topology preparation stays outside the confirmation owner.
    // Only correlation mutation and the nonblocking SDK offer share its gate.
    coordinator::admit_external_query(state, || {
    let mut inner = state.board_recovery.inner.lock().unwrap();
    if inner.queries[at]
        .as_ref()
        .is_some_and(|query| query.nonce == nonce)
        || inner.values[at]
            .as_ref()
            .is_some_and(|row| row.value.nonce == nonce)
    {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "entropy_duplicate",
            "Query nonce duplicated its live context; no request was queued.",
        );
    }
    if mode == QueryMode::Background && inner.queries[at].as_ref().is_some_and(|query| {
        !query.received
            && now
                .checked_duration_since(query.sent)
                .is_some_and(|age| age <= query_retry())
    }) {
        return error(
            StatusCode::CONFLICT,
            "query_pending",
            "This board already has an outstanding query; no duplicate request was queued.",
        );
    }
    // Install correlation before SDK queue admission. tx_queue never invokes callbacks.
    let previous = inner.queries[at].take();
    inner.queries[at] = Some(Query {
        abort_revision,
        nonce,
        sent: now,
        received: false,
    });
    let packet_id = packet.packet_id();
    if let Err(reason) = router.try_tx_queue(packet) {
        inner.queries[at] = previous;
        return rejected_query_offer(reason);
    }
    inner.query_packets[at] = Some((nonce, packet_id));
    // A recovery PREPARE wants its own reply only; a re-query keeps the
    // superseded unanswered one acceptable.
    inner.previous[at] = if mode == QueryMode::Prepare { None } else {
        previous.filter(|query| !query.received
            && now.checked_duration_since(query.sent).is_some_and(|age| age <= QUERY_TTL))
    };
    drop(inner);
    Json(json!({"accepted":true,"operation":null,"message":"Query admitted to SDK; fresh board readback is still required."})).into_response()
    }).unwrap_or_else(||error(StatusCode::CONFLICT,"query_recovery_owned",
        "An immutable recovery operation owns this board query; wait for its terminal result."))
}
/// Seal new recovery proposals/confirmation atomically before extracting its
/// cancellation-independent owner. Main must await outside coordinator locks.
pub(crate) fn seal_shutdown_and_take_owner(
    state: &AppState,
) -> Option<tokio::task::JoinHandle<()>> {
    state
        .board_recovery
        .coordinator
        .seal_shutdown_and_take_owner()
}
pub(crate) fn shutdown_clean_eligible(state: &AppState) -> bool {
    state.board_recovery.coordinator.shutdown_clean_eligible()
}
/// The SDK packet carrying the recovery query `nonce` to `board`, if it is
/// that board's current query.
pub(crate) fn query_packet(state: &AppState, board: Board, nonce: u64) -> Option<u64> {
    let inner = state.board_recovery.inner.lock().unwrap();
    inner.query_packets[index(board)?]
        .filter(|(n, _)| *n == nonce)
        .map(|(_, id)| id)
}
pub(crate) fn note_query_packet(state: &AppState, board: Board, nonce: u64, packet_id: u64) {
    if let Some(at) = index(board) {
        state.board_recovery.inner.lock().unwrap().query_packets[at] = Some((nonce, packet_id));
    }
}
/// Read-only test observation of the actual production nonce/correlation owner.
#[cfg(test)]
pub(crate) fn query_nonce_for_test(state: &AppState, board: Board) -> Option<u64> {
    state.board_recovery.inner.lock().unwrap().queries[index(board)?]
        .as_ref()
        .map(|query| query.nonce)
}
#[cfg(test)]
pub(crate) fn query_reply_current_for_test(state: &AppState, board: Board, nonce: u64) -> bool {
    let Some(at) = index(board) else {
        return false;
    };
    let inner = state.board_recovery.inner.lock().unwrap();
    let (Some(query), Some(row)) = (&inner.queries[at], &inner.values[at]) else {
        return false;
    };
    query.nonce == nonce
        && query.received
        && row.value.nonce == nonce
        && row.value.result == 0
        && row.fresh(Stamp::now())
}
