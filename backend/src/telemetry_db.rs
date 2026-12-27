use anyhow::Result;
use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions};
use sqlx::{Connection, Row, SqlitePool};
use std::fs;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::format_description::FormatItem;
use tokio::time::Duration;

pub mod read_pool;

pub const DEFAULT_TELEMETRY_DB_FILENAME: &str = "groundstation.db";

#[derive(Debug, Clone)]
pub enum DbWrite {
    Calibration {
        timestamp_ms: i64,
        sender_id: String,
        sensor_id: String,
        config_json: String,
    },
    FlightState {
        timestamp_ms: i64,
        state_code: i64,
    },
    /// One Flight Computer FLIGHT_STATE report as received (station wall
    /// clock), accepted by the station or not, or a carried/restated phase
    /// (`fc_phase::RowKind`): what a restart reads to seed the FC
    /// post-launch hold (`fc_phase::seed`).
    FcPhase {
        timestamp_ms: i64,
        f_state: i64,
        /// Time since boot (ms) and the boot id when written.
        mono_ms: Option<i64>,
        boot_id: Option<String>,
        /// `fc_phase::RowKind`: 0 live, 1 carried, 2 restated.
        kind: i64,
    },
    Message {
        id: u64,
        timestamp_ms: i64,
        message: String,
        action_label: Option<String>,
        action_cmd: Option<String>,
    },
    Telemetry {
        timestamp_ms: i64,
        source_timestamp_ms: Option<i64>,
        data_type: String,
        sender_id: String,
        values_json: Option<String>,
        payload_json: String,
    },
    Alert {
        timestamp_ms: i64,
        severity: String,
        message: String,
        condition: Option<crate::alert_conditions::ConditionLink>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingMode {
    Idle,
    Recording,
    Paused,
}

#[derive(Debug, Clone, Copy)]
pub enum RecordingCommand {
    /// Legacy fixture-only session controls. The always-on rolling recorder
    /// ignores StartNow and refuses Pause/Stop; no operator command reaches
    /// them.
    StartNow,
    // Constructed only by fixtures (see above); the recorder still handles them.
    #[cfg_attr(not(test), allow(dead_code))]
    Pause,
    #[cfg_attr(not(test), allow(dead_code))]
    Stop,
    /// Clear the live history: the rolling recorder opens a fresh segment
    /// instead of deleting rows.
    ResetAll,
    /// Close the current segment cleanly and open the next (power off/reboot).
    RotateSegment,
}

#[derive(Debug, Clone)]
pub enum DbQueueItem {
    Condition(crate::alert_condition_runtime::Work),
    Write(DbWrite),
    Control(RecordingCommand),
    EnsureRecording(std::sync::Arc<crate::fill_recording::EnsureRequest>),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct LaunchClockMsg {
    pub kind: LaunchClockKind,
    pub anchor_timestamp_ms: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LaunchClockKind {
    Idle,
    TMinus,
    TPlus,
}

impl LaunchClockMsg {
    pub fn idle() -> Self {
        Self {
            kind: LaunchClockKind::Idle,
            anchor_timestamp_ms: None,
            duration_ms: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RecordingStatusMsg {
    pub mode: RecordingModeWire,
    pub db_path: Option<String>,
    /// True while the always-on rolling recording owns the writer.
    #[serde(default)]
    pub always_on: bool,
    /// Event captures in progress (owned by `recording_store`).
    #[serde(default)]
    pub captures: Vec<crate::recording_store::CaptureBrief>,
}

impl RecordingStatusMsg {
    pub fn new(mode: RecordingModeWire, db_path: Option<String>) -> Self {
        Self {
            mode,
            db_path,
            always_on: false,
            captures: Vec::new(),
        }
    }
    /// A physical input or reference change would split a recording an
    /// operator started, or an event capture, into two scales. The always-on
    /// rolling store alone has no stop and notes the change by its stamp, so it
    /// never blocks one.
    pub fn blocks_physical_input_change(&self) -> bool {
        self.mode != RecordingModeWire::Idle && !(self.always_on && self.captures.is_empty())
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingModeWire {
    Idle,
    Recording,
    Paused,
}

impl From<RecordingMode> for RecordingModeWire {
    fn from(value: RecordingMode) -> Self {
        match value {
            RecordingMode::Idle => Self::Idle,
            RecordingMode::Recording => Self::Recording,
            RecordingMode::Paused => Self::Paused,
        }
    }
}

pub fn ensure_sqlite_db_file(path: &Path) -> Result<String> {
    if !path.exists() {
        fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
        fs::write(path, b"")?;
        gs_debug_println!("Created empty DB file: {}", path.display());
    }
    Ok(fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string())
}

fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

fn env_i64(name: &str, default: i64, min: i64, max: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

pub async fn apply_sqlite_pragmas(db: &SqlitePool) {
    let synchronous = std::env::var("GS_SQLITE_SYNCHRONOUS")
        .unwrap_or_else(|_| "FULL".to_string())
        .to_uppercase();
    let synchronous = match synchronous.as_str() {
        "OFF" | "NORMAL" | "FULL" | "EXTRA" => synchronous,
        _ => "NORMAL".to_string(),
    };

    let busy_timeout_ms = env_i64("GS_SQLITE_BUSY_TIMEOUT_MS", 5_000, 100, 120_000);
    let wal_autocheckpoint = env_i64("GS_SQLITE_WAL_AUTOCHECKPOINT", 1_000, 100, 100_000);
    let cache_kib = env_i64("GS_SQLITE_CACHE_SIZE_KIB", 32 * 1024, 1024, 512 * 1024);
    let cache_pages = -cache_kib;

    let pragmas = [
        "PRAGMA journal_mode=WAL;".to_string(),
        format!("PRAGMA synchronous={synchronous};"),
        "PRAGMA fullfsync=ON;".to_string(),
        "PRAGMA checkpoint_fullfsync=ON;".to_string(),
        "PRAGMA temp_store=MEMORY;".to_string(),
        format!("PRAGMA busy_timeout={busy_timeout_ms};"),
        format!("PRAGMA wal_autocheckpoint={wal_autocheckpoint};"),
        format!("PRAGMA cache_size={cache_pages};"),
    ];

    for stmt in pragmas {
        // Every interpolated value above is either allow-listed or parsed and
        // clamped as an integer before it becomes SQL.
        if let Err(err) = sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
            .execute(db)
            .await
        {
            log::error!("sqlite pragma failed ({stmt}): {err}");
        }
    }
}

pub async fn ensure_telemetry_schema(db: &SqlitePool) -> Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS telemetry (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_ms INTEGER NOT NULL,
            source_timestamp_ms INTEGER,
            data_type    TEXT    NOT NULL,
            sender_id    TEXT,
            values_json  TEXT,
            payload_json TEXT
        );
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_telemetry_timestamp_ms ON telemetry (timestamp_ms);",
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_telemetry_data_type_timestamp_ms ON telemetry (data_type, timestamp_ms DESC);",
    )
    .execute(db)
    .await?;

    let cols = sqlx::query("PRAGMA table_info(telemetry)")
        .fetch_all(db)
        .await?;
    let has_values_json = cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "values_json");
    if !has_values_json {
        sqlx::query("ALTER TABLE telemetry ADD COLUMN values_json TEXT")
            .execute(db)
            .await?;
    }
    let has_payload_json = cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "payload_json");
    if !has_payload_json {
        sqlx::query("ALTER TABLE telemetry ADD COLUMN payload_json TEXT")
            .execute(db)
            .await?;
    }
    let has_sender_id = cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "sender_id");
    if !has_sender_id {
        sqlx::query("ALTER TABLE telemetry ADD COLUMN sender_id TEXT")
            .execute(db)
            .await?;
    }
    let has_source_timestamp_ms = cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "source_timestamp_ms");
    if !has_source_timestamp_ms {
        sqlx::query("ALTER TABLE telemetry ADD COLUMN source_timestamp_ms INTEGER")
            .execute(db)
            .await?;
    }

    // Packed ADC over-range masks of the row's values (crate::over_range);
    // NULL when nothing is over range or the row predates over-range support.
    if !cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "over_range")
    {
        sqlx::query("ALTER TABLE telemetry ADD COLUMN over_range INTEGER")
            .execute(db)
            .await?;
    }

    mark_loadcell_volts(db).await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS alerts (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_ms INTEGER NOT NULL,
            severity     TEXT    NOT NULL,
            message      TEXT    NOT NULL
        );
        "#,
    )
    .execute(db)
    .await?;

    let alert_cols = sqlx::query("PRAGMA table_info(alerts)")
        .fetch_all(db)
        .await?;
    if !alert_cols
        .iter()
        .any(|row| row.get::<String, _>("name") == "condition_json")
    {
        sqlx::query("ALTER TABLE alerts ADD COLUMN condition_json TEXT")
            .execute(db)
            .await?;
    }

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS flight_state (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp_ms INTEGER NOT NULL,
            f_state      INTEGER NOT NULL
        );
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS messages (
            id           INTEGER PRIMARY KEY,
            timestamp_ms INTEGER NOT NULL,
            message      TEXT    NOT NULL,
            action_label TEXT,
            action_cmd   TEXT
        );
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_messages_timestamp_ms ON messages (timestamp_ms DESC);",
    )
    .execute(db)
    .await?;

    Ok(())
}

/// The Flight Computer's own FLIGHT_STATE reports (`DbWrite::FcPhase`), on
/// each change and at least every 5 s while it keeps reporting; `kind` 1 or
/// 2 marks a row that is not an FC report (`fc_phase::RowKind`). `mono_ms`
/// (time since boot) and `boot_id` judge a row's age at a start in the same
/// boot. Created with the first row, so a recording without FC reports keeps
/// its schema.
pub(crate) const FC_PHASE_REPORT_SCHEMA: &str = r#"
    CREATE TABLE IF NOT EXISTS fc_phase_report (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        timestamp_ms INTEGER NOT NULL,
        f_state      INTEGER NOT NULL,
        mono_ms      INTEGER,
        boot_id      TEXT,
        kind         INTEGER NOT NULL DEFAULT 0
    );
"#;

pub async fn open_telemetry_db(path: &Path) -> Result<(SqlitePool, String)> {
    let db_path = ensure_sqlite_db_file(path)?;
    let db = open_sqlite_pool(&format!("sqlite://{}", db_path)).await?;
    apply_sqlite_pragmas(&db).await;
    ensure_telemetry_schema(&db).await?;
    Ok((db, db_path))
}

/// The caller already owns a newly create_new-reserved file. On schema
/// failure close the actual pool before its owner removes that exact file.
pub(crate) async fn open_reserved_telemetry_db(path: &Path) -> Result<SqlitePool> {
    let db = open_sqlite_pool(&format!("sqlite://{}", path.display())).await?;
    apply_sqlite_pragmas(&db).await;
    if let Err(error) = ensure_telemetry_schema(&db).await {
        db.close().await;
        return Err(error);
    }
    Ok(db)
}

pub async fn open_in_memory_telemetry_db() -> Result<SqlitePool> {
    let db = open_sqlite_pool("sqlite::memory:").await?;
    apply_sqlite_pragmas(&db).await;
    ensure_telemetry_schema(&db).await?;
    Ok(db)
}

async fn open_sqlite_pool(url: &str) -> Result<SqlitePool> {
    Ok(SqlitePoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .connect(url)
        .await?)
}

pub fn session_db_path(base_dir: &Path, started_at_ms: i64) -> PathBuf {
    base_dir.join(format!(
        "groundstation_recording_{}.db",
        human_readable_session_stamp(started_at_ms)
    ))
}

pub(crate) fn human_readable_session_stamp(started_at_ms: i64) -> String {
    static FORMAT: &[FormatItem<'static>] = time::macros::format_description!(
        "[year]-[month]-[day]_[hour]-[minute]-[second]_[subsecond digits:3]"
    );

    let timestamp_ns = started_at_ms.checked_mul(1_000_000).map(i128::from);
    let Some(timestamp_ns) = timestamp_ns else {
        return started_at_ms.to_string();
    };
    match OffsetDateTime::from_unix_timestamp_nanos(timestamp_ns) {
        Ok(dt) => dt
            .format(FORMAT)
            .unwrap_or_else(|_| started_at_ms.to_string()),
        Err(_) => started_at_ms.to_string(),
    }
}

async fn exec_pragma_with_retry(
    db: &SqlitePool,
    stmt: &str,
    retries: usize,
    delay_ms: u64,
) -> Result<(), sqlx::Error> {
    for attempt in 0..retries {
        // Callers pass only the fixed PRAGMA statements below.
        match sqlx::query(sqlx::AssertSqlSafe(stmt)).execute(db).await {
            Ok(_) => return Ok(()),
            Err(err) => {
                if attempt + 1 >= retries {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
    Ok(())
}

// A successful SQL execution is not proof that SQLite checkpointed its WAL.
fn checkpoint_complete(row: Option<sqlx::sqlite::SqliteRow>) -> bool {
    let Some(row) = row else {
        return false;
    };
    match (
        row.try_get::<i64, _>(0),
        row.try_get::<i64, _>(1),
        row.try_get::<i64, _>(2),
    ) {
        (Ok(0), Ok(-1), Ok(-1)) => true, // SQLite reports no WAL.
        (Ok(0), Ok(log), Ok(done)) => log >= 0 && log == done,
        _ => false,
    }
}

async fn checkpoint_pool_with_retry(
    db: &SqlitePool,
    retries: usize,
    delay_ms: u64,
) -> Result<bool, sqlx::Error> {
    for attempt in 0..retries {
        match sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
            .fetch_optional(db)
            .await
        {
            Ok(row) => return Ok(checkpoint_complete(row)),
            Err(error) => {
                if attempt + 1 >= retries {
                    return Err(error);
                }
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
    Ok(false)
}

pub async fn flush_sqlite_journals(db: &SqlitePool) {
    let retries = env_usize("GS_SQLITE_SHUTDOWN_PRAGMA_RETRIES", 8, 1, 60);
    let delay_ms = env_i64("GS_SQLITE_SHUTDOWN_PRAGMA_RETRY_DELAY_MS", 120, 10, 5_000) as u64;

    match checkpoint_pool_with_retry(db, retries, delay_ms).await {
        Ok(true) => {}
        Ok(false) => log::warn!("sqlite WAL checkpoint is busy or unverified; journals retained"),
        Err(err) => {
            log::error!("sqlite wal_checkpoint(TRUNCATE) failed after {retries} attempts: {err}")
        }
    }
    if let Err(err) = exec_pragma_with_retry(db, "PRAGMA optimize;", retries, delay_ms).await {
        log::error!("sqlite PRAGMA optimize failed after {retries} attempts: {err}");
    }
}

/// SQLite owns journal cleanup. False means finalization was not verified;
/// it never authorizes a filesystem unlink or claims physical media durability.
pub async fn finalize_sqlite_after_pool_close(db_path: &str) -> bool {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(false);
    let mut conn = match SqliteConnection::connect_with(&options).await {
        Ok(conn) => conn,
        Err(error) => {
            log::error!(
                "failed to reopen sqlite db for finalization ({db_path}); journals retained: {error}"
            );
            return false;
        }
    };
    let busy_timeout_ok = match sqlx::query("PRAGMA busy_timeout=5000;")
        .execute(&mut conn)
        .await
    {
        Ok(_) => true,
        Err(error) => {
            log::error!("SQLite finalization busy_timeout failed: {error}");
            false
        }
    };
    let checkpoint_ok = match sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
        .fetch_optional(&mut conn)
        .await
    {
        Ok(row) => checkpoint_complete(row),
        Err(error) => {
            log::error!("SQLite finalization checkpoint failed: {error}");
            false
        }
    };
    if !checkpoint_ok {
        log::warn!(
            "SQLite finalization checkpoint busy or unverified ({db_path}); leaving journals to SQLite"
        );
        if let Err(error) = conn.close().await {
            log::error!("failed closing SQLite finalization connection: {error}");
        }
        return false;
    }
    let optimize_ok = match sqlx::query("PRAGMA optimize;").execute(&mut conn).await {
        Ok(_) => true,
        Err(error) => {
            log::error!("SQLite finalization optimize failed: {error}");
            false
        }
    };
    let retries = env_usize("GS_SQLITE_SHUTDOWN_PRAGMA_RETRIES", 8, 1, 60);
    let delay_ms = env_i64("GS_SQLITE_SHUTDOWN_PRAGMA_RETRY_DELAY_MS", 120, 10, 5_000) as u64;
    let mut delete_mode_verified = false;
    for attempt in 0..retries {
        match sqlx::query("PRAGMA journal_mode=DELETE;")
            .fetch_optional(&mut conn)
            .await
        {
            Ok(row) => {
                delete_mode_verified = row
                    .and_then(|row| row.try_get::<String, _>(0).ok())
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("delete"));
                break;
            }
            Err(error) => {
                if attempt + 1 >= retries {
                    log::error!("SQLite finalization journal_mode failed: {error}");
                } else {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }
    let close_ok = match conn.close().await {
        Ok(()) => true,
        Err(error) => {
            log::error!("failed closing SQLite finalization connection: {error}");
            false
        }
    };
    busy_timeout_ok && checkpoint_ok && optimize_ok && delete_mode_verified && close_ok
}

pub fn sqlite_sidecars_present(db_path: &str) -> Vec<String> {
    [".wal", ".shm", "-wal", "-shm", "-journal", ".journal"]
        .into_iter()
        .map(|suffix| format!("{db_path}{suffix}"))
        .filter(|p| Path::new(p).exists())
        .collect()
}

pub async fn close_and_finalize_sqlite(db: SqlitePool, db_path: &str) {
    // Finalization switches the journal mode: no reader may hold the file.
    read_pool::close_for(db_path, Duration::from_secs(2)).await;
    if !db.is_closed() {
        flush_sqlite_journals(&db).await;
        db.close().await;
    }
    if !finalize_sqlite_after_pool_close(db_path).await {
        log::warn!("SQLite finalization incomplete; recording and journals preserved: {db_path}");
    }
    let lingering = sqlite_sidecars_present(db_path);
    if !lingering.is_empty() {
        log::error!(
            "WARNING: SQLite sidecar files still present after shutdown cleanup: {}",
            lingering.join(", ")
        );
    }
}

/// A path and an empty snapshot do not establish exclusive file ownership.
/// Keep even empty recordings until a separately owned deletion protocol exists.
/// Callers retain their existing async interface and treat false as not deleted.
pub async fn delete_sqlite_if_empty(_db_path: &str) -> Result<bool> {
    Ok(false)
}

pub async fn recover_sqlite_sidecars_in_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("db") {
            continue;
        }
        let db_path = path.to_string_lossy().to_string();
        let sidecars = sqlite_sidecars_present(&db_path);
        if sidecars.is_empty() {
            continue;
        }
        log::info!("recovering sqlite sidecars for {}", path.display());
        if !finalize_sqlite_after_pool_close(&db_path).await {
            log::warn!("SQLite recovery incomplete; original journals preserved: {db_path}");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "telemetry_db/durability_tests.rs"]
mod durability_tests;
#[cfg(test)]
#[path = "telemetry_db/input_change_tests.rs"]
mod input_change_tests;

/// DAQ load-cell inputs (KG1000, AMP2 KG50) are ADC-pin volts from telemetry
/// row `first_volts_id` on. Rows before it, and every recording without this
/// table, were written on the DAQ's legacy raw scale. A database first opened
/// by this station version marks its next row id once; reopening keeps it.
pub async fn mark_loadcell_volts(db: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS loadcell_units (id INTEGER PRIMARY KEY CHECK(id=1), first_volts_id INTEGER NOT NULL, unit TEXT NOT NULL)",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO loadcell_units VALUES (1, (SELECT COALESCE(MAX(id), 0) + 1 FROM telemetry), 'adc_volts')",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// First telemetry row id whose load-cell values are volts. `i64::MAX` (every
/// row legacy raw) for a recording made before the change.
///
/// An activated SD-resolved view (`recording_sd::activate_resolved`) renumbers
/// rows, so the recording's mark does not apply to it: the resolver converts
/// legacy rows itself and marks the view `sd_replay_loadcell_units`. A view
/// resolved before that mark existed holds only legacy raw rows.
pub async fn loadcell_volts_from_id(db: &SqlitePool) -> i64 {
    let table_exists = |schema: &'static str, name: &'static str, kind: &'static str| {
        sqlx::query_scalar::<_, i64>(match schema {
            "temp" => "SELECT COUNT(*) FROM temp.sqlite_master WHERE type=? AND name=?",
            _ => "SELECT COUNT(*) FROM main.sqlite_master WHERE type=? AND name=?",
        })
        .bind(kind)
        .bind(name)
        .fetch_one(db)
    };
    if table_exists("temp", "telemetry", "view").await.unwrap_or(0) > 0 {
        let marked = table_exists("main", "sd_replay_loadcell_units", "table")
            .await
            .unwrap_or(0)
            > 0;
        return if marked { i64::MIN } else { i64::MAX };
    }
    if table_exists("main", "loadcell_units", "table")
        .await
        .unwrap_or(0)
        == 0
    {
        return i64::MAX;
    }
    sqlx::query_scalar::<_, i64>("SELECT first_volts_id FROM main.loadcell_units WHERE id=1")
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .unwrap_or(i64::MAX)
}
