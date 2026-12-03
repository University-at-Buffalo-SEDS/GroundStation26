use super::*;
use crate::loadcell::{self, HistoryCalibration, LoadcellCalibrationFile};

const FIXTURE: &str = include_str!("../test-fixtures/loadcell-volts/fire-2026-11-17-loadcell.csv");
const CALIBRATION_V1: &str =
    include_str!("../test-fixtures/loadcell-volts/fire-2026-11-17-calibration-v1.json");

/// Rail limits of the station before load cells were volts (legacy raw):
/// KG1000 floor 0.0025, 2^23 codes on the raw scale, P6 +/-0.15 V.
fn legacy_rail(cfg: &LoadcellCalibrationFile, sensor: &str, raw: f32) -> bool {
    let high = (8_388_608.0 * 2.2104 / 16_777_216.0 * 2.0 / 16.0) as f32;
    match (sensor, cfg.kg50_input) {
        ("KG1000", _) => raw <= 0.0025 || raw >= high,
        ("KG50", loadcell::Kg50Input::P6Differential) => raw.abs() >= 0.15,
        _ => raw.abs() >= high,
    }
}

async fn legacy_recording() -> SqlitePool {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    // Recorded by the station before the change: no loadcell_units table.
    sqlx::query("CREATE TABLE telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, sender_id TEXT, data_type TEXT NOT NULL, values_json TEXT, payload_json TEXT)")
        .execute(&db).await.unwrap();
    for line in FIXTURE.lines().skip(1) {
        let cells: Vec<&str> = line.splitn(7, ',').collect();
        sqlx::query("INSERT INTO telemetry VALUES (?,?,?,?,?,?,?)")
            .bind(cells[0].parse::<i64>().unwrap())
            .bind(cells[1].parse::<i64>().unwrap())
            .bind(cells[2].parse::<i64>().unwrap())
            .bind(cells[3])
            .bind(cells[4])
            .bind(cells[5])
            .bind(cells[6].trim_matches('"'))
            .execute(&db)
            .await
            .unwrap();
    }
    db
}

/// The 2026-11-17 test-fire recording (KG1000 on AMP1 in legacy raw, KG50
/// on P6 in volts) replays with the same kg after the calibration file is
/// migrated, including the railed samples that carry no weight.
#[tokio::test]
async fn pre_volts_recording_replays_with_unchanged_kg() {
    crate::mode_suite!(TestFire);
    let db = legacy_recording().await;
    assert_eq!(
        crate::telemetry_db::loadcell_volts_from_id(&db).await,
        i64::MAX
    );
    let exported = export_from(&db).await.unwrap();
    let samples: Vec<Sample> = serde_json::from_value(exported["samples"].clone()).unwrap();
    let recorded: std::collections::BTreeMap<i64, f32> = FIXTURE
        .lines()
        .skip(1)
        .map(|line| line.splitn(7, ',').collect::<Vec<_>>())
        .filter(|cells| matches!(cells[4], "KG1000" | "KG50"))
        .map(|cells| {
            (
                cells[0].parse().unwrap(),
                cells[5].trim_matches(['[', ']']).parse().unwrap(),
            )
        })
        .collect();

    let old: LoadcellCalibrationFile = serde_json::from_str(CALIBRATION_V1).unwrap();
    assert_eq!(old.version, 1);
    let mut new = old.clone();
    loadcell::migrate_calibration(&mut new);
    assert_eq!(new.version, loadcell::CALIBRATION_VERSION);
    let mut replay = HistoryCalibration::new(
        new.clone(),
        &crate::fill_targets::FillTargetsConfig::default(),
        crate::types::FlightState::Startup,
    );
    let (mut weighed, mut railed, mut p6) = (0, 0, 0);
    for sample in samples
        .iter()
        .filter(|s| matches!(s.data_type.as_str(), "KG1000" | "KG50"))
    {
        let raw = recorded[&sample.id];
        let served = sample.values[0].unwrap();
        if sample.data_type == "KG1000" {
            assert_eq!(
                served,
                loadcell::legacy_raw_to_volts(raw),
                "id {}",
                sample.id
            );
        } else {
            assert_eq!(served, raw, "P6 KG50 was already volts (id {})", sample.id);
            p6 += 1;
        }
        let before = (!legacy_rail(&old, &sample.data_type, raw))
            .then(|| loadcell::calibrated_weight_kg(&old, &sample.data_type, raw))
            .flatten();
        let row = crate::types::TelemetryRow {
            timestamp_ms: sample.timestamp_ms,
            data_type: sample.data_type.clone(),
            sender_id: sample.sender_id.clone(),
            values: sample.values.clone(),
            over_range: 0,
            over_range_low: 0,
        };
        let after = replay.project(row)[1].values[0];
        match (before, after) {
            (Some(before), Some(after)) => {
                assert!(
                    (before - after).abs() <= 2e-3 + before.abs() * 2e-6,
                    "id {}: {before} kg before, {after} kg after",
                    sample.id
                );
                weighed += 1;
            }
            (None, None) => railed += 1,
            other => panic!("id {}: rail classification changed: {other:?}", sample.id),
        }
    }
    assert_eq!(weighed + railed, 222);
    assert_eq!(p6, 61);
    assert!(
        railed > 0 && weighed > 100,
        "{weighed} weighed, {railed} railed"
    );
}

#[tokio::test]
async fn recordings_made_after_the_change_are_served_unconverted() {
    let db = legacy_recording().await;
    crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
    let first = crate::telemetry_db::loadcell_volts_from_id(&db).await;
    let last_legacy: i64 = FIXTURE
        .lines()
        .last()
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(first, last_legacy + 1, "rows already recorded stay legacy");
    sqlx::query("INSERT INTO telemetry VALUES (?, 1794878858999, 1794878858990, 'DAQ', 'KG1000', '[0.25]', '[]')")
        .bind(first)
        .execute(&db).await.unwrap();
    // Reopening keeps the first mark.
    crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
    assert_eq!(
        crate::telemetry_db::loadcell_volts_from_id(&db).await,
        first
    );
    let exported = export_from(&db).await.unwrap();
    let last = exported["samples"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        (last["id"].as_i64(), last["values"][0].as_f64()),
        (Some(first), Some(0.25))
    );
    assert_eq!(exported["loadcell_units"], "adc_volts");
}

#[tokio::test]
async fn an_activated_sd_resolved_view_uses_its_own_mark() {
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, sender_id TEXT, data_type TEXT NOT NULL, values_json TEXT, payload_json TEXT)")
        .execute(&db).await.unwrap();
    crate::telemetry_db::mark_loadcell_volts(&db).await.unwrap();
    sqlx::query("CREATE TABLE sd_replay_telemetry (id INTEGER PRIMARY KEY, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, data_type TEXT NOT NULL, sender_id TEXT, values_json TEXT, payload_json TEXT, provenance_json TEXT NOT NULL)")
        .execute(&db).await.unwrap();
    crate::recording_sd::activate_resolved(&db).await.unwrap();
    // Resolved before the resolver converted legacy rows: all legacy raw.
    assert_eq!(
        crate::telemetry_db::loadcell_volts_from_id(&db).await,
        i64::MAX
    );
    sqlx::query("CREATE TABLE sd_replay_loadcell_units (id INTEGER PRIMARY KEY CHECK(id=1), unit TEXT NOT NULL)")
        .execute(&db).await.unwrap();
    assert_eq!(
        crate::telemetry_db::loadcell_volts_from_id(&db).await,
        i64::MIN
    );
}
