//! Station start after a restart mid-flight: the FC's last FLIGHT_STATE on
//! record (the rolling recording, `recording_store`) seeds the post-launch
//! hold, so automatic aborts stay refused even if the FC is not heard
//! (Rylan 2026-12-26, Mac msg457).
//!
//! Seeded when the last FC FLIGHT_STATE row is Launch, a flight phase, Landed
//! or Recovery and no more than [`SEED_WINDOW_MS`] older than the station's
//! wall clock at start. If the age cannot be judged (the station clock is not
//! set, the row was stamped by an unset clock, or the row is newer than the
//! clock, e.g. a Pi without RTC that booted with an old time) it is seeded as
//! well, and the notification says why. The hold then lasts until the FC
//! reports a pre-launch phase, Reset all, or Launch is unlocked. A missing,
//! empty or unreadable recording seeds nothing (logged). The read is bounded
//! by [`READ_LIMIT`] and runs before the safety and telemetry tasks start.
use crate::state::AppState;
use crate::types::{Board, FlightState};
use sqlx::Row;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How old the last FC report may be to still hold at start (30 min).
pub(crate) const SEED_WINDOW_MS: u64 = 30 * 60 * 1000;
/// The whole read, all segments together.
const READ_LIMIT: Duration = Duration::from_millis(1500);
/// The newest segments read: a restart opens a new, empty one.
const SEGMENTS_READ: usize = 3;
/// Before this (2020-01-01 UTC) a wall clock is taken as not set.
const CLOCK_SET_MS: i64 = 1_577_836_800_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seed {
    /// No FC FLIGHT_STATE on record.
    NoRow,
    /// The last FC report is not a post-launch phase.
    NotPostLaunch,
    TooOld {
        age_ms: u64,
    },
    /// `age_ms` None: the clock could not judge it.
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
            Seed::NoRow => "no FC FLIGHT_STATE on record".into(),
            Seed::NotPostLaunch => "last FC report not post-launch".into(),
            Seed::TooOld { age_ms } => {
                format!("last FC post-launch report {} min old", age_ms / 60_000)
            }
            Seed::Seeded { phase, age_ms } => format!(
                "seeded from {} ({})",
                crate::mission_phase::detailed_label(*phase),
                age_ms.map_or("age unknown".into(), |age| format!("{} s old", age / 1000))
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

/// None when either clock is not set or the row is newer than now.
fn age_ms(now_ms: u64, row_ms: i64) -> Option<u64> {
    let now = i64::try_from(now_ms).ok()?;
    (now >= CLOCK_SET_MS && row_ms >= CLOCK_SET_MS && row_ms <= now).then(|| (now - row_ms) as u64)
}

/// Seeds `state.fc_phase` from the recordings under `root` (the station's
/// recordings directory). `now_ms`: the wall clock at start.
pub(crate) async fn seed_post_launch_hold(state: &AppState, root: &Path, now_ms: u64) -> Seed {
    let row = match tokio::time::timeout(READ_LIMIT, last_fc_flight_state(root)).await {
        Ok(Ok(row)) => row,
        Ok(Err(error)) => {
            log::warn!("FC post-launch seed: recording not readable ({error}); nothing seeded");
            return Seed::Unreadable(error);
        }
        Err(_) => {
            log::warn!("FC post-launch seed: recording read timed out; nothing seeded");
            return Seed::Unreadable("timed out".into());
        }
    };
    let Some((row_ms, value)) = row else {
        return Seed::NoRow;
    };
    let Some(phase) = crate::types::u8_to_flight_state(value) else {
        return Seed::NoRow;
    };
    if !post_launch(phase) {
        return Seed::NotPostLaunch;
    }
    let age = age_ms(now_ms, row_ms);
    if let Some(age_ms) = age
        && age_ms > SEED_WINDOW_MS
    {
        return Seed::TooOld { age_ms };
    }
    state
        .fc_phase
        .seed_hold(crate::gse::automatic_generation(state));
    let label = crate::mission_phase::detailed_label(phase);
    let when = match age {
        Some(age) => format!("{} min ago", age / 60_000),
        None => "at a time the station clock cannot judge (clock not set or behind)".into(),
    };
    let message = format!(
        "Station started after the Flight Computer last reported {label} ({when}, from the recording): automatic aborts stay off until the FC reports a pre-launch state, Reset all boards, or Launch is unlocked. A manual Abort always goes through."
    );
    log::warn!("{message}");
    state.add_notification(message);
    Seed::Seeded { phase, age_ms: age }
}

/// The newest FC FLIGHT_STATE row (receipt time, value) in the newest ring
/// segments. Err only when segments exist and none could be read.
async fn last_fc_flight_state(root: &Path) -> Result<Option<(i64, u8)>, String> {
    let dir = crate::recording_store::rolling_dir(root);
    let segments: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
        crate::recording_store::scan_segments(&dir)
            .into_iter()
            .rev()
            .take(SEGMENTS_READ)
            .map(|segment| segment.path)
            .collect()
    })
    .await
    .map_err(|error| error.to_string())?;
    let fc = Board::FlightComputer.sender_id();
    let fc_address = format!("@addr:{}", sedsnet::packet::sender_address_u32(fc));
    let mut newest: Option<(i64, u8)> = None;
    let mut last_error = None;
    let mut read = 0;
    for path in &segments {
        match read_segment(path, fc, &fc_address).await {
            Ok(row) => {
                read += 1;
                if let Some(row) = row
                    && newest.is_none_or(|(at, _)| row.0 > at)
                {
                    newest = Some(row);
                }
            }
            Err(error) => {
                log::warn!("FC post-launch seed: {}: {error}", path.display());
                last_error = Some(error);
            }
        }
    }
    match last_error {
        Some(error) if read == 0 => Err(error),
        _ => Ok(newest),
    }
}

async fn read_segment(
    path: &Path,
    fc: &str,
    fc_address: &str,
) -> Result<Option<(i64, u8)>, String> {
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
    let row = sqlx::query(
        "SELECT timestamp_ms, values_json FROM telemetry \
         WHERE data_type = 'FLIGHT_STATE' AND sender_id IN (?1, ?2) \
         ORDER BY timestamp_ms DESC LIMIT 1",
    )
    .bind(fc)
    .bind(fc_address)
    .fetch_optional(&pool)
    .await;
    pool.close().await;
    let Some(row) = row.map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let at: i64 = row.try_get("timestamp_ms").map_err(|e| e.to_string())?;
    let values: Option<String> = row.try_get("values_json").map_err(|e| e.to_string())?;
    let value = values
        .and_then(|json| serde_json::from_str::<Vec<Option<f64>>>(&json).ok())
        .and_then(|values| values.first().copied().flatten())
        .filter(|value| {
            value.is_finite() && *value >= 0.0 && *value <= 255.0 && value.fract() == 0.0
        })
        .map(|value| value as u8);
    Ok(value.map(|value| (at, value)))
}
