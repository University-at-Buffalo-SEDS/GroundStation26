//! Observing board readbacks, Abort pushes and status, and manual-UTC proofs.

use super::*;

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
pub(super) fn issuer(identity: &[u8; 16]) -> u64 {
    u64::from_le_bytes(identity[..8].try_into().unwrap())
}
pub(super) fn endpoint_verified(
    state: &AppState,
    board: Board,
    topology: &sedsnet::discovery::TopologySnapshot,
) -> bool {
    endpoint_advertisement_age(state, board, topology).is_some_and(|age| age <= 12_000)
}
/// Age of the newest matching identity/endpoint advertisement. Discovery
/// refresh may use this before expiry; it never grants command authority.
pub(crate) fn endpoint_advertisement_age(
    state: &AppState,
    board: Board,
    topology: &sedsnet::discovery::TopologySnapshot,
) -> Option<u64> {
    let expected = crate::telemetry_schema::endpoint(endpoint(board));
    topology
        .routes
        .iter()
        .flat_map(|route| {
            route
                .announcers
                .iter()
                .filter(move |peer| {
                    (state.board_from_network_sender(&peer.sender_id) == Some(board)
                        && peer.reachable_endpoints.contains(&expected))
                        || peer.routers.iter().any(|node| {
                            state.board_from_network_sender(&node.sender_id) == Some(board)
                                && node.reachable_endpoints.contains(&expected)
                        })
                })
                .map(move |peer| route.age_ms.max(peer.age_ms))
        })
        .min()
}
/// An unsolicited status a board sends once when it latches an Abort (nonce
/// 0, Abort-latched flag set). It does not wait on the station's query
/// stream, so the station sees an umbilical board's Abort within
/// milliseconds even while an AV-bay query holds BOARD_RECOVERY_REQUEST.
/// It can only raise that board's Abort: it never becomes a readback, never
/// counts as launch or ignition proof, and never clears anything. A forged or
/// replayed push can at worst show a false Abort (the safe direction), so it
/// needs no query issuer (0 before the board's first query) and no fresh
/// topology route: its sender must resolve to that board. Within one boot generation, a push is
/// taken only if it is later by (abort epoch, uptime) than the last push
/// taken and not earlier than the board's latest readback, so a replay is
/// ignored even on a board whose epoch does not advance on every latch.
pub(super) fn observe_abort_push(
    state: &AppState,
    board: Board,
    push: Readback,
) -> Result<(), &'static str> {
    if push.flags & 1 == 0 {
        return Err("Abort push without the Abort-latched flag (ignored)");
    }
    // The sender already resolved to this board (observe: compact identity).
    // A fresh topology route is not required: after a cut longer than the
    // route TTL the station re-learns the AV bay seconds after its boards push
    // (R3-C: PB's push 110 ms after the Abort was dropped and PB shown 7.5 s
    // later). A push only ever raises the Abort, the safe direction.
    let verified = state
        .topology_router
        .get()
        .is_some_and(|router| endpoint_verified(state, board, &router.export_topology()));
    if !verified {
        log::info!(
            "{} Abort push taken before its topology route is fresh",
            board.sender_id()
        );
    }
    let at = index(board).unwrap();
    {
        let mut inner = state.board_recovery.inner.lock().unwrap();
        let order = (push.epoch, push.uptime);
        let replay = inner.pushed[at]
            .is_some_and(|(boot, epoch, uptime)| boot == push.boot && order <= (epoch, uptime))
            || inner.values[at].as_ref().is_some_and(|row| {
                row.value.boot == push.boot && order < (row.value.epoch, row.value.uptime)
            });
        if replay {
            return Err("Replayed Abort push for an epoch already seen (ignored)");
        }
        inner.pushed[at] = Some((push.boot, push.epoch, push.uptime));
    }
    log::warn!(
        "{} pushed its Abort latch (epoch {})",
        board.sender_id(),
        push.epoch
    );
    state.board_abort.observe_abort(
        board,
        std::time::Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    crate::abort_progress::note_acknowledged(state, board);
    Ok(())
}
/// Whether a status reads the Abort: the latch flag, or the Aborted state
/// (RF and PB report the Abort they take from FLIGHT_STATE as their state).
fn reads_aborted(value: &Readback) -> bool {
    value.flags & 1 != 0 || value.state == Some(crate::types::FlightState::Aborted as u8)
}
/// A board's Abort push that echoes the stamp of one of the current operator
/// Abort's Aborted FLIGHT_STATE writes as its nonce (`abort_progress::note_token`): the board
/// latched this Abort. It confirms the Abort for that board (abort_progress)
/// and raises its Abort like a plain push. It is never a query readback: it
/// proves no launch, ignition or recovery state and clears nothing.
fn observe_abort_report(
    state: &AppState,
    board: Board,
    report: Readback,
) -> Result<(), &'static str> {
    log::warn!(
        "{} confirmed this Abort (its push echoes the Abort's stamp, epoch {})",
        board.sender_id(),
        report.epoch
    );
    state.board_abort.observe_abort(
        board,
        std::time::Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    crate::abort_progress::note_confirmed(state, board, false);
    Ok(())
}
/// Called directly at SDK ingress, before DB/GSE work. Normal-runtime time is
/// RAM-only; an explicit simulation uses the router's existing model clock.
pub(crate) fn observe(state: &AppState, packet: &Packet) -> Result<(), &'static str> {
    let board = state
        .board_from_network_sender(packet.sender())
        .ok_or("Unknown recovery status sender")?;
    let at = index(board).ok_or("Host is not a board recovery target")?;
    if packet.data_type() != crate::telemetry_schema::data_type(STATUS_TYPE)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return Err("Wrong recovery status destination");
    }
    if let Some(push) = Readback::decode_wire(packet.payload()) {
        if push.nonce == 0 {
            return observe_abort_push(state, board, push);
        }
        if reads_aborted(&push) && crate::abort_progress::is_token(push.nonce) {
            return observe_abort_report(state, board, push);
        }
        // The coordinator's inbox already has it (`retain_status`).
        if state
            .board_recovery
            .coordinator
            .is_own_progress(board, &push)
        {
            return Ok(());
        }
        // A stamped push of another Abort (an earlier press, or a stamp this
        // station never wrote) answers no query: it still shows the latch,
        // as a plain push does, and confirms nothing.
        let asked = {
            let inner = state.board_recovery.inner.lock().unwrap();
            [&inner.queries[at], &inner.previous[at]]
                .into_iter()
                .any(|query| {
                    query
                        .as_ref()
                        .is_some_and(|query| query.nonce == push.nonce)
                })
        };
        if push.flags & 1 != 0 && !asked {
            return observe_abort_push(state, board, push);
        }
    }
    let value = Readback::decode(packet.payload()).ok_or("Malformed recovery status")?;
    if value.flags & 0x40 != 0
        && !matches!(
            board,
            Board::ActuatorBoard | Board::ValveBoard | Board::FlightComputer
        )
    {
        return Err("Metadata node advertised physical manual Stop capability");
    }
    if value.flags & RESYNC_IMPLEMENTATION != 0
        && !resync_board(board)
        && board != Board::FlightComputer
    {
        return Err("Board advertised Resync without a resync owner");
    }

    let id = state
        .board_recovery
        .identity
        .ok_or("Backend recovery identity unavailable")?;
    if value.issuer != issuer(&id) {
        return Err("Recovery issuer context changed");
    }
    let now = Stamp::now();
    let mut inner = state.board_recovery.inner.lock().unwrap();
    let live = |query: &Query| {
        query.nonce == value.nonce
            && now
                .checked_duration_since(query.sent)
                .is_some_and(|age| age <= QUERY_TTL)
    };
    let current_matches = inner.queries[at].as_ref().is_some_and(live);
    // The reply to the query a re-query superseded still counts while the
    // current query is unanswered: same issuer, its own nonce and its own
    // (older) send time, so it never claims fresher state than it carries.
    let previous_matches = !current_matches
        && inner.queries[at]
            .as_ref()
            .is_some_and(|query| !query.received)
        && inner.previous[at].as_ref().is_some_and(live);
    if inner.queries[at].is_none() {
        return Err("Unsolicited recovery status");
    }
    if !current_matches && !previous_matches {
        return Err(
            "Ignored a late reply to an expired or superseded board query (harmless). Query the board again, or open Review recovery, which takes its own fresh query.",
        );
    }
    let received = if previous_matches {
        &inner.previous
    } else {
        &inner.queries
    }[at]
        .as_ref()
        .unwrap()
        .received;
    if received {
        return Ok(());
    } // Duplicate replies do not slide freshness.
    // PENDING is an interim wire result, not a completed correlated query.
    // Preserve the last confirmed presentation but never renew its proof age.
    if value.result == 1 {
        if inner.values[at]
            .as_ref()
            .is_some_and(|old| old.value.boot != value.boot || old.value.epoch != value.epoch)
        {
            inner.values[at] = None;
        }
        return Ok(());
    }
    let query = if previous_matches {
        &mut inner.previous
    } else {
        &mut inner.queries
    }[at]
        .as_mut()
        .unwrap();
    query.received = true;
    let observed_after = query.sent;
    let abort_revision = query.abort_revision;
    let accepted = value.clone();
    // A reply to a query sent after the operator Abort that reads it confirms
    // the Abort for this board (abort_progress).
    let query_age_ms = now
        .checked_duration_since(observed_after)
        .map_or(0, |age| age.as_millis().min(u64::MAX as u128) as u64);
    let confirms = reads_aborted(&value)
        && crate::abort_progress::press_ms().is_some_and(|press| {
            crate::telemetry_task::get_current_timestamp_ms().saturating_sub(query_age_ms) >= press
        });
    if reads_aborted(&value) {
        log::info!(
            "{} read back its Abort latch ({query_age_ms} ms after the query)",
            board.sender_id(),
        );
    }
    inner.values[at] = Some(Observation {
        value,
        received: now,
        observed_after,
    });
    drop(inner);
    if confirms {
        crate::abort_progress::note_confirmed(state, board, true);
    }
    // The FC's readback carries its detailed phase (Ascent..Recovery): the
    // only place the GS learns it under the state-split contract.
    if board == Board::FlightComputer
        && let Some(phase) = accepted.state
    {
        crate::fc_phase::observe(
            state,
            phase,
            crate::fc_phase::Source::FcStateReport,
            crate::telemetry_task::get_current_timestamp_ms() as i64,
        );
    }
    state.board_abort.observe_status(
        board,
        accepted.boot,
        accepted.epoch,
        accepted.nonce,
        accepted.state,
        accepted.flags & 1 != 0,
        accepted.result == 0
            && accepted.flags & 0x0c == 0x0c
            && query_domain_consistent(board, &accepted),
        observed_after.wall,
        abort_revision,
        now.wall,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    Ok(())
}
/// Last board-reported output registers for presentation only. No lease or
/// command capability is granted by connectivity or this retained readback.
pub(crate) fn sequence_board_display(
    state: &AppState,
) -> std::collections::BTreeMap<String, crate::sequence_progress_service::BoardDisplay> {
    let health = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(WallInstant::now(), crate::runtime_mode::is_test_fire());
    let now = Stamp::now();
    let inner = state.board_recovery.inner.lock().unwrap();
    [Board::ActuatorBoard, Board::ValveBoard]
        .into_iter()
        .map(|board| {
            let connected = health
                .iter()
                .any(|row| row.sender_id == board.sender_id() && row.healthy);
            let value = inner.values[index(board).unwrap()]
                .as_ref()
                .map(|row| &row.value)
                .filter(|row| {
                    connected
                        && row.result == 0
                        && row.boot != 0
                        && row.boot != u64::MAX
                        && row.epoch != 0
                        && row.state.is_some()
                        && row.flags & OUTPUTS_VALID != 0
                        && query_domain_consistent(board, row)
                });
            (
                board.sender_id().to_owned(),
                crate::sequence_progress_service::BoardDisplay {
                    connected,
                    known: value.is_some(),
                    boot: value.map(|row| format!("{:016x}", row.boot)),
                    epoch: value.map(|row| row.epoch),
                    outputs: value.map(|row| row.outputs),
                    outputs_age_ms: value
                        .and_then(|_| inner.values[index(board).unwrap()].as_ref())
                        .map(|row| row.age(now).as_millis().min(u64::MAX as u128) as u64),
                },
            )
        })
        .collect()
}
/// A semantic rejection is not application confirmation. ACK/drop data status
/// instead of trapping later valid ordered replies behind an obsolete context.
pub(crate) fn receive_status(state: &AppState, packet: &Packet) {
    coordinator::retain_status(state, packet);
    if let Err(reason) = observe(state, packet) {
        if let Some(board) = state.board_from_network_sender(packet.sender())
            && matches!(
                board,
                Board::FlightComputer | Board::PowerBoard | Board::RFBoard
            )
        {
            log::info!("{} status not taken: {reason}", board.sender_id());
        }
        let mut inner = state.board_recovery.inner.lock().unwrap();
        inner.rejected_statuses = inner.rejected_statuses.saturating_add(1);
        inner.last_rejection = Some(reason);
    } else {
        state.board_recovery.manual_utc.wake.notify_one();
    }
}
pub(crate) fn manual_utc_proof(
    state: &AppState,
    key: crate::launch_history::ManualUtcKey,
) -> Option<[u64; 3]> {
    let (model_ms, _) = crate::cached_simulation_clock_sample()?;
    let now = Stamp {
        wall: WallInstant::now(),
        model_ms,
    };
    let inner = state.board_recovery.inner.try_lock().ok()?;
    let identity = state.board_recovery.identity?;
    let mut nonces = [0; 3];
    for (i, board) in [
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::FlightComputer,
    ]
    .into_iter()
    .enumerate()
    {
        let at = index(board)?;
        let row = inner.values[at].as_ref()?;
        let query = inner.queries[at].as_ref()?;
        if !query.received
            || query.nonce != row.value.nonce
            || !row.fresh(now)
            || row.value.issuer != issuer(&identity)
            || row.value.result != 0
            || row.value.flags & 0x64 != 0x64
            || row.value.boot != key.boots[i]
            || row.value.epoch < key.epochs[i]
            || !query_domain_consistent(board, &row.value)
        {
            return None;
        }
        nonces[i] = query.nonce;
    }
    Some(nonces)
}
pub(crate) fn manual_utc_endpoints(state: &AppState, router: &sedsnet::router::Router) -> bool {
    let topology = router.export_topology();
    [
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::FlightComputer,
    ]
    .into_iter()
    .all(|board| endpoint_verified(state, board, &topology))
}
pub(super) fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({"error":code,"message":message}))).into_response()
}
