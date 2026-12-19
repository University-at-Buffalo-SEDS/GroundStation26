//! A capture folder's inputs: its recorded telemetry, the DAQ's and an
//! external board's SD launch files.
use super::*;

pub(super) async fn read_capture_telemetry(
    db_path: &Path,
    inputs: &mut Inputs,
) -> anyhow::Result<()> {
    use sqlx::Row;
    let url = format!("sqlite://{}?mode=ro", db_path.display());
    let pool = sqlx::SqlitePool::connect(&url).await?;
    let over_range = if crate::over_range::table_has_column(&pool, "telemetry").await {
        "over_range"
    } else {
        "NULL"
    };
    // TEMPORARY (htfp_chamber_feed): not the fed HTFP chamber rows.
    let not_fed = crate::htfp_chamber_feed::sql_not_fed(&pool).await;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT COALESCE(source_timestamp_ms, timestamp_ms) AS t, data_type, COALESCE(sender_id,'') AS sender, \
         COALESCE(values_json,'[]') AS v, {over_range} AS over_range FROM telemetry WHERE data_type IN \
         ('LOADCELL_WEIGHT_KG','LOADCELL_50_WEIGHT_KG','KG1000','KG50','PRESSURE_TRANSDUCER_CALIBRATED','COMBUSTION_CHAMBER_PRESSURE','VALVE_STATE','HTFP_LIVE') \
         {not_fed} ORDER BY t"
    )))
    .fetch_all(&pool)
    .await?;
    for row in rows {
        let mut values: Vec<Option<f64>> =
            serde_json::from_str(&row.get::<String, _>("v")).unwrap_or_default();
        let (mask, low) =
            crate::over_range::unpack(row.try_get::<Option<i64>, _>("over_range").ok().flatten());
        for (i, value) in values.iter_mut().enumerate().take(32) {
            if mask & (1 << i) != 0 {
                *value = Some(if low & (1 << i) != 0 {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                });
            }
        }
        inputs.push_gs(
            row.get::<i64, _>("t"),
            &row.get::<String, _>("data_type"),
            &row.get::<String, _>("sender"),
            &values,
        );
    }
    // Valve Board tank PT sensor fault reports (F/S/I) and its untrusted
    // reading reports (U), as the station recorded them
    // (gse::overpressure::board_warning).
    let faults: Vec<i64> = sqlx::query_scalar(
        "SELECT timestamp_ms FROM alerts WHERE message LIKE 'Valve Board overpressure sensor%' OR message LIKE 'Valve Board overpressure reading untrusted%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    inputs.vb_sensor_faults.extend(faults);
    pool.close().await;
    Ok(())
}

/// Network-UTC rows of the external boards' (HTFP) attached files, and the
/// role of the board's PT (`chamber` when any file says so, else `off` when
/// any file turns the tank PT off, else `ox_tank`).
pub(crate) fn external_rows(
    folder: &Path,
    manifest: &Manifest,
) -> (Vec<(Channel, Sample)>, chamber_source::PressureRole) {
    use chamber_source::PressureRole;
    let mut rows = Vec::new();
    let mut role = PressureRole::OxTank;
    for entry in manifest
        .board_sd
        .iter()
        .filter(|e| crate::recording_store::board_sd::EXTERNAL_BOARDS.contains(&e.board.as_str()))
    {
        // Uploads were checked; an unreadable role counts as off.
        let file_role = entry.sd_format.as_ref().map_or(PressureRole::OxTank, |f| {
            f.pressure_role().unwrap_or(PressureRole::Off)
        });
        role = match (role, file_role) {
            (PressureRole::Chamber, _) | (_, PressureRole::Chamber) => PressureRole::Chamber,
            (PressureRole::Off, _) | (_, PressureRole::Off) => PressureRole::Off,
            _ => PressureRole::OxTank,
        };
        let dir = folder
            .join(crate::recording_store::board_sd::BOARD_SD_DIR)
            .join(&entry.board);
        for name in std::iter::once(&entry.file).chain(entry.lead_up_file.iter()) {
            match merge::read_external_csv(&dir.join(name)) {
                Ok(mut r) => rows.append(&mut r),
                Err(error) => log::warn!("burn report: cannot read {name}: {error}"),
            }
        }
    }
    (rows, role)
}

/// Why the external boards' (HTFP) files give no KG50, for the `kg50_absent`
/// flag: a file says `kg50_absent=1`, or it has no `kg50_v` rows (noted when
/// its `# seds-sd-records` line lists `kg50_v` anyway). None when a file has
/// `kg50_v` rows or no external file is attached.
pub(crate) fn external_kg50_note(
    folder: &Path,
    manifest: &Manifest,
    rows: &[(Channel, Sample)],
) -> Option<String> {
    use crate::recording_store::board_sd::{BOARD_SD_DIR, EXTERNAL_BOARDS};
    let entries: Vec<_> = manifest
        .board_sd
        .iter()
        .filter(|e| EXTERNAL_BOARDS.contains(&e.board.as_str()))
        .collect();
    if let Some(entry) = entries
        .iter()
        .find(|e| e.sd_format.as_ref().is_some_and(|f| f.kg50_absent))
    {
        return Some(format!(
            "{} declares no calibrated KG50 (kg50_absent=1)",
            entry.file
        ));
    }
    if entries.is_empty() || rows.iter().any(|(c, _)| *c == Channel::Kg50) {
        return None;
    }
    let entry = entries[0];
    let path = folder
        .join(BOARD_SD_DIR)
        .join(&entry.board)
        .join(&entry.file);
    Some(if merge::records_list(&path, "kg50_v") {
        format!(
            "{} lists kg50_v in its # seds-sd-records line but has no kg50_v rows: treated as kg50_absent",
            entry.file
        )
    } else {
        format!("{} has no kg50_v rows (no calibrated KG50)", entry.file)
    })
}

pub(crate) fn daq_rows(folder: &Path, manifest: &Manifest) -> Vec<(Channel, Sample)> {
    let mut rows = Vec::new();
    for entry in manifest.board_sd.iter().filter(|e| e.board == "DAQ") {
        let dir = folder
            .join(crate::recording_store::board_sd::BOARD_SD_DIR)
            .join("DAQ");
        for name in std::iter::once(&entry.file).chain(entry.lead_up_file.iter()) {
            match merge::read_daq_csv(&dir.join(name)) {
                Ok(mut r) => rows.append(&mut r),
                Err(error) => log::warn!("burn report: cannot read {name}: {error}"),
            }
        }
    }
    rows
}
