//! TEMPORARY: the HTFP chamber PT stands in for the DAQ chamber PT while the
//! DAQ board is being repaired (docs/integration/htfp-live-ingest.md section
//! 3.2). To remove it, delete this file, its `mod` line in `main.rs` and the
//! call sites that name `htfp_chamber_feed` (`htfp_live.rs`,
//! `burn_report/store.rs`, `burn_report/capture_inputs.rs`,
//! `recording_replay/sources.rs`); nothing else depends on it.
//!
//! * **Live.** While the chamber source rule (`htfp_live/chamber_source.rs`)
//!   uses the HTFP chamber PT and the DAQ publishes no
//!   `COMBUSTION_CHAMBER_PRESSURE` row at all (value or empty) for 1 s, each
//!   HTFP 20 ms display bin with a chamber value is also published and
//!   recorded as `COMBUSTION_CHAMBER_PRESSURE` from `DAQ`: the same psig, the
//!   HTFP sample's timestamp. The two sources never share the channel: one
//!   DAQ row stops the feed. Recorded rows carry [`PAYLOAD`] in
//!   `payload_json`; live, [`is_injected`] tells a fed row from the DAQ's.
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
use crate::state::AppState;
use crate::telemetry_db::{DbQueueItem, DbWrite};
use crate::types::TelemetryRow;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// The DAQ chamber channel the HTFP chamber PT is fed into.
pub const DATA_TYPE: &str = "COMBUSTION_CHAMBER_PRESSURE";
pub const SENDER: &str = "DAQ";
/// `payload_json` of every recorded fed row (attribution in recordings and
/// exports).
pub const PAYLOAD: &str = r#"{"fed_from":"HTFP"}"#;
/// The HTFP launch file's chamber rows in a replay, and their fed sender.
pub const SD_TYPE: &str = "HTFP_SD_CHAMBER_PRESSURE_V";
pub const SD_SENDER: &str = "HTFP_SD";
/// Fed rows are remembered as long as the reconnect cache keeps rows.
const REMEMBER_MS: i64 = 20 * 60 * 1000;
const REMEMBER_MAX: usize = 120_000;

#[derive(Debug, Default)]
pub(crate) struct Feed {
    /// Clock time of the DAQ's last own `COMBUSTION_CHAMBER_PRESSURE` row.
    daq_row_at: Option<i64>,
    /// (timestamp, value bits) of the rows fed live.
    fed: BTreeSet<(i64, u32)>,
    active: bool,
}

fn key(row: &TelemetryRow) -> Option<(i64, u32)> {
    let value = row.values.first().copied().flatten()?;
    Some((row.timestamp_ms, value.to_bits()))
}

impl Feed {
    /// A `COMBUSTION_CHAMBER_PRESSURE` row from `DAQ` that is the DAQ's own.
    pub(crate) fn observe_daq_row(&mut self, now: i64) {
        self.daq_row_at = Some(now);
    }

    /// Whether the HTFP chamber PT is fed now: the rule uses it and the DAQ
    /// chamber channel has been silent for 1 s.
    pub(crate) fn feeding(&self, choice: &Choice, now: i64) -> bool {
        choice.selected.source == rule::HTFP
            && !choice.daq_present
            && self.daq_row_at.is_none_or(|t| now - t > rule::ABSENT_MS)
    }

    /// The fed rows for these HTFP display rows (`HTFP_LIVE`, chamber value
    /// at index 4), remembered, and a message when the feed starts or stops.
    pub(crate) fn rows(
        &mut self,
        choice: &Choice,
        now: i64,
        htfp_rows: &[TelemetryRow],
    ) -> (Vec<TelemetryRow>, Option<String>) {
        let feeding = self.feeding(choice, now);
        let message = (feeding != self.active).then(|| {
            if feeding {
                "Chamber pressure: showing the HTFP chamber PT as the DAQ chamber pressure (temporary stand-in; the DAQ chamber channel is silent).".to_string()
            } else {
                "Chamber pressure: the HTFP chamber PT is no longer shown as the DAQ chamber pressure.".to_string()
            }
        });
        self.active = feeding;
        if !feeding {
            return (Vec::new(), message);
        }
        let rows: Vec<TelemetryRow> = htfp_rows
            .iter()
            .filter_map(|r| {
                let psi = r.values.get(4).copied().flatten()?;
                Some(TelemetryRow {
                    timestamp_ms: r.timestamp_ms,
                    data_type: DATA_TYPE.into(),
                    sender_id: SENDER.into(),
                    values: vec![Some(psi)],
                    over_range: 0,
                    over_range_low: 0,
                })
            })
            .collect();
        self.fed.extend(rows.iter().filter_map(key));
        if let Some(&(newest, _)) = self.fed.last() {
            self.fed = self.fed.split_off(&(newest - REMEMBER_MS, 0));
        }
        while self.fed.len() > REMEMBER_MAX {
            self.fed.pop_first();
        }
        (rows, message)
    }

    pub(crate) fn is_injected(&self, row: &TelemetryRow) -> bool {
        row.data_type == DATA_TYPE
            && row.sender_id == SENDER
            && key(row).is_some_and(|k| self.fed.contains(&k))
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
/// HTFP status's `chamber_stand_in`).
pub(crate) fn feeding(choice: &Choice, now: i64) -> bool {
    with(|feed| feed.feeding(choice, now))
}

/// A `COMBUSTION_CHAMBER_PRESSURE` row from `DAQ` that this feed made.
pub(crate) fn is_injected(row: &TelemetryRow) -> bool {
    row.data_type == DATA_TYPE && with(|feed| feed.is_injected(row))
}

/// Feeds an HTFP batch's display rows into the DAQ chamber channel when the
/// rule allows it: published like the HTFP's own rows, recorded with
/// [`PAYLOAD`] when the queue has room above the ingest's reserve. Returns
/// the operator message of a start or stop.
pub(crate) fn feed_live(
    state: &AppState,
    choice: &Choice,
    now: i64,
    htfp_rows: &[TelemetryRow],
    reserve: usize,
) -> Option<String> {
    let (rows, message) = with(|feed| feed.rows(choice, now, htfp_rows));
    for row in rows {
        if state.db_queue_tx.capacity() > reserve {
            let _ = state
                .db_queue_tx
                .try_send(DbQueueItem::Write(DbWrite::Telemetry {
                    timestamp_ms: row.timestamp_ms,
                    source_timestamp_ms: Some(row.timestamp_ms),
                    data_type: DATA_TYPE.into(),
                    sender_id: SENDER.into(),
                    values_json: crate::over_range::marked_values_json(&row.values),
                    payload_json: PAYLOAD.into(),
                }));
        }
        state.cache_recent_telemetry(row.clone());
        let _ = state.ws_tx.send(row);
    }
    message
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
