//! Station start after a restart mid-flight: the Flight Computer's last
//! FLIGHT_STATE report on record seeds the post-launch hold, so automatic
//! aborts stay refused even if the FC is not heard (Rylan 2026-12-26, Mac
//! msg457).
//!
//! What is read: the `fc_phase_report` table of the rolling recording
//! (`recording_store`), where every FC FLIGHT_STATE report is recorded as
//! received (station wall clock), accepted by the station or not, on each
//! change and at least every 5 s. Only the segment that was being written when
//! the station stopped counts: the newest segment that holds any row, newest
//! by file modification time (filename stamp as the tie-break).
//!
//! When it seeds, all of:
//! - that segment's last FC report is Launch, a flight phase, Landed or
//!   Recovery;
//! - it is no more than [`END_SLACK_MS`] older than the segment's last row of
//!   any kind: the FC was still reporting it when recording stopped. Both
//!   stamps come from the same clock run, so this holds whatever the clock
//!   says now;
//! - and the stop was recent. If the computer has not restarted since the
//!   segment's last row (its uptime reaches back past it), the wall clock ran
//!   on without a jump: the last row must be at most [`SEED_WINDOW_MS`] old.
//!   Otherwise (the computer restarted, the uptime is unknown, the clock is
//!   not set, or it is behind the recording) the wall clock cannot judge: a
//!   Pi without a real-time clock boots at the time fake-hwclock saved. Then
//!   it seeds only if the segment was left unfinished (its write-ahead log is
//!   still there): a crash or a power loss mid-session. A clean stop or
//!   restart finalizes the segment.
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
/// How much older than the segment's last row the FC's last report may be.
/// The FC is recorded at least every 5 s while it reports.
pub(crate) const END_SLACK_MS: i64 = 30_000;
/// The whole read, all segments together.
const READ_LIMIT: Duration = Duration::from_millis(1500);
/// The newest segments looked at for the one written last.
const SEGMENTS_READ: usize = 4;
/// Before this (2020-01-01 UTC) a wall clock is taken as not set.
const CLOCK_SET_MS: i64 = 1_577_836_800_000;

/// The station's clocks at start.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StartClock {
    /// Wall clock (ms since the epoch).
    pub(crate) now_ms: u64,
    /// How long the computer has been up (ms); None when unknown.
    pub(crate) uptime_ms: Option<u64>,
}

impl StartClock {
    /// The wall clock and `/proc/uptime`.
    pub(crate) fn read() -> Self {
        let uptime_ms = std::fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| (seconds * 1000.0) as u64);
        Self {
            now_ms: crate::telemetry_task::get_current_timestamp_ms(),
            uptime_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seed {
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

/// What the segment written last says.
#[derive(Debug, Clone, Copy)]
struct LastSegment {
    /// The FC's last report: receipt time and value.
    fc: Option<(i64, u8)>,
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
    let Some((fc_ms, value)) = last.fc else {
        return Seed::NoRow;
    };
    let Some(phase) = crate::types::u8_to_flight_state(value).filter(|p| post_launch(*p)) else {
        return Seed::NotPostLaunch;
    };
    if fc_ms < last.end_ms - END_SLACK_MS {
        return Seed::NotAtEnd {
            before_end_ms: last.end_ms - fc_ms,
        };
    }
    let age = continuous_age_ms(clock, last.end_ms);
    match age {
        Some(age_ms) if age_ms > SEED_WINDOW_MS => return Seed::TooOld { age_ms },
        Some(_) => {}
        None if !last.unfinished => return Seed::CleanStop,
        None => {}
    }
    state
        .fc_phase
        .seed_hold(crate::gse::automatic_generation(state));
    let label = crate::mission_phase::detailed_label(phase);
    let when = match age {
        Some(age) => format!("{} min ago", age / 60_000),
        None => "the recording was left unfinished; its age cannot be judged".into(),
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
        "Station started after the Flight Computer last reported {label} ({when}, from the recording): automatic aborts stay off until {ends}. A manual Abort always goes through."
    );
    log::warn!("{message}");
    let _ = state.add_notification_with_persistence(message, true);
    Seed::Seeded { phase, age_ms: age }
}

/// The age of `end_ms` when the wall clock ran on since then without a
/// restart of the computer; None when it cannot be judged.
fn continuous_age_ms(clock: StartClock, end_ms: i64) -> Option<u64> {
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

type SegmentRows = Option<(i64, Option<(i64, u8)>)>;

/// The segment's last row time (telemetry or FC report, both station wall
/// clock; the `flight_state` table can carry packet clocks) and its last FC
/// report; None when it holds no row.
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
        // Created with the first FC report: absent, there is none.
        let reports: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'fc_phase_report'",
        )
        .fetch_one(&pool)
        .await?;
        let end: Option<i64> = sqlx::query_scalar(if reports > 0 {
            "SELECT MAX(t) FROM (\
             SELECT MAX(timestamp_ms) AS t FROM telemetry \
             UNION ALL SELECT MAX(timestamp_ms) FROM fc_phase_report)"
        } else {
            "SELECT MAX(timestamp_ms) FROM telemetry"
        })
        .fetch_one(&pool)
        .await?;
        let Some(end) = end else {
            return Ok(None);
        };
        if reports == 0 {
            return Ok(Some((end, None)));
        }
        let fc = sqlx::query(
            "SELECT timestamp_ms, f_state FROM fc_phase_report \
             ORDER BY timestamp_ms DESC, id DESC LIMIT 1",
        )
        .fetch_optional(&pool)
        .await?
        .map(|row| -> Result<Option<(i64, u8)>, sqlx::Error> {
            let at: i64 = row.try_get("timestamp_ms")?;
            let value: i64 = row.try_get("f_state")?;
            Ok(u8::try_from(value).ok().map(|value| (at, value)))
        })
        .transpose()?
        .flatten();
        Ok::<_, sqlx::Error>(Some((end, fc)))
    }
    .await;
    pool.close().await;
    result.map_err(|error| error.to_string())
}
