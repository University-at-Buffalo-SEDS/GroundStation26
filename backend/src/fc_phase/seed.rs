//! Station start after a restart mid-flight: the Flight Computer's last
//! FLIGHT_STATE report on record seeds the post-launch hold, so automatic
//! aborts stay refused even if the FC is not heard (Rylan 2026-12-26, Mac
//! msg457).
//!
//! What is read: the `fc_phase_report` table of the rolling recording
//! (`recording_store`), where every FC FLIGHT_STATE report is recorded as
//! received (host wall clock, time since boot and boot id), accepted by the
//! station or not, ahead of every acceptance gate, on each change and at
//! least every 5 s. Rows that are not FC reports are marked by kind: a seeded
//! hold still active with the FC unheard is carried forward; each new segment
//! restates the FC's phase while a hold lasts; an alive row every 5 s while
//! nothing else is written says the recording still ran; an ended marker
//! says Reset all or a Launch unlock ended the hold.
//!
//! Which segment counts: the one the ring pointer names
//! (`recording_store::current_segment`, rewritten and flushed as each
//! segment opens), never a clock or a file time (a Pi without a real-time
//! clock can start behind yesterday). Older segments are never judged. If
//! that segment cannot be read, or there is no pointer while segments hold FC
//! rows, the station cannot tell how the recording ended and holds
//! fail-closed, with a notice saying so (carried forward with
//! [`super::UNSURE_PHASE`]).
//!
//! When it seeds, all of:
//! - no ended marker without a pre-launch FC report after it;
//! - that segment's last FC row is Launch, a flight phase, Landed or
//!   Recovery;
//! - it is no more than [`END_SLACK_MS`] older than the segment's last row of
//!   any kind (the live hold plus one recording interval), both by the host
//!   clock that stamps these rows (time since boot within one boot): the hold
//!   was active when recording stopped;
//! - and the stop was recent, at most [`SEED_WINDOW_MS`]:
//!   - started in the same boot as the row (same boot id): by time since boot,
//!     whatever the wall clock did (unset on a Pi without a real-time clock,
//!     or stepped by NTP or GPS);
//!   - no boot id on either side: by the wall clock, if the computer has not
//!     restarted since (its uptime reaches back past the last row);
//!   - otherwise (another boot, or the wall clock cannot judge) the age is
//!     not judged and it seeds whether the segment was left unfinished (a
//!     crash or power loss) or closed cleanly (a clean stop or reboot
//!     mid-flight): [`SEED_AFTER_CLEAN_STOP`]. The FC's post-launch row at
//!     the end of the recording is the evidence. A build without `/proc`
//!     (no time since boot, no boot id) never judges the age.
//!
//! A seeded hold lasts until the FC reports a pre-launch phase or Reset all
//! boards completes (or Launch is unlocked, when a Launch is on record), with
//! no 60 s expiry; a persistent notice says so. A missing ring or one without
//! FC rows seeds nothing. Reading the segment the pointer names is bounded by
//! [`READ_LIMIT`] (past it: held fail-closed). Without a pointer (the first
//! start after the update that added it, a pointer that could not be
//! written, or a segment whose start rows failed) the ring is scanned newest
//! first within its own [`SCAN_LIMIT`]; past it, held fail-closed only if a
//! segment with FC rows was seen (the FC table anywhere), else nothing is
//! seeded. Every segment this build opens starts with an FC row, in every
//! mode: a pointer segment without one was written by an earlier build, and
//! is checked against the older segments within the same budget, held
//! fail-closed if the newest older one with FC rows ended holding
//! ([`ends_holding`]).
//!
//! In a mode or layout without the FC (test fire) the ring is judged all the
//! same: nothing holds, but a hold it carries is kept and carried in the new
//! recording, so the next start with the FC holds again ([`Seed::NoFcInMode`];
//! all modes share one ring). A runtime switch that makes it count raises the
//! persistent notice ([`note_mode_switch`]). Both run before the safety and
//! telemetry tasks start; read-only opens never checkpoint or remove a
//! write-ahead log.
use crate::state::AppState;
use crate::types::FlightState;
use sqlx::Row;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long ago recording may have stopped, by a clock that ran on, to
/// still seed (30 min).
pub(crate) const SEED_WINDOW_MS: u64 = 30 * 60 * 1000;
/// How much older than the segment's last row the FC's last row may be: the
/// live hold (60 s) plus one recording interval (5 s), so a hold active when
/// recording stopped (a radio dropout in descent) is rebuilt.
pub(crate) const END_SLACK_MS: i64 =
    (super::POST_LAUNCH_HOLD.as_millis() + super::RECORD_EVERY.as_millis()) as i64;
/// Whether an FC post-launch row at the end of a recording seeds even when the
/// age cannot be judged and the segment was closed cleanly (a reboot or a
/// clean stop mid-flight). On (Rylan, 2026-12-26): a station stopped cleanly
/// mid-flight still holds automatic aborts off; the way out is the FC's
/// pre-launch report or Reset all.
const SEED_AFTER_CLEAN_STOP: bool = true;
/// Reading the segment the ring pointer names.
const READ_LIMIT: Duration = Duration::from_millis(1500);
/// Scanning the whole ring when there is no pointer: one time, after the
/// update that added it (a real 142-segment ring took 0.4 s cold on NVMe; an
/// SD card is slower).
const SCAN_LIMIT: Duration = Duration::from_secs(15);
/// Before this (2020-01-01 UTC) a wall clock is taken as not set.
const CLOCK_SET_MS: i64 = 1_577_836_800_000;

/// The station's clocks at start.
#[derive(Debug, Clone)]
pub(crate) struct StartClock {
    /// Wall clock (ms since the epoch).
    pub(crate) now_ms: u64,
    /// Time since boot (ms, `/proc/uptime`); None when unknown.
    pub(crate) uptime_ms: Option<u64>,
    /// `/proc/sys/kernel/random/boot_id`; None when unknown.
    pub(crate) boot_id: Option<String>,
}

impl StartClock {
    /// The wall clock, the time since boot and the boot id.
    pub(crate) fn read() -> Self {
        Self {
            now_ms: crate::telemetry_task::get_current_timestamp_ms(),
            uptime_ms: uptime_ms(),
            boot_id: boot_id(),
        }
    }
}

/// Time since boot (ms) from `/proc/uptime` (CLOCK_BOOTTIME: it counts
/// suspend and never steps); None when unknown.
pub(crate) fn uptime_ms() -> Option<u64> {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds * 1000.0) as u64)
}

/// This boot's id; None when unknown.
pub(crate) fn boot_id() -> Option<String> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    })
    .clone()
}

/// Whether this station mode has a Flight Computer: not in test fire, nor in
/// a layout without one. Without it no hold is seeded.
fn fc_in_mode(state: &AppState) -> bool {
    !crate::runtime_mode::is_test_fire()
        && state
            .layout_expected_boards()
            .contains(&crate::types::Board::FlightComputer)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seed {
    /// This station mode (or layout) has no Flight Computer: nothing holds
    /// here, but what the recording says is judged all the same and a hold
    /// it carries is kept in the new recording (`Tracker::kept_hold`), so the
    /// next start with the FC judges it as this one would have.
    NoFcInMode(Box<Seed>),
    /// No segment with rows, or no FC report in it.
    NoRow,
    /// The last FC report is not a post-launch phase.
    NotPostLaunch,
    /// The hold was ended (Reset all or Launch unlocked) and the FC has not
    /// reported a pre-launch phase since.
    Released,
    /// The FC's last report is well before the end of the recording.
    NotAtEnd { before_end_ms: i64 },
    /// Recording stopped too long ago by a clock that ran on.
    TooOld { age_ms: u64 },
    /// The clock cannot judge and the segment was closed cleanly.
    CleanStop,
    /// `age_ms` None: the clock could not judge it (unfinished segment).
    Seeded {
        phase: FlightState,
        age_ms: Option<u64>,
    },
    /// Held fail-closed: the station could not tell how the recording
    /// ended (the segment written last unreadable or unknown, or the hold
    /// before was itself held that way).
    Unsure(String),
}

impl Seed {
    /// One line for the start-up log.
    pub(crate) fn describe(&self) -> String {
        match self {
            Seed::NoFcInMode(kept) => format!(
                "no Flight Computer in this station mode, nothing held here; kept in the recording: {}",
                kept.describe()
            ),
            Seed::NoRow => "no FC report on record".into(),
            Seed::NotPostLaunch => "last FC report not post-launch".into(),
            Seed::Released => "the hold was ended by Reset all or a Launch unlock".into(),
            Seed::NotAtEnd { before_end_ms } => format!(
                "last FC post-launch report {} s before the recording ended",
                before_end_ms / 1000
            ),
            Seed::TooOld { age_ms } => {
                format!("recording ended {} min ago", age_ms / 60_000)
            }
            Seed::CleanStop => {
                "clock cannot judge the age and the recording was closed cleanly".into()
            }
            Seed::Seeded { phase, age_ms } => format!(
                "seeded from {} ({})",
                crate::mission_phase::detailed_label(*phase),
                age_ms.map_or("age unknown, recording left unfinished".into(), |age| {
                    format!("{} s old", age / 1000)
                })
            ),
            Seed::Unsure(why) => format!("held fail-closed: {why}"),
        }
    }
}

fn post_launch(phase: FlightState) -> bool {
    matches!(
        phase,
        FlightState::Launch
            | FlightState::Ascent
            | FlightState::Coast
            | FlightState::Apogee
            | FlightState::Descent
            | FlightState::Reefing
            | FlightState::InFlight
            | FlightState::Landed
            | FlightState::Recovery
    )
}

/// One `fc_phase_report` row: host wall clock, time since boot and boot id.
#[derive(Debug, Clone)]
struct FcRow {
    /// Wall clock when written.
    at_ms: i64,
    value: u8,
    /// Time since boot when written, and that boot's id.
    mono_ms: Option<i64>,
    boot_id: Option<String>,
}

impl FcRow {
    /// How long after `self` `later` was written: by time since boot in the
    /// same boot, else by the wall clock (one writer, one clock).
    fn until(&self, later: &FcRow) -> i64 {
        match (self.mono_ms, later.mono_ms, &self.boot_id, &later.boot_id) {
            (Some(a), Some(b), Some(x), Some(y)) if x == y => b - a,
            _ => later.at_ms - self.at_ms,
        }
    }
}

/// What the segment written last says.
#[derive(Debug, Clone)]
struct LastSegment {
    /// The FC's last row (live, carried or restated).
    fc: Option<FcRow>,
    /// The segment's last `fc_phase_report` row of any kind: when recording
    /// stopped, by the same host clock as the FC row.
    end: FcRow,
    /// An ended marker with no pre-launch FC report after it.
    released: bool,
    /// Its write-ahead log was still there: not closed cleanly.
    unfinished: bool,
}

/// What reading the ring found.
enum Found {
    /// No segment, or none with an FC row.
    Nothing,
    Last(LastSegment),
    /// Held fail-closed, with the reason.
    Unsure(String),
}

/// Seeds `state.fc_phase` from the recordings under `root` (the station's
/// recordings directory).
pub(crate) async fn seed_post_launch_hold(
    state: &AppState,
    root: &Path,
    clock: StartClock,
) -> Seed {
    // Judged in every mode: in one without the FC a hold is kept, not held.
    let active = fc_in_mode(state);
    let seed = judge(state, root, clock, active).await;
    if active {
        seed
    } else {
        Seed::NoFcInMode(Box::new(seed))
    }
}

async fn judge(state: &AppState, root: &Path, clock: StartClock, active: bool) -> Seed {
    let last = match last_segment(root).await {
        Found::Nothing => return Seed::NoRow,
        Found::Unsure(why) => return seed_unsure(state, why, active),
        Found::Last(last) => last,
    };
    if last.released {
        return Seed::Released;
    }
    let Some(fc) = &last.fc else {
        return Seed::NoRow;
    };
    if fc.value == super::UNSURE_PHASE {
        if fc.until(&last.end) > END_SLACK_MS {
            return Seed::NotAtEnd {
                before_end_ms: fc.until(&last.end),
            };
        }
        return seed_unsure(
            state,
            "the hold before this start was itself held because the recording could not be judged"
                .into(),
            active,
        );
    }
    let Some(phase) = crate::types::u8_to_flight_state(fc.value).filter(|p| post_launch(*p)) else {
        return Seed::NotPostLaunch;
    };
    let before_end_ms = fc.until(&last.end);
    if before_end_ms > END_SLACK_MS {
        return Seed::NotAtEnd { before_end_ms };
    }
    let age = age_ms(&clock, fc, last.end.at_ms);
    match age {
        Some(age_ms) if age_ms > SEED_WINDOW_MS => return Seed::TooOld { age_ms },
        Some(_) => {}
        None if !last.unfinished && !SEED_AFTER_CLEAN_STOP => return Seed::CleanStop,
        None => {}
    }
    seed(state, fc.value, active);
    let label = crate::mission_phase::detailed_label(phase);
    let when = match age {
        Some(age) => format!("{} min ago", age / 60_000),
        None => "the station restarted since, so its age cannot be judged".into(),
    };
    notify(
        state,
        format!(
            "Station started after the recording ended with the Flight Computer reporting {label} ({when})"
        ),
        active,
    );
    Seed::Seeded { phase, age_ms: age }
}

/// Seeds the hold with `phase`. Without the FC in this mode or layout it is
/// kept, not held: it does not count, and is carried in the recording.
fn seed(state: &AppState, phase: u8, active: bool) {
    state
        .fc_phase
        .seed_hold(crate::gse::automatic_generation(state), phase);
    if !active {
        state.fc_phase.note_layout(&state.layout_expected_boards());
    }
}

/// A runtime mode switch made a kept hold count (test fire to normal, say):
/// the persistent notice a start in this mode would have raised. `counted`:
/// whether it counted before the switch.
pub(crate) fn note_mode_switch(state: &AppState, counted: bool) {
    let generation = crate::gse::automatic_generation(state);
    if counted || !state.fc_phase.seeded_hold(generation) {
        return;
    }
    let what = match state.fc_phase.seeded_phase() {
        Some(super::UNSURE_PHASE) | None => {
            "Station mode switched to one with the Flight Computer while a hold held fail-closed from the recording (it could not tell how the recording ended) was kept".to_string()
        }
        Some(value) => format!(
            "Station mode switched to one with the Flight Computer while a hold from the recording was kept (Flight Computer last on record: {})",
            crate::types::u8_to_flight_state(value)
                .map_or("unknown".into(), |phase| crate::mission_phase::detailed_label(phase).to_string())
        ),
    };
    notify(state, what, true);
}

/// Holds fail-closed and says why.
fn seed_unsure(state: &AppState, why: String, active: bool) -> Seed {
    log::warn!("FC post-launch seed: {why}; held fail-closed");
    seed(state, super::UNSURE_PHASE, active);
    notify(
        state,
        format!(
            "Station started and could not tell whether the Flight Computer was past Launch when recording stopped ({why}), so it holds as if it were"
        ),
        active,
    );
    Seed::Unsure(why)
}

/// The persistent notice for a seeded hold: what started it, what is off,
/// and what ends it.
/// Without the FC in this mode nothing holds: logged only.
fn notify(state: &AppState, what: String, active: bool) {
    if !active {
        log::info!(
            "{what}: no Flight Computer in this station mode, so nothing is held here; the hold is kept in the recording for the next start with one"
        );
        return;
    }
    let unlock = state
        .launch_history
        .try_lock()
        .is_ok_and(|history| history.launch_locked());
    let ends = if unlock {
        "the FC reports a pre-launch state, Reset all boards completes, or Launch is unlocked"
    } else {
        "the FC reports a pre-launch state or Reset all boards completes"
    };
    let message = format!(
        "{what}: automatic aborts, tank overpressure relief and the automatic supply closes stay off, fills are refused and opening Nitrogen or Nitrous asks for confirmation, until {ends}. A manual Abort always goes through."
    );
    log::warn!("{message}");
    let _ = state.add_notification_with_persistence(message, true);
}

/// How long ago recording stopped; None when it cannot be judged. In the
/// row's boot: by time since boot, from the FC row (at most [`END_SLACK_MS`]
/// before the end, so never younger than the stop). In another boot: not
/// judged. Without boot ids: by the wall clock, if it ran on. Without
/// `/proc` (no uptime, no boot id) it is never judged.
fn age_ms(clock: &StartClock, fc: &FcRow, end_ms: i64) -> Option<u64> {
    match (&clock.boot_id, &fc.boot_id) {
        (Some(now), Some(then)) if now == then => {
            let since = u64::try_from(fc.mono_ms?).ok()?;
            clock.uptime_ms?.checked_sub(since)
        }
        (Some(_), Some(_)) => None,
        _ => continuous_age_ms(clock, end_ms),
    }
}

/// The age of `end_ms` when the wall clock ran on since then without a
/// restart of the computer; None when it cannot be judged.
fn continuous_age_ms(clock: &StartClock, end_ms: i64) -> Option<u64> {
    let now = i64::try_from(clock.now_ms).ok()?;
    let uptime = i64::try_from(clock.uptime_ms?).ok()?;
    let booted = now - uptime;
    (now >= CLOCK_SET_MS && end_ms >= CLOCK_SET_MS && end_ms <= now && end_ms >= booted)
        .then(|| (now - end_ms) as u64)
}

fn unfinished(path: &Path) -> bool {
    std::fs::metadata(format!("{}-wal", path.display())).is_ok_and(|meta| meta.len() > 0)
}

/// The segment the ring pointer names (written as each segment opens), never
/// chosen by a clock. Unreadable: held fail-closed, older segments are never
/// judged instead. No pointer (or one naming a missing file) with segments
/// that hold FC rows: the segment written last is unknown, held fail-closed.
async fn last_segment(root: &Path) -> Found {
    let dir = crate::recording_store::rolling_dir(root);
    let listing = dir.clone();
    let located = tokio::task::spawn_blocking(move || {
        let current = crate::recording_store::current_segment(&listing);
        let all: Vec<PathBuf> = crate::recording_store::scan_segments(&listing)
            .into_iter()
            .map(|segment| segment.path)
            .collect();
        (current, all)
    })
    .await;
    let Ok((current, all)) = located else {
        return Found::Unsure("the recording folder could not be listed".into());
    };
    if let Some(path) = current {
        let unfinished = unfinished(&path);
        return match tokio::time::timeout(READ_LIMIT, read_segment(&path)).await {
            Err(_) => Found::Unsure("reading the segment written last timed out".into()),
            Ok(Ok(Read::Rows(end, fc, released))) => Found::Last(LastSegment {
                fc,
                end,
                released,
                unfinished,
            }),
            Ok(Ok(Read::NoTable | Read::Empty)) => {
                // Every segment this build opens starts with an FC row
                // (`Tracker::segment_start_write`), and the pointer is
                // removed when those rows fail: a pointer segment without
                // one was written by an earlier build. If the newest older
                // segment with rows ended holding, a hold may have been lost.
                let older = all
                    .into_iter()
                    .rev()
                    .filter(|other| *other != path)
                    .collect();
                if older_hold(older, SCAN_LIMIT, |path| async move {
                    read_segment(&path).await
                })
                .await
                {
                    Found::Unsure(
                        "the segment written last has no FC rows while the one before it with rows ended holding"
                            .into(),
                    )
                } else {
                    Found::Nothing
                }
            }
            Ok(Err(error)) => {
                log::warn!("FC post-launch seed: {}: {error}", path.display());
                Found::Unsure(format!(
                    "the segment written last could not be read: {error}"
                ))
            }
        };
    }
    // Newest first (by name: only the order of the reads, never the verdict).
    scan_without_pointer(
        all.into_iter().rev().collect(),
        SCAN_LIMIT,
        |path| async move { read_segment(&path).await },
    )
    .await
}

/// No ring pointer: any segment with FC rows (or one that cannot be read)
/// leaves the segment written last unknown, held fail-closed. Past
/// `budget`, held fail-closed only if a segment with the FC table was seen;
/// else nothing.
async fn scan_without_pointer<F, Fut>(paths: Vec<PathBuf>, budget: Duration, read: F) -> Found
where
    F: Fn(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<Read, String>>,
{
    let seen = std::sync::atomic::AtomicBool::new(false);
    let scan = async {
        for path in paths {
            match read(path.clone()).await {
                Ok(Read::NoTable) => {}
                Ok(Read::Empty) => seen.store(true, std::sync::atomic::Ordering::Relaxed),
                Ok(Read::Rows(..)) => {
                    return Found::Unsure(
                        "the ring does not say which segment was written last".into(),
                    );
                }
                Err(error) => {
                    log::warn!("FC post-launch seed: {}: {error}", path.display());
                    return Found::Unsure(format!(
                        "the ring does not say which segment was written last, and one could not be read: {error}"
                    ));
                }
            }
        }
        Found::Nothing
    };
    match tokio::time::timeout(budget, scan).await {
        Ok(found) => found,
        Err(_) if seen.load(std::sync::atomic::Ordering::Relaxed) => Found::Unsure(
            "the ring does not say which segment was written last, and scanning it timed out"
                .into(),
        ),
        Err(_) => {
            log::warn!(
                "FC post-launch seed: no ring pointer, scan timed out with no FC table seen"
            );
            Found::Nothing
        }
    }
}

/// Whether the newest of `paths` (given newest first) with rows ended
/// holding (`ends_holding`): it supersedes every older one. Segments without
/// rows (no FC table, an empty one) or that cannot be read are skipped. Past
/// `budget` none with rows was reached yet: whether one with the FC table
/// was seen.
async fn older_hold<F, Fut>(paths: Vec<PathBuf>, budget: Duration, read: F) -> bool
where
    F: Fn(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<Read, String>>,
{
    let seen = std::sync::atomic::AtomicBool::new(false);
    let scan = async {
        for path in paths {
            match read(path).await {
                Ok(rows @ Read::Rows(..)) => return ends_holding(&rows),
                Ok(Read::Empty) => seen.store(true, std::sync::atomic::Ordering::Relaxed),
                Ok(Read::NoTable) | Err(_) => {}
            }
        }
        false
    };
    tokio::time::timeout(budget, scan)
        .await
        .unwrap_or_else(|_| seen.load(std::sync::atomic::Ordering::Relaxed))
}

/// A segment that ended with a hold on record: its last FC row post-launch
/// (or held fail-closed) within [`END_SLACK_MS`] of its end, not released.
fn ends_holding(read: &Read) -> bool {
    let Read::Rows(end, Some(fc), released) = read else {
        return false;
    };
    !released
        && fc.until(end) <= END_SLACK_MS
        && (fc.value == super::UNSURE_PHASE
            || crate::types::u8_to_flight_state(fc.value).is_some_and(post_launch))
}

/// What one segment holds.
enum Read {
    /// No `fc_phase_report` table (created with the first row).
    NoTable,
    /// The table, without rows.
    Empty,
    /// Its last row of any kind (the end), its last FC row, and whether an
    /// ended marker has no pre-launch FC report after it.
    Rows(FcRow, Option<FcRow>, bool),
}

const FC_ROW: &str = "SELECT timestamp_ms, f_state, mono_ms, boot_id FROM fc_phase_report";

fn fc_row(row: sqlx::sqlite::SqliteRow) -> Result<FcRow, sqlx::Error> {
    let value: i64 = row.try_get("f_state")?;
    Ok(FcRow {
        at_ms: row.try_get("timestamp_ms")?,
        value: u8::try_from(value).unwrap_or(super::UNSURE_PHASE),
        mono_ms: row.try_get("mono_ms")?,
        boot_id: row.try_get("boot_id")?,
    })
}

/// The segment's last `fc_phase_report` row of any kind (its end, by the
/// host clock that stamps those rows; the telemetry tables can carry packet
/// or network clocks and are not read), its last FC row (live, carried or
/// restated), and whether an ended marker has no pre-launch FC report after
/// it. Rows are taken in the order written. None when it holds none.
async fn read_segment(path: &Path) -> Result<Read, String> {
    use super::RowKind as K;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .read_only(true)
                .create_if_missing(false),
        )
        .await
        .map_err(|error| error.to_string())?;
    let result = async {
        // Created with the first row: absent, there is none.
        let reports: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'fc_phase_report'",
        )
        .fetch_one(&pool)
        .await?;
        if reports == 0 {
            return Ok(Read::NoTable);
        }
        let Some(end) = sqlx::query(sqlx::AssertSqlSafe(format!("{FC_ROW} ORDER BY id DESC LIMIT 1")))
            .fetch_optional(&pool)
            .await?
            .map(fc_row)
            .transpose()?
        else {
            return Ok(Read::Empty);
        };
        // Only constants are formatted in (here and below).
        let fc = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{FC_ROW} WHERE kind IN ({}, {}, {}) ORDER BY id DESC LIMIT 1",
            K::Live as i64,
            K::Carried as i64,
            K::Restated as i64
        )))
        .fetch_optional(&pool)
        .await?
        .map(fc_row)
        .transpose()?;
        // Pre-launch: Startup..Armed, the reports that end a release.
        let released: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE((SELECT MAX(id) FROM fc_phase_report WHERE kind = {ended}), 0) > \
             COALESCE((SELECT MAX(id) FROM fc_phase_report WHERE kind IN ({live}, {carried}, {restated}) \
             AND f_state BETWEEN {first} AND {last}), 0)",
            ended = K::Ended as i64,
            live = K::Live as i64,
            carried = K::Carried as i64,
            restated = K::Restated as i64,
            first = FlightState::Startup as i64,
            last = FlightState::Armed as i64,
        )))
        .fetch_one(&pool)
        .await?;
        Ok::<_, sqlx::Error>(Read::Rows(end, fc, released))
    }
    .await;
    pool.close().await;
    result.map_err(|error| error.to_string())
}

/// Queues one `fc_phase_report` row, if any.
pub(crate) fn queue(state: &AppState, write: Option<crate::telemetry_db::DbWrite>) -> bool {
    let Some(write) = write else {
        return false;
    };
    match state
        .db_queue_tx
        .try_send(crate::telemetry_db::DbQueueItem::Write(write))
    {
        Ok(()) => true,
        Err(error) => {
            log::warn!("FC phase row not queued: {error}");
            false
        }
    }
}

/// The hold was released (Launch unlock) or ended (Reset all): the ended
/// marker, so a restart does not seed it again. Only when a hold was active
/// (`held`, read before it ended).
pub(crate) fn note_hold_ended(state: &AppState, held: bool) {
    if held {
        queue(state, state.fc_phase.ended_write());
    }
}

/// Writes a carried row (`Tracker::carry_write`) if one is due, else an
/// alive row (`Tracker::alive_write`). Returns whether one was queued.
pub(crate) fn carry_forward_once(state: &AppState) -> bool {
    // A switch to a layout without the FC (a custom HITL layout, say) stops
    // a seeded hold counting; the mode switch notes it at once
    // (`note_layout`), this tick is the backstop.
    if state.fc_phase.seeded() {
        state.fc_phase.note_layout(&state.layout_expected_boards());
    }
    let generation = crate::gse::automatic_generation(state);
    let write = state
        .fc_phase
        .carry_write(generation)
        .or_else(|| state.fc_phase.alive_write());
    queue(state, write)
}

/// While a seeded hold is active and the FC is unheard, its phase is carried
/// forward into the recording every 5 s (checked each second) until shutdown;
/// each second the layout is checked for the FC too (`Tracker::note_layout`).
pub(crate) fn spawn_carry_forward(state: std::sync::Arc<AppState>) {
    let mut shutdown = state.shutdown_subscribe();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    carry_forward_once(&state);
                }
                _ = shutdown.recv() => break,
            }
        }
    });
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    /// A slow reader: each segment takes 50 ms and reads as `read`.
    async fn scan(segments: usize, budget_ms: u64, read: fn(usize) -> Read) -> Found {
        let paths = (0..segments)
            .map(|i| PathBuf::from(i.to_string()))
            .collect();
        scan_without_pointer(
            paths,
            Duration::from_millis(budget_ms),
            move |path| async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(read(path.to_string_lossy().parse().unwrap()))
            },
        )
        .await
    }

    /// Without a pointer, a scan past its budget holds fail-closed only if a
    /// segment with the FC table was seen; a ring without one seeds nothing.
    #[tokio::test]
    async fn a_slow_scan_without_a_pointer_holds_only_with_an_fc_table_seen() {
        assert!(matches!(
            scan(10, 120, |_| Read::NoTable).await,
            Found::Nothing
        ));
        assert!(matches!(
            scan(10, 120, |i| if i == 0 {
                Read::Empty
            } else {
                Read::NoTable
            })
            .await,
            Found::Unsure(_)
        ));
        // Within the budget: the whole ring is read.
        assert!(matches!(
            scan(3, 5_000, |_| Read::NoTable).await,
            Found::Nothing
        ));
    }

    /// The scan has its own budget, well past the pointer read's.
    #[test]
    fn the_scan_budget_is_its_own_and_longer() {
        assert!(SCAN_LIMIT >= READ_LIMIT * 10);
    }
}
