//! Station start after a restart mid-flight: the Flight Computer's last
//! FLIGHT_STATE report on record seeds the post-launch hold, so automatic
//! aborts stay refused even if the FC is not heard (Rylan 2026-12-26, Mac
//! msg457).
//!
//! What is read: the `fc_phase_report` table of the rolling recording
//! (`recording_store`), where every FC FLIGHT_STATE report is recorded as
//! received (station wall clock, time since boot and boot id), accepted by
//! the station or not, ahead of every acceptance gate, on each change and at
//! least every 5 s. A seeded hold still active with the FC unheard is carried
//! forward the same way (rows marked as carried, never taken for an FC
//! report), and each new segment starts with the FC's phase. Only the segment
//! that was being written when the station stopped counts: the newest segment
//! that holds any row, newest by file modification time (filename stamp as
//! the tie-break). Rows are taken in the order written, not by clock.
//!
//! When it seeds, all of:
//! - that segment's last FC row is Launch, a flight phase, Landed or
//!   Recovery;
//! - it is no more than [`END_SLACK_MS`] older than the segment's last row of
//!   any kind (the live hold plus one recording interval): the hold was
//!   active when recording stopped. Both stamps come from the same clock run;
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
//!     the end of the recording is the evidence.
//!
//! A seeded hold lasts until the FC reports a pre-launch phase or Reset all
//! boards completes (or Launch is unlocked, when a Launch is on record), with
//! no 60 s expiry; a persistent notice says so. A missing, empty or
//! unreadable recording seeds nothing. The read is bounded by [`READ_LIMIT`]
//! and runs before the safety and telemetry tasks start; read-only opens
//! never checkpoint or remove a write-ahead log.
use crate::state::AppState;
use crate::types::FlightState;
use sqlx::Row;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
/// The whole read, all segments together.
const READ_LIMIT: Duration = Duration::from_millis(1500);
/// The newest segments looked at for the one written last.
const SEGMENTS_READ: usize = 4;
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
    /// This station mode has no Flight Computer.
    NoFcInMode,
    /// No segment with rows, or no FC report in it.
    NoRow,
    /// The last FC report is not a post-launch phase.
    NotPostLaunch,
    /// The FC's last report is well before the end of the recording.
    NotAtEnd {
        before_end_ms: i64,
    },
    /// Recording stopped too long ago by a clock that ran on.
    TooOld {
        age_ms: u64,
    },
    /// The clock cannot judge and the segment was closed cleanly.
    CleanStop,
    /// `age_ms` None: the clock could not judge it (unfinished segment).
    Seeded {
        phase: FlightState,
        age_ms: Option<u64>,
    },
    Unreadable(String),
}

impl Seed {
    /// One line for the start-up log.
    pub(crate) fn describe(&self) -> String {
        match self {
            Seed::NoFcInMode => "no Flight Computer in this station mode".into(),
            Seed::NoRow => "no FC report on record".into(),
            Seed::NotPostLaunch => "last FC report not post-launch".into(),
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
            Seed::Unreadable(error) => format!("recording unreadable: {error}"),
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

/// The last `fc_phase_report` row of a segment.
#[derive(Debug, Clone)]
struct FcRow {
    /// Wall clock when written.
    at_ms: i64,
    value: u8,
    /// Time since boot when written, and that boot's id.
    mono_ms: Option<i64>,
    boot_id: Option<String>,
}

/// What the segment written last says.
#[derive(Debug, Clone)]
struct LastSegment {
    /// The FC's last row (live, carried or restated).
    fc: Option<FcRow>,
    /// The segment's last row of any kind.
    end_ms: i64,
    /// Its write-ahead log was still there: not closed cleanly.
    unfinished: bool,
}

/// Seeds `state.fc_phase` from the recordings under `root` (the station's
/// recordings directory).
pub(crate) async fn seed_post_launch_hold(
    state: &AppState,
    root: &Path,
    clock: StartClock,
) -> Seed {
    if !fc_in_mode(state) {
        return Seed::NoFcInMode;
    }
    let last = match tokio::time::timeout(READ_LIMIT, last_segment(root)).await {
        Ok(Ok(last)) => last,
        Ok(Err(error)) => {
            log::warn!("FC post-launch seed: recording not readable ({error}); nothing seeded");
            return Seed::Unreadable(error);
        }
        Err(_) => {
            log::warn!("FC post-launch seed: recording read timed out; nothing seeded");
            return Seed::Unreadable("timed out".into());
        }
    };
    let Some(last) = last else {
        return Seed::NoRow;
    };
    let Some(fc) = &last.fc else {
        return Seed::NoRow;
    };
    let Some(phase) = crate::types::u8_to_flight_state(fc.value).filter(|p| post_launch(*p)) else {
        return Seed::NotPostLaunch;
    };
    if fc.at_ms < last.end_ms - END_SLACK_MS {
        return Seed::NotAtEnd {
            before_end_ms: last.end_ms - fc.at_ms,
        };
    }
    let age = age_ms(&clock, fc, last.end_ms);
    match age {
        Some(age_ms) if age_ms > SEED_WINDOW_MS => return Seed::TooOld { age_ms },
        Some(_) => {}
        None if !last.unfinished && !SEED_AFTER_CLEAN_STOP => return Seed::CleanStop,
        None => {}
    }
    state
        .fc_phase
        .seed_hold(crate::gse::automatic_generation(state), fc.value);
    let label = crate::mission_phase::detailed_label(phase);
    let when = match age {
        Some(age) => format!("{} min ago", age / 60_000),
        None => "the station restarted since, so its age cannot be judged".into(),
    };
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
        "Station started after the recording ended with the Flight Computer reporting {label} ({when}): automatic aborts, tank overpressure relief and the automatic supply closes stay off, and fills are refused, until {ends}. A manual Abort always goes through."
    );
    log::warn!("{message}");
    let _ = state.add_notification_with_persistence(message, true);
    Seed::Seeded { phase, age_ms: age }
}

/// How long ago recording stopped; None when it cannot be judged. In the
/// row's boot: by time since boot, from the FC row (at most [`END_SLACK_MS`]
/// before the end, so never younger than the stop). In another boot: not
/// judged. Without boot ids: by the wall clock, if it ran on.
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

fn modified(path: &Path) -> Option<SystemTime> {
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    [path.to_path_buf(), wal]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok())
        .max()
}

fn unfinished(path: &Path) -> bool {
    std::fs::metadata(format!("{}-wal", path.display())).is_ok_and(|meta| meta.len() > 0)
}

/// The newest segment that holds any row. Err only when segments exist and
/// none could be read.
async fn last_segment(root: &Path) -> Result<Option<LastSegment>, String> {
    let dir = crate::recording_store::rolling_dir(root);
    let candidates: Vec<(PathBuf, bool)> = tokio::task::spawn_blocking(move || {
        let mut segments: Vec<_> = crate::recording_store::scan_segments(&dir)
            .into_iter()
            .map(|segment| (modified(&segment.path), segment.start_ms, segment.path))
            .collect();
        segments.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
        segments
            .into_iter()
            .take(SEGMENTS_READ)
            .map(|(_, _, path)| {
                let unfinished = unfinished(&path);
                (path, unfinished)
            })
            .collect()
    })
    .await
    .map_err(|error| error.to_string())?;
    let mut last_error = None;
    for (path, unfinished) in &candidates {
        match read_segment(path).await {
            Ok(Some((end_ms, fc))) => {
                return Ok(Some(LastSegment {
                    fc,
                    end_ms,
                    unfinished: *unfinished,
                }));
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!("FC post-launch seed: {}: {error}", path.display());
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) => Err(error),
        None => Ok(None),
    }
}

type SegmentRows = Option<(i64, Option<FcRow>)>;

/// The segment's end (the later of its last telemetry row and its last FC
/// row, both station wall clock, taken in the order written; the
/// `flight_state` table can carry packet clocks) and its last FC row; None
/// when it holds neither.
async fn read_segment(path: &Path) -> Result<SegmentRows, String> {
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
        let telemetry: Option<i64> =
            sqlx::query_scalar("SELECT timestamp_ms FROM telemetry ORDER BY id DESC LIMIT 1")
                .fetch_optional(&pool)
                .await?;
        // Created with the first FC row: absent, there is none.
        let reports: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'fc_phase_report'",
        )
        .fetch_one(&pool)
        .await?;
        let fc = if reports > 0 {
            sqlx::query(
                "SELECT timestamp_ms, f_state, mono_ms, boot_id FROM fc_phase_report \
                 ORDER BY id DESC LIMIT 1",
            )
            .fetch_optional(&pool)
            .await?
            .map(|row| -> Result<Option<FcRow>, sqlx::Error> {
                let value: i64 = row.try_get("f_state")?;
                let Ok(value) = u8::try_from(value) else {
                    return Ok(None);
                };
                Ok(Some(FcRow {
                    at_ms: row.try_get("timestamp_ms")?,
                    value,
                    mono_ms: row.try_get("mono_ms")?,
                    boot_id: row.try_get("boot_id")?,
                }))
            })
            .transpose()?
            .flatten()
        } else {
            None
        };
        let end = match (telemetry, &fc) {
            (Some(t), Some(fc)) => t.max(fc.at_ms),
            (Some(t), None) => t,
            (None, Some(fc)) => fc.at_ms,
            (None, None) => return Ok(None),
        };
        Ok::<_, sqlx::Error>(Some((end, fc)))
    }
    .await;
    pool.close().await;
    result.map_err(|error| error.to_string())
}

/// Writes a carried row (`Tracker::carry_write`) if one is due. Returns
/// whether one was queued.
pub(crate) fn carry_forward_once(state: &AppState) -> bool {
    // A switch to a layout without the FC (a custom HITL layout, say) stops
    // a seeded hold counting within a second; one with it back resumes it.
    if state.fc_phase.seeded() {
        state.fc_phase.note_layout(&state.layout_expected_boards());
    }
    let Some(write) = state
        .fc_phase
        .carry_write(crate::gse::automatic_generation(state))
    else {
        return false;
    };
    match state
        .db_queue_tx
        .try_send(crate::telemetry_db::DbQueueItem::Write(write))
    {
        Ok(()) => true,
        Err(error) => {
            log::warn!("FC post-launch hold: carried row not queued: {error}");
            false
        }
    }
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
