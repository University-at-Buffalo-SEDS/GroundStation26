//! TEMPORARY: the HTFP chamber PT stood in for the DAQ chamber PT while the
//! DAQ board is being repaired (docs/integration/htfp-live-ingest.md section
//! 3.2). To remove it, delete this file, its `mod` line in `main.rs` and the
//! call sites that name `htfp_chamber_feed` (`htfp_live.rs`,
//! `burn_report/capture_inputs.rs`, `flight_review/motor.rs`,
//! `recording_replay/sources.rs`); nothing else depends on it.
//!
//! * **Live.** Nothing is fed any more: the UI shows the HTFP chamber PT for
//!   a silent DAQ chamber channel by the layout's `stand_ins`, with the
//!   HTFP's sender. [`feeding`] still says when that is the case (the HTFP
//!   status's `chamber_stand_in`). Rows recorded by the earlier live feed
//!   carry [`PAYLOAD`] in `payload_json` and stay out of the burn report,
//!   the flight review and the chamber rule.
//! * **Board SD.** In a merged (or SD-only) replay, an HTFP launch file's
//!   `chamber_pressure_v` rows (role `chamber`) also become
//!   `COMBUSTION_CHAMBER_PRESSURE` rows from `HTFP_SD`, unless the replay
//!   holds DAQ chamber readings.
//!
//! Display and record only. Fed rows never enter the telemetry task, so
//! nothing that acts (Abort, automatic abort, the DAQ's dead chamber PT check,
//! fill, the Launch gate, sequencing, alerts) can see them; the DAQ side of
//! the chamber source rule and the burn report skip them, so they never make
//! the DAQ chamber PT look present or healthy.
use crate::chamber_source as rule;
use crate::htfp_live::chamber_source::Choice;
use crate::recording_replay::sources::SdRow;
use crate::types::TelemetryRow;
use std::sync::Mutex;

/// The DAQ chamber channel the earlier live feed wrote into (data type; the
/// sender `DAQ` is named by the tests that build such recorded rows).
pub const DATA_TYPE: &str = "COMBUSTION_CHAMBER_PRESSURE";
#[cfg(test)]
pub const SENDER: &str = "DAQ";
/// `payload_json` of every recorded fed row (attribution in recordings and
/// exports).
pub const PAYLOAD: &str = r#"{"fed_from":"HTFP"}"#;
/// The HTFP launch file's chamber rows in a replay, and their fed sender.
pub const SD_TYPE: &str = "HTFP_SD_CHAMBER_PRESSURE_V";
pub const SD_SENDER: &str = "HTFP_SD";

#[derive(Debug, Default)]
pub(crate) struct Feed {
    /// Clock time of the DAQ's last own `COMBUSTION_CHAMBER_PRESSURE` row.
    daq_row_at: Option<i64>,
}

impl Feed {
    /// A `COMBUSTION_CHAMBER_PRESSURE` row from `DAQ` that is the DAQ's own.
    pub(crate) fn observe_daq_row(&mut self, now: i64) {
        self.daq_row_at = Some(now);
    }

    /// Whether the HTFP chamber PT stands in now: the rule uses it and the
    /// DAQ chamber channel has been silent for 1 s.
    pub(crate) fn feeding(&self, choice: &Choice, now: i64) -> bool {
        choice.selected.source == rule::HTFP
            && !choice.daq_present
            && self.daq_row_at.is_none_or(|t| now - t > rule::ABSENT_MS)
    }
}

static FEED: Mutex<Option<Feed>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Feed) -> R) -> R {
    let mut guard = FEED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(Feed::default))
}

/// The DAQ's own chamber pressure row arrived (live broadcast reader).
pub(crate) fn observe_daq_row(now: i64) {
    with(|feed| feed.observe_daq_row(now));
}

/// Whether the HTFP chamber PT stands in for the DAQ chamber PT now (the
/// HTFP status's `chamber_stand_in`). Live, the UI does the standing in
/// (layout `stand_ins`); no rows are written into the DAQ channel any more.
pub(crate) fn feeding(choice: &Choice, now: i64) -> bool {
    with(|feed| feed.feeding(choice, now))
}

/// A `COMBUSTION_CHAMBER_PRESSURE` row from `DAQ` that this feed made live:
/// none since the layout stand-ins replaced the live feed (recorded fed rows
/// are told apart by [`PAYLOAD`]). Kept for its caller in `htfp_live.rs`
/// until this module is removed.
pub(crate) fn is_injected(_row: &TelemetryRow) -> bool {
    false
}

/// SQL condition (with a leading `AND`) that leaves the fed rows out of a
/// `telemetry` table query; empty for a table without `payload_json`.
pub(crate) async fn sql_not_fed(db: &sqlx::SqlitePool) -> String {
    use sqlx::Row;
    let has_payload = sqlx::query("PRAGMA table_info(telemetry)")
        .fetch_all(db)
        .await
        .map(|cols| {
            cols.iter()
                .any(|c| c.try_get::<String, _>("name").ok().as_deref() == Some("payload_json"))
        })
        .unwrap_or(false);
    if has_payload {
        format!(" AND NOT (data_type='{DATA_TYPE}' AND COALESCE(payload_json,'')='{PAYLOAD}')")
    } else {
        String::new()
    }
}

/// The fed copies of an HTFP launch file's chamber rows in a replay.
pub(crate) fn sd_rows(rows: &[SdRow]) -> Vec<SdRow> {
    rows.iter()
        .filter(|r| r.sender_id == SD_SENDER && r.data_type == SD_TYPE)
        .map(|r| SdRow {
            data_type: DATA_TYPE.into(),
            ..r.clone()
        })
        .collect()
}

/// Whether a replay database holds DAQ chamber readings (telemetry or DAQ
/// SD, fed rows aside): then the HTFP SD rows are not fed.
pub(crate) async fn replay_has_daq_chamber(db: &sqlx::SqlitePool) -> anyhow::Result<bool> {
    let query = format!(
        "SELECT EXISTS(SELECT 1 FROM telemetry WHERE data_type='{DATA_TYPE}' AND sender_id IN ('DAQ','DAQ_SD') \
         AND (COALESCE(values_json,'[null]')<>'[null]' OR COALESCE(over_range,0)<>0){})",
        sql_not_fed(db).await
    );
    Ok(sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(query))
        .fetch_one(db)
        .await?)
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *FEED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

#[cfg(test)]
#[path = "htfp_chamber_feed_tests.rs"]
mod tests;
