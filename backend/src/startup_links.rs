//! Startup helpers: auth sessions, the shutdown signal and opening comms links.

use super::*;

/// Creates or upgrades the auth session table used by token-based login.
pub(super) async fn ensure_auth_sessions_table(db: &sqlx::SqlitePool) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS auth_sessions (
            token             TEXT PRIMARY KEY,
            username          TEXT NOT NULL,
            session_type      TEXT NOT NULL,
            can_view_data     INTEGER NOT NULL,
            can_send_commands INTEGER NOT NULL,
            allowed_commands_json TEXT NOT NULL DEFAULT '[]',
            created_at_ms     INTEGER NOT NULL,
            expires_at_ms     INTEGER NOT NULL
        );
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS media_obs_key (
            slot INTEGER PRIMARY KEY CHECK(slot=1), key_id TEXT NOT NULL, digest BLOB NOT NULL
        )",
    )
    .execute(db)
    .await?;

    let session_columns = sqlx::query("PRAGMA table_info(auth_sessions);")
        .fetch_all(db)
        .await?;
    let has_allowed_commands_json = session_columns.iter().any(|row| {
        row.get::<String, _>("name")
            .eq_ignore_ascii_case("allowed_commands_json")
    });
    if !has_allowed_commands_json {
        sqlx::query(
            "ALTER TABLE auth_sessions ADD COLUMN allowed_commands_json TEXT NOT NULL DEFAULT '[]';",
        )
            .execute(db)
            .await?;
    }

    // Rows from before session tokens were hashed: store only the digest.
    let hashed = crate::auth::hash_raw_session_rows(db).await?;
    if hashed > 0 {
        log::info!("auth sessions: replaced {hashed} stored token(s) with their digest");
    }

    crate::web::disconnections::initialize(db).await?;
    crate::web::alert_reviews::initialize(db).await?;
    Ok(())
}
/// Waits for process termination signals and then fan-outs the app-wide shutdown request.
pub(super) async fn shutdown_signal(state: Arc<AppState>) {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            log::error!("failed to install Ctrl+C handler: {err}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                log::error!("failed to install SIGTERM handler: {err}");
            }
        }
    };

    // An accepted station mode switch takes the same clean shutdown path.
    #[cfg(unix)]
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
        _ = station_mode_switch::restart_requested() => {
            log::info!("station mode switch requested a clean restart");
        }
    }

    #[cfg(not(unix))]
    tokio::select! {
        _ = ctrl_c => {}
        _ = station_mode_switch::restart_requested() => {}
    }

    if state.request_shutdown() {
        log::info!("shutdown requested from signal handler");
    }
}
pub(super) fn open_primary_link(link: &CommsLinkConfig) -> anyhow::Result<Box<dyn CommsDevice>> {
    let device = open_link(link)?;
    if matches!(
        link,
        CommsLinkConfig::Serial { .. }
            | CommsLinkConfig::RaspberryPiGpioUart { .. }
            | CommsLinkConfig::CustomSerial { .. }
    ) {
        Ok(Box::new(rrls_radio::RecoveryRadio::from_open(
            link.clone(),
            device,
        )?))
    } else {
        Ok(device)
    }
}
/// The AV-bay radio. The RFD modem check runs once, before the first open.
pub(super) fn open_av_bay_primary_link(
    link: &CommsLinkConfig,
) -> anyhow::Result<Box<dyn CommsDevice>> {
    let device = rrls_radio::open_av_bay_link(link)?;
    if matches!(
        link,
        CommsLinkConfig::Serial { .. }
            | CommsLinkConfig::RaspberryPiGpioUart { .. }
            | CommsLinkConfig::CustomSerial { .. }
    ) {
        Ok(Box::new(rrls_radio::RecoveryRadio::from_open_av_bay(
            link.clone(),
            device,
        )?))
    } else {
        Ok(device)
    }
}
pub(super) fn open_rocket_comms(
    link: &CommsLinkConfig,
) -> (Arc<Mutex<Box<dyn CommsDevice>>>, bool) {
    if rrls::is_rrls() {
        return (
            Arc::new(Mutex::new(Box::new(rrls_radio::RecoveryRadio::new_av_bay(
                link.clone(),
            )))),
            false,
        );
    }
    match open_av_bay_primary_link(link) {
        Ok(r) => {
            gs_debug_println!("Rocket comms online");
            (Arc::new(Mutex::new(r)), true)
        }
        Err(e) => {
            gs_debug_println!("Rocket comms missing, using DummyComms: {}", e);
            // {e:#}: the whole cause chain (the OS error behind "failed to configure serial port")
            log::warn!(
                "AV bay link unavailable: {e:#}. Setup hint: {}",
                startup_failure_hint(link)
            );
            // RUNTIME-MODE-BOOT: links open once at start. Normal refuses to
            // start without them; the other modes use a stand-in, and a later
            // switch into Normal is refused while a stand-in exists
            // (comms::dummy_links).
            if runtime_mode::is_normal() || runtime_mode::is_igt() {
                panic!("Rocket comms missing and testing mode not enabled")
            }
            (
                Arc::new(Mutex::new(Box::new(DummyComms::new("Rocket Comms")))),
                false,
            )
        }
    }
}
pub(super) fn open_umbilical_comms(
    link: &CommsLinkConfig,
) -> (Arc<Mutex<Box<dyn CommsDevice>>>, bool) {
    match open_primary_link(link) {
        Ok(r) => {
            gs_debug_println!("Umbilical comms online");
            (Arc::new(Mutex::new(r)), true)
        }
        Err(e) => {
            gs_debug_println!("Umbilical comms missing, using DummyComms: {}", e);
            log::warn!(
                "Fill box link unavailable: {e}. Setup hint: {}",
                startup_failure_hint(link)
            );
            // RUNTIME-MODE-BOOT: links open once at start. Normal refuses to
            // start without them; the other modes use a stand-in, and a later
            // switch into Normal is refused while a stand-in exists
            // (comms::dummy_links).
            if runtime_mode::is_normal() || runtime_mode::is_igt() {
                panic!("Umbilical comms missing and testing mode not enabled")
            }
            (
                Arc::new(Mutex::new(Box::new(DummyComms::new("Umbilical Comms")))),
                false,
            )
        }
    }
}
