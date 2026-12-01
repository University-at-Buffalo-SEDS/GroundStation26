//! Read-only background board queries and per-link backoff.

use super::*;

/// Background reads share a two-second budget with demand-triggered reads.
/// No method here prepares, confirms, stops or recovers a board.
///
/// The budget and the core-busy gate are timed on `Stamp`, the model clock
/// under the firmware simulator (wall time elsewhere): a Renode bay runs many
/// times slower than real time, and a wall-clock two-second budget there
/// queries each board several times per simulated second.
#[derive(Default)]
pub(crate) struct ReadonlyQueryRefresh {
    pub(super) last: [Option<Stamp>; 7],
    /// Round-robin position per link: AV bay (RF FC PB) and umbilical (AB VB
    /// GB DAQ) each get their own turn, so fill-board queries never wait for
    /// the radio side's turn.
    pub(super) cursor: [usize; 2],
    pub(super) core_busy_last: [Option<Stamp>; 7],
    /// Background queries in a row that got no reply, per board.
    pub(super) misses: [u8; 7],
    /// No new AV-bay query while an Abort's umbilical readback is owed.
    pub(super) av_bay_held: bool,
    /// Background AV-bay queries paused since then, because the AV-bay radio
    /// path is degraded. BOARD_RECOVERY_REQUEST is one ordered SDK stream, so
    /// an AV-bay query waiting on a slow or lost radio path holds every
    /// umbilical query behind it for its whole retry span (about 4.8 s), and
    /// drops them if it gives up.
    pub(super) av_bay_paused_since: Option<WallInstant>,
}
impl ReadonlyQueryRefresh {
    pub(super) fn due(&self, at: usize, now: Stamp) -> bool {
        readonly_query_due(self.last[at], now)
            && self.core_busy_last[at].is_none_or(|last| {
                now.checked_duration_since(last)
                    .is_some_and(|age| age >= Duration::from_millis(250))
            })
    }
    pub(super) fn record_response(&mut self, at: usize, now: Stamp, response: &Response) -> bool {
        if response
            .extensions()
            .get::<QueryAdmissionCoreBusy>()
            .is_some()
        {
            // The SDK accepted no owner. Bound attempts without consuming the
            // two-second network budget for an observation that was never sent.
            self.core_busy_last[at] = Some(now);
        } else {
            // Accepted queries and every other refusal retain the old cooldown.
            self.last[at] = Some(now);
            self.core_busy_last[at] = None;
        }
        response.status() == StatusCode::OK
    }
    pub(crate) fn request(&mut self, state: &Arc<AppState>, board: Board) -> bool {
        let Some(at) = index(board) else {
            return false;
        };
        let now = Stamp::now();
        if !self.due(at, now)
            || (self.av_bay_paused_since.is_some() && AV_BAY_INDICES.contains(&at))
        {
            return false;
        }
        // Never replace a query still awaiting its reply (for example the one
        // a recovery PREPARE is waiting on); it answers the same demand.
        if state.board_recovery.inner.lock().unwrap().queries[at]
            .as_ref()
            .is_some_and(|query| {
                !query.received
                    && now
                        .checked_duration_since(query.sent)
                        .is_none_or(|age| age <= query_retry())
            })
        {
            return false;
        }
        let previous = state.board_recovery.inner.lock().unwrap().queries[at].clone();
        let response = request_board_query(state, board);
        let sent = self.record_response(at, now, &response);
        if sent {
            self.misses[at] = next_readonly_misses(previous.as_ref(), self.misses[at]);
        }
        sent
    }
    /// A local Abort: AV-bay boards owe Abort readback, not background
    /// polling, so their read-only backoff starts over.
    pub(crate) fn clear_av_bay_backoff(&mut self) {
        for at in AV_BAY_INDICES {
            self.misses[at] = 0;
        }
    }
    /// Hold (or release) new AV-bay background queries; see `abort_confirm`.
    pub(crate) fn hold_av_bay(&mut self, held: bool) {
        self.av_bay_held = held;
    }
    /// Pause background AV-bay queries while the AV-bay radio path is
    /// degraded: the primary relies on an RRLS relay, or AV_BAY_PAUSE_MISSES
    /// background queries to one AV-bay board in a row went unanswered. Resume, visibly, only when
    /// the direct path is back, at least av_bay_min_pause() has passed, and every
    /// AV-bay board still on the network has sent a status report since the pause. Operator queries and recovery (Reset
    /// all's fresh queries included) are never paused.
    pub(super) fn update_av_bay_pause(&mut self, state: &Arc<AppState>, now: Stamp) {
        let relaying = crate::rrls::primary_relaying();
        let misses = self.misses;
        let lost = {
            let inner = state.board_recovery.inner.lock().unwrap();
            AV_BAY_INDICES.iter().any(|&at| {
                misses[at].saturating_add(1) >= AV_BAY_PAUSE_MISSES
                    && inner.queries[at].as_ref().is_some_and(|query| {
                        !query.received
                            && now
                                .checked_duration_since(query.sent)
                                .is_some_and(|age| age > query_retry())
                    })
            })
        };
        match self.av_bay_paused_since {
            None if relaying || lost => {
                let reason = if relaying {
                    "the AV bay is reached through the RRLS relay"
                } else {
                    "an AV-bay status query went unanswered"
                };
                log::warn!(
                    "AV-bay background status queries paused: {reason}; rows show status reports until the link is healthy"
                );
                self.av_bay_paused_since = Some(now.wall);
                *state.board_recovery.av_bay_paused.lock().unwrap() = Some(reason);
            }
            Some(since)
                if !relaying
                    && now
                        .wall
                        .checked_duration_since(since)
                        .is_some_and(|paused| paused >= av_bay_min_pause()) =>
            {
                // Every AV-bay board this mode tracks that was on the network
                // before the pause must have reported since, and at least one
                // did. A board already silent then (powered off) is not
                // waited for: it would hold the pause, and with it every other
                // AV-bay row, until it is switched on.
                let scope = scope::mode_scope(crate::station_mode::local_mode());
                let present_after = since.checked_sub(AV_BAY_OFFLINE).unwrap_or(since);
                // Test fire tracks no AV-bay board (mode scope 0x78): there is
                // no report to wait for, so the minimum pause alone resumes.
                let tracked = AV_BAY_INDICES.iter().any(|&at| scope & (1 << at) != 0);
                let reported = !tracked
                    || state.board_status.try_lock().ok().is_some_and(|status| {
                        let seen: Vec<_> = AV_BAY_INDICES
                            .iter()
                            .filter(|&&at| scope & (1 << at) != 0)
                            .filter_map(|&at| {
                                status
                                    .get(&BOARDS[at])
                                    .and_then(|row| row.last_seen_instant)
                            })
                            .filter(|seen| seen.checked_duration_since(present_after).is_some())
                            .collect();
                        !seen.is_empty()
                            && seen
                                .iter()
                                .all(|seen| seen.checked_duration_since(since).is_some())
                    });
                if reported {
                    log::info!(
                        "AV-bay background status queries resumed: the direct path is back and every AV-bay board reported since the pause"
                    );
                    self.av_bay_paused_since = None;
                    for at in AV_BAY_INDICES {
                        self.misses[at] = 0;
                    }
                    // A query lost while paused must not re-pause at once.
                    let mut inner = state.board_recovery.inner.lock().unwrap();
                    for at in AV_BAY_INDICES {
                        if inner.queries[at]
                            .as_ref()
                            .is_some_and(|query| !query.received)
                        {
                            inner.queries[at] = None;
                        }
                    }
                    drop(inner);
                    *state.board_recovery.av_bay_paused.lock().unwrap() = None;
                }
            }
            _ => {}
        }
    }
    pub(crate) fn poll(&mut self, state: &Arc<AppState>) -> Option<Board> {
        if crate::rrls::is_rrls() || !coordinator::readonly_query_idle(state) {
            return None;
        }
        let router = state.topology_router.get()?;
        if router.sender().as_ref() != "GS" {
            return None;
        }
        let now = Stamp::now();
        let topology = router.export_topology();
        let healthy = state
            .network_health
            .lock()
            .unwrap()
            .snapshot(now.wall, crate::runtime_mode::is_test_fire());
        self.update_av_bay_pause(state, now);
        // One AV-bay query in the ordered stream at a time: each one queued
        // behind another holds every umbilical query (an Abort's readback
        // included) for its whole round trip too.
        let av_bay_busy = abort_confirm::av_bay_query_in_flight(router);
        let (last, core_busy_last, misses, av_bay_held) = (
            self.last,
            self.core_busy_last,
            self.misses,
            self.av_bay_held || self.av_bay_paused_since.is_some() || av_bay_busy,
        );
        // Only boards this mode tracks (test fire has no AV bay).
        let scope = scope::mode_scope(crate::station_mode::local_mode());
        let picks = {
            let inner = state.board_recovery.inner.lock().unwrap();
            pick_per_link(&mut self.cursor, |at| {
                let board = BOARDS[at];
                let seen = healthy
                    .iter()
                    .any(|row| row.sender_id == board.sender_id() && row.healthy);
                // A board network health marks unhealthy is still asked, at a
                // slower cadence, so one that comes back becomes fresh without
                // an operator Query.
                scope & (1 << at) != 0
                    && !link_held(at, av_bay_held)
                    && core_busy_last[at].is_none_or(|busy| {
                        now.checked_duration_since(busy)
                            .is_some_and(|age| age >= Duration::from_millis(250))
                    })
                    && readonly_query_candidate(
                        true,
                        endpoint_verified(state, board, &topology),
                        inner.values[at].as_ref(),
                        inner.queries[at].as_ref(),
                        now,
                    )
                    && readonly_query_due_for(last[at], now, seen)
                    && readonly_backoff_due(
                        last[at].map(|last| last.wall),
                        now.wall,
                        effective_readonly_misses(
                            at,
                            seen,
                            inner.queries[at]
                                .as_ref()
                                .is_some_and(|query| query.received),
                            misses[at],
                        ),
                    )
            })
        };
        let mut first = None;
        for at in picks {
            let board = BOARDS[at];
            if self.request(state, board) && first.is_none() {
                first = Some(board);
            }
        }
        first
    }
}
/// AV-bay (radio) and umbilical (fill) board indices into BOARDS.
pub(super) const LINK_GROUPS: [&[usize]; 2] = [&AV_BAY_INDICES, &[3, 4, 5, 6]];
/// RF, FC and PB in BOARDS.
pub(super) const AV_BAY_INDICES: [usize; 3] = [0, 1, 2];
/// Background AV-bay queries pause after this many unanswered in a row from
/// one board. The S5=0 link loses about 5% of frames at random (bench
/// 2026-11-10), so pausing on one lost query paused and resumed every 30-40 s
/// and left every AV-bay row stale; three in a row is a degraded path.
pub(super) const AV_BAY_PAUSE_MISSES: u8 = 3;
/// An AV-bay board not heard for this long before a pause began counts as
/// off the network; the resume does not wait for its report.
pub(super) const AV_BAY_OFFLINE: Duration = Duration::from_secs(10);
/// A paused AV-bay refresh stays paused at least one reliable retry span
/// (crate::reliable_delivery_span, 400 ms x 12 = 4.8 s), so a lost query's
/// tail has drained before the next one goes and status reports alone cannot
/// make it flap.
pub(super) fn av_bay_min_pause() -> Duration {
    crate::sim_freshness::wall(crate::reliable_delivery_span())
}
/// At most one due board per link per pass, each link with its own cursor.
pub(super) fn pick_per_link(
    cursor: &mut [usize; 2],
    eligible: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let mut picks = Vec::new();
    for (group, members) in LINK_GROUPS.iter().enumerate() {
        let start = cursor[group] % members.len();
        if let Some(offset) =
            (0..members.len()).find(|offset| eligible(members[(start + offset) % members.len()]))
        {
            picks.push(members[(start + offset) % members.len()]);
            cursor[group] = (start + offset + 1) % members.len();
        }
    }
    picks
}
/// Background queries that went unanswered back off per board: the first
/// retry after QUERY_RETRY, then doubling up to READONLY_BACKOFF_MAX. Any
/// reply resets it. Operator Query, Prepare/Recover and Resync never wait.
pub(super) const READONLY_BACKOFF_MAX: Duration = Duration::from_secs(30);
pub(super) fn readonly_backoff_due(
    last: Option<WallInstant>,
    now: WallInstant,
    misses: u8,
) -> bool {
    if misses == 0 {
        return true;
    }
    let wait = QUERY_RETRY
        .saturating_mul(1u32 << u32::from(misses.min(8) - 1))
        .min(READONLY_BACKOFF_MAX);
    let wait = crate::sim_freshness::wall(wait);
    last.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_some_and(|age| age >= wait)
    })
}
/// Misses that count toward the backoff. A reply ends the backoff at once.
/// The backoff protects a failing radio link. The umbilical is a wired
/// 1 Mbit/s link where a lost reply means the query was dropped on the way
/// (for example behind an AV-bay query in the one ordered query stream), so
/// an umbilical board network health shows alive is asked at the normal
/// cadence.
pub(super) fn effective_readonly_misses(
    at: usize,
    healthy: bool,
    received: bool,
    misses: u8,
) -> u8 {
    if received || (healthy && LINK_GROUPS[1].contains(&at)) {
        0
    } else {
        misses
    }
}
/// Whether this board's link takes no new background query now.
pub(super) fn link_held(at: usize, av_bay_held: bool) -> bool {
    av_bay_held && LINK_GROUPS[0].contains(&at)
}
/// Unanswered background queries in a row after issuing the next one.
pub(super) fn next_readonly_misses(previous: Option<&Query>, misses: u8) -> u8 {
    match previous {
        Some(query) if !query.received => misses.saturating_add(1).min(200),
        _ => 0,
    }
}
/// A board network health marks unhealthy is re-queried this often.
pub(super) const UNHEALTHY_REQUERY: Duration = Duration::from_secs(10);
pub(super) fn readonly_query_due_for(last: Option<Stamp>, now: Stamp, healthy: bool) -> bool {
    if healthy {
        return readonly_query_due(last, now);
    }
    last.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_some_and(|age| age >= UNHEALTHY_REQUERY)
    })
}
pub(super) fn readonly_query_due(last: Option<Stamp>, now: Stamp) -> bool {
    last.is_none_or(|last| {
        now.checked_duration_since(last)
            .is_some_and(|age| age >= Duration::from_secs(2))
    })
}
pub(super) fn readonly_query_candidate(
    healthy: bool,
    verified: bool,
    row: Option<&Observation>,
    query: Option<&Query>,
    now: Stamp,
) -> bool {
    healthy
        && verified
        && row.is_none_or(|row| row.age(now) >= Duration::from_secs(2))
        && !query.is_some_and(|query| {
            !query.received
                && now
                    .checked_duration_since(query.sent)
                    .is_none_or(|age| age <= query_retry())
        })
}
