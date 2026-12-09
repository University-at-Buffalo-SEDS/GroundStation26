//! Prompt readback after an operator Abort.
//!
//! The umbilical boards latch an Abort within a few tens of milliseconds, but
//! the station only shows a board Aborted once that board's own readback says
//! so. The background refresh asks each umbilical board once every two
//! seconds in turn, so the station used to show the latch up to two seconds
//! late. For a short window after an Abort the station now asks every present
//! umbilical board that has not read back Aborted at once, and again shortly
//! after any reply that still did not show the Abort. A board's pushed Abort
//! latch shows it Aborted sooner but is not readback, so it is still asked.
//!
//! The AV-bay boards (over the radio) are asked together 600 ms after the
//! press and re-asked until each one confirms this Abort: by its readback, or
//! by its own Abort push echoing this Abort's stamp (`crate::abort_progress`,
//! docs/abort-confirmation.md).
//!
//! BOARD_RECOVERY_REQUEST is one ordered SDK stream (one packet in flight per
//! type, whatever the destination), so an AV-bay query waiting on the radio
//! holds every umbilical query behind it. The background refresh therefore
//! sends no new AV-bay query during the window (see `ReadonlyQueryRefresh`).
use super::*;

/// How long after an Abort the station keeps asking for prompt readback.
pub(crate) const CONFIRM_WINDOW: Duration = Duration::from_secs(3);
/// A board that answered without showing the Abort is asked again after this.
const CONFIRM_REQUERY: Duration = Duration::from_millis(250);
/// The window stays open at most this long after the press while an AV-bay
/// query (one ordered BOARD_RECOVERY_REQUEST stream) still holds the
/// umbilical queries behind it: two whole delivery spans plus CONFIRM_WINDOW
/// (12.6 s at 400 ms x 12). It bounds a hung window; a live AV-bay head that
/// starts after the press and lives its whole span still gets its
/// CONFIRM_WINDOW tail.
fn confirm_window_max() -> Duration {
    2 * crate::reliable_delivery_span() + CONFIRM_WINDOW
}
/// A prompt query unanswered this long was most likely dropped with the
/// ordered stream's tail when an AV-bay query ahead of it gave up: ask again.
const CONFIRM_LOST: Duration = Duration::from_secs(3);
/// Umbilical (fill) board indices into BOARDS.
const UMBILICAL: [usize; 4] = [3, 4, 5, 6];
/// AV-bay boards in the order their Abort readback is asked: FC, PB, RF.
const AV_BAY_ORDER: [usize; 3] = [1, 2, 0];
/// How long after an Abort the AV-bay boards are asked for readback. Over an
/// RRLS relay one query can take its whole 4.8 s retry span.
const AV_BAY_CONFIRM_WINDOW: Duration = Duration::from_secs(20);
/// An AV-bay board that answered without showing the Abort is asked again
/// after this (BOARD_RECOVERY_REQUEST is Unordered: a query holds no other).
/// Its first query often reaches it before the ABORT copies do.
const AV_BAY_REQUERY: Duration = Duration::from_millis(1_000);
/// The AV bay is first asked this long after the press: the Abort's own
/// writes (ABORT, the Aborted FLIGHT_STATE) take the station's first radio
/// gaps, and the boards' own stamped Abort pushes usually confirm before it.
/// Asked at the press, the queries once held the Aborted FLIGHT_STATE's first
/// write behind them (abort-loss c1-0-s27).
const AV_BAY_FIRST_ASK: Duration = Duration::from_millis(600);
/// An AV-bay query unanswered this long is asked again with a fresh nonce
/// (the superseded one's reply still counts): the query or its reply was
/// lost past the SDK's own retries' useful life for a prompt confirmation.
const AV_BAY_LOST: Duration = Duration::from_millis(2_000);

/// Bumped each time a BOARD_RECOVERY_REQUEST head gave up its retries. The
/// SDK drops the queued tail with it, so every prompt query asked before the
/// bump and still unanswered never left the station.
static QUERY_STREAM_RETIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static QUERY_STREAM_RETIRED_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();
/// The router worker saw an ordered BOARD_RECOVERY_REQUEST exhaust its
/// retries (or could not tell which type did): ask again at once.
pub(crate) fn note_query_stream_retired() {
    QUERY_STREAM_RETIRED.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    QUERY_STREAM_RETIRED_NOTIFY.notify_one();
}
/// Resolves when a BOARD_RECOVERY_REQUEST head has given up (see above).
pub(crate) async fn query_stream_retired() {
    QUERY_STREAM_RETIRED_NOTIFY.notified().await
}
fn query_stream_generation() -> u64 {
    QUERY_STREAM_RETIRED.load(std::sync::atomic::Ordering::Acquire)
}

#[derive(Default)]
pub(crate) struct AbortConfirmRefresh {
    since: Option<Stamp>,
    /// Umbilical boards (BOARDS mask) whose Abort readback is still owed.
    owed: u8,
    /// Last poll that saw an AV-bay BOARD_RECOVERY_REQUEST in flight. The
    /// umbilical queries only leave once it clears, so the window runs
    /// CONFIRM_WINDOW past that, not past the Abort.
    av_bay_head: Option<Stamp>,
    /// Retired-stream generation when each board's prompt query was asked.
    asked_generation: [u64; 7],
    /// AV-bay phase: when it started, and the AV-bay boards still owed.
    av_bay_since: Option<Stamp>,
    av_bay_owed: u8,
}
impl AbortConfirmRefresh {
    /// Move the window's start back (tests: time passing without sleeping).
    #[cfg(test)]
    pub(crate) fn backdate(&mut self, by: Duration) {
        self.since = self.since.map(|s| s - by);
        self.av_bay_since = self.av_bay_since.map(|s| s - by);
    }
    /// Start (or restart) the window for an Abort the station just sent.
    pub(crate) fn start(&mut self) {
        self.since = Some(Stamp::now());
        self.owed = UMBILICAL.iter().fold(0, |mask, at| mask | (1 << at));
        self.av_bay_head = None;
        self.asked_generation = [query_stream_generation(); 7];
        self.av_bay_since = self.since;
        self.av_bay_owed = AV_BAY_ORDER.iter().fold(0, |mask, at| mask | (1 << at));
    }
    /// True while the window is open and an umbilical board still owes its
    /// Abort readback.
    pub(crate) fn active(&mut self) -> bool {
        let now = Stamp::now();
        let expired = |from: Stamp, window: Duration| {
            now.checked_duration_since(from)
                .is_none_or(|age| age >= window)
        };
        if self.owed == 0
            || self.since.is_some_and(|since| {
                expired(since, confirm_window_max())
                    || (expired(since, CONFIRM_WINDOW)
                        && self
                            .av_bay_head
                            .is_none_or(|head| expired(head, CONFIRM_WINDOW)))
            })
        {
            self.since = None;
            self.owed = 0;
        }
        self.since.is_some()
    }
    /// Ask the umbilical boards that still owe an Abort readback. Returns the
    /// mask (BOARDS order) of boards a query went to.
    pub(crate) fn poll(&mut self, state: &Arc<AppState>) -> u8 {
        if self.since.is_some()
            && state
                .topology_router
                .get()
                .is_some_and(|router| av_bay_query_in_flight(router))
        {
            self.av_bay_head = Some(Stamp::now());
        }
        if !self.active() || crate::rrls::is_rrls() {
            return 0;
        }
        let Some(since) = self.since else { return 0 };
        // Present boards this mode tracks that have not read back Aborted
        // since the press (a pushed latch shows the Abort, it is not readback).
        let aborted = abort_read_back_since(state, since);
        let candidates = scope::mode_scope(crate::station_mode::local_mode())
            & crate::board_abort::present_mask(state)
            & !aborted;
        self.owed &= candidates;
        let now = Stamp::now();
        let generation = query_stream_generation();
        let due = {
            let inner = state.board_recovery.inner.lock().unwrap();
            UMBILICAL
                .into_iter()
                .filter(|&at| {
                    self.owed & (1 << at) != 0
                        && confirm_query_due(
                            inner.queries[at].as_ref(),
                            since,
                            now,
                            self.asked_generation[at] != generation,
                        )
                })
                .collect::<Vec<_>>()
        };
        due.into_iter().fold(0, |sent, at| {
            if requery_board_query(state, BOARDS[at]).status() == StatusCode::OK {
                self.asked_generation[at] = generation;
                sent | (1 << at)
            } else {
                sent
            }
        })
    }
    /// True while an AV-bay board still owes its Abort readback.
    pub(crate) fn av_bay_active(&mut self) -> bool {
        let now = Stamp::now();
        if self.av_bay_owed == 0
            || self.av_bay_since.is_some_and(|since| {
                now.checked_duration_since(since)
                    .is_none_or(|age| age >= AV_BAY_CONFIRM_WINDOW)
            })
        {
            self.av_bay_since = None;
            self.av_bay_owed = 0;
        }
        self.av_bay_since.is_some()
    }
    /// Ask every AV-bay board that still owes its Abort confirmation and is
    /// due. Returns the mask (BOARDS order) of the boards a query went to.
    ///
    /// This is Abort confirmation, not background refresh: the degraded-link
    /// pause and the read-only backoff do not apply. The AV-bay boards are
    /// asked together, AV_BAY_FIRST_ASK after the press (BOARD_RECOVERY_REQUEST is
    /// Unordered, so an AV-bay query holds no umbilical one): asking one board
    /// at a time behind the umbilical readback, each waiting out a lost query
    /// for 3 s or a not-yet-Aborted reply for 2 s, confirmed the AV bay 4-15 s
    /// after the press at 30-50 % radio loss. A board whose own Abort push
    /// confirmed this Abort (abort_progress) is not asked.
    pub(crate) fn poll_av_bay(&mut self, state: &Arc<AppState>) -> u8 {
        let active = self.av_bay_active();
        crate::comms::set_abort_readback_active(active && !crate::rrls::is_rrls());
        if !active || crate::rrls::is_rrls() {
            return 0;
        }
        let Some(since) = self.av_bay_since else {
            return 0;
        };
        if Stamp::now()
            .checked_duration_since(since)
            .is_none_or(|age| age < AV_BAY_FIRST_ASK)
            || state.topology_router.get().is_none()
        {
            return 0;
        }
        let aborted = abort_read_back_since(state, since) | crate::abort_progress::confirmed_mask();
        self.av_bay_owed &= scope::mode_scope(crate::station_mode::local_mode())
            & crate::board_abort::present_mask(state)
            & !aborted;
        if self.av_bay_owed == 0 {
            return 0;
        }
        let now = Stamp::now();
        let generation = query_stream_generation();
        // Every owed board that is due: not asked since the press, answered
        // without the Abort AV_BAY_REQUERY ago, or unanswered AV_BAY_LOST ago.
        let due = {
            let inner = state.board_recovery.inner.lock().unwrap();
            AV_BAY_ORDER
                .into_iter()
                .filter(|&at| {
                    self.av_bay_owed & (1 << at) != 0
                        && av_bay_query_due(
                            inner.queries[at].as_ref(),
                            since,
                            now,
                            self.asked_generation[at] != generation,
                        )
                })
                .collect::<Vec<_>>()
        };
        due.into_iter().fold(0, |sent, at| {
            if requery_board_query(state, BOARDS[at]).status() == StatusCode::OK {
                self.asked_generation[at] = generation;
                log::info!("Abort readback: asked {}", BOARDS[at].sender_id());
                sent | (1 << at)
            } else {
                sent
            }
        })
    }
}
/// Boards (BOARDS mask) whose own query readback shows the Abort, from a
/// query sent at or after `since`.
///
/// Only readback ends a board's prompt Abort confirmation. A board's pushed
/// latch (`observe_abort_push`) shows it Aborted at once but is never
/// readback; counting it here (the station's Abort mask) dropped every board
/// that pushed from the confirmation, so its readback waited for the next
/// background query, which is paused while the AV bay is relayed: RF read
/// back 16 s after a relayed Abort in every native pyro_paths run.
fn abort_read_back_since(state: &AppState, since: Stamp) -> u8 {
    let inner = state.board_recovery.inner.lock().unwrap();
    inner.values.iter().enumerate().fold(0, |mask, (at, row)| {
        let read_back = row.as_ref().is_some_and(|row| {
            row.observed_after.checked_duration_since(since).is_some()
                && (row.value.flags & 1 != 0
                    || row.value.state == Some(crate::types::FlightState::Aborted as u8))
        });
        if read_back { mask | (1 << at) } else { mask }
    })
}
/// Whether an AV-bay BOARD_RECOVERY_REQUEST is in flight: the one ordered
/// stream then holds every umbilical query behind it.
pub(crate) fn av_bay_query_in_flight(router: &sedsnet::router::Router) -> bool {
    let ty = crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST");
    router.export_reliable_pending_stats().iter().any(|row| {
        row.data_type == ty
            && row.pending_destinations.iter().any(|owner| {
                coordinator::pending_destination_board(router, *owner).is_some_and(|board| {
                    matches!(
                        board,
                        Board::RFBoard | Board::FlightComputer | Board::PowerBoard
                    )
                })
            })
    })
}
/// Whether a board needs a prompt query now, given its latest query.
/// `retired_since_asked`: a BOARD_RECOVERY_REQUEST head gave up after this
/// board's prompt query was asked, and dropped the queued tail with it.
fn confirm_query_due(
    query: Option<&Query>,
    since: Stamp,
    now: Stamp,
    retired_since_asked: bool,
) -> bool {
    query_due(query, since, now, retired_since_asked, CONFIRM_REQUERY)
}
/// `confirm_query_due` with the re-ask delay after a reply that did not show
/// the Abort as a parameter.
fn query_due(
    query: Option<&Query>,
    since: Stamp,
    now: Stamp,
    retired_since_asked: bool,
    requery: Duration,
) -> bool {
    match query {
        // Asked since the Abort: wait for the reply, then ask again shortly
        // after a reply that did not show the Abort, or once the query is
        // lost (dropped behind an AV-bay query that gave up).
        Some(query) if query.sent.checked_duration_since(since).is_some() => {
            let age = now.checked_duration_since(query.sent);
            if query.received {
                age.is_some_and(|age| age >= requery)
            } else {
                retired_since_asked || age.is_some_and(|age| age >= CONFIRM_LOST)
            }
        }
        // Not asked since the Abort; an older query cannot show it.
        _ => true,
    }
}

/// An AV-bay board's prompt query is due (see `poll_av_bay`).
fn av_bay_query_due(
    query: Option<&Query>,
    since: Stamp,
    now: Stamp,
    retired_since_asked: bool,
) -> bool {
    match query {
        Some(query) if query.sent.checked_duration_since(since).is_some() && !query.received => {
            retired_since_asked
                || now
                    .checked_duration_since(query.sent)
                    .is_some_and(|age| age >= AV_BAY_LOST)
        }
        _ => query_due(query, since, now, retired_since_asked, AV_BAY_REQUERY),
    }
}

#[cfg(test)]
mod tests;
