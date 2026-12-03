//! Explicit, permission-gated Linux wall-clock updates. Never run a shell.
use crate::{auth::Permission, state::AppState};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize)]
pub struct ClockStatus {
    pub utc_ms: u64,
    pub network_utc_ms: Option<i64>,
    pub can_set_system_time: bool,
    pub set_system_time_permission: bool,
    pub system_time_unavailable_reason: Option<String>,
    /// The network time base (epoch, step policy, last step); `None` when
    /// time sync is not configured.
    pub network_time_base: Option<crate::types::NetworkTimeBase>,
}
#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum SyncRequest {
    Client { utc_ms: i64 },
    Network,
}

// SEDSnet already anchors a supplied full UTC reading to its monotonic clock
// and slews corrections. Remember which router has an operator-selected source
// so the one-second host-clock fallback cannot overwrite that selection.
static CLIENT_TIME_ROUTERS: std::sync::Mutex<Vec<std::sync::Weak<sedsnet::router::Router>>> =
    std::sync::Mutex::new(Vec::new());

/// Recovery replay floors use canonical network UTC, never receipt wall time.
/// Missing UTC must not produce a recovery request with a different clock domain.
pub(crate) fn required_control_network_utc_ms(
    router: &sedsnet::router::Router,
) -> sedsnet::TelemetryResult<u64> {
    router
        .network_time_ms()
        .filter(|timestamp| *timestamp != 0)
        .ok_or(sedsnet::TelemetryError::Io("network UTC is not available"))
}

/// A fresh control stamp: network UTC with the time-base epoch it was read
/// in, read together, for packets the station builds itself
/// (`Packet::with_time_epoch`).
pub(crate) fn required_control_network_stamp(
    router: &sedsnet::router::Router,
) -> sedsnet::TelemetryResult<crate::network_stamp::Stamp> {
    router
        .network_time_ms_with_epoch()
        .filter(|(timestamp, _)| *timestamp != 0)
        .map(|(timestamp, epoch)| crate::network_stamp::Stamp::new(epoch, timestamp as i64))
        .ok_or(sedsnet::TelemetryError::Io("network UTC is not available"))
}

/// Ordinary controls share the board's network clock once it is established.
/// Retain boot-time wall fallback so a manual Stop never needs clock sync.
/// This does not change receipt timestamps used for UI freshness or recording.
///
/// An RRLS follows the station's network time (and its epochs) like a board,
/// so its controls carry the same time base the boards judge them on.
pub(crate) fn control_packet_timestamp_ms(router: &sedsnet::router::Router) -> u64 {
    control_packet_stamp(router).ms.max(0) as u64
}

/// [`control_packet_timestamp_ms`] with its epoch: the wall-clock fallback is
/// labelled with the router's current epoch, as the router stamps it.
pub(crate) fn control_packet_stamp(
    router: &sedsnet::router::Router,
) -> crate::network_stamp::Stamp {
    required_control_network_stamp(router).unwrap_or_else(|_| {
        if crate::rrls::is_rrls() {
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                log::warn!("RRLS control stamped with the host wall clock: no network UTC yet");
            }
        }
        crate::network_stamp::Stamp::new(
            router.network_time_epoch(),
            crate::telemetry_task::get_current_timestamp_ms() as i64,
        )
    })
}

fn retain_live_client_sources(sources: &mut Vec<std::sync::Weak<sedsnet::router::Router>>) {
    sources.retain(|source| source.strong_count() != 0);
}

#[cfg(test)]
pub(crate) fn refresh_network_source(router: &sedsnet::router::Router, host_utc_ms: u64) {
    if client_source_holds(router) {
        return;
    }
    crate::telemetry_task::refresh_station_network_time_from_host_ms(router, host_utc_ms);
}

/// The periodic refresh: the station's host clock is read when it is
/// applied, after the step policy and the client-source check, so a refresh
/// that waited (a busy router worker, a lock, a stalled host) never feeds
/// the network clock an old reading. A reading taken before such a wait was
/// stale by the wait and, beyond the 1 s threshold, stepped the network
/// clock back and then forward again a second later (two new epochs).
pub(crate) fn refresh_network_source_now(router: &sedsnet::router::Router) {
    if client_source_holds(router) {
        return;
    }
    crate::telemetry_task::refresh_station_network_time(router);
}

/// Applies the step policy and reports whether an operator-selected client
/// source holds the clock (no host refresh then).
fn client_source_holds(router: &sedsnet::router::Router) -> bool {
    // The step policy follows the flight state even while an operator-selected
    // source holds the clock (a later operator set is judged against it).
    crate::telemetry_task::apply_timesync_step_policy(router);
    let mut sources = CLIENT_TIME_ROUTERS.lock().unwrap();
    retain_live_client_sources(&mut sources);
    if sources
        .iter()
        .any(|source| std::ptr::eq(source.as_ptr(), router))
    {
        // Keep the SDK's monotonic anchor and normal GPS/remote election.
        // A wall-clock refresh here would silently undo Use client time.
        return true;
    }
    false
}

#[cfg(test)]
fn client_source_selected(router: &Arc<sedsnet::router::Router>) -> bool {
    CLIENT_TIME_ROUTERS
        .lock()
        .unwrap()
        .iter()
        .any(|source| source.ptr_eq(&Arc::downgrade(router)))
}

fn select_client_network_source(
    router: &Arc<sedsnet::router::Router>,
    utc_ms: i64,
) -> Result<(), String> {
    let mut sources = CLIENT_TIME_ROUTERS.lock().unwrap();
    retain_live_client_sources(&mut sources);
    // Hold policy selection through SDK admission so a concurrent periodic
    // host refresh cannot win between the accepted update and source commit.
    set_network_utc(router, utc_ms)?;
    if !sources
        .iter()
        .any(|source| source.ptr_eq(&Arc::downgrade(router)))
    {
        sources.push(Arc::downgrade(router));
    }
    Ok(())
}

/// After the OS clock was set to `utc_ms`, the host clock is the source
/// again: hand it to the network clock and resume the one-second host refresh
/// instead of free-running from a one-off client set.
fn select_host_network_source(
    router: &Arc<sedsnet::router::Router>,
    utc_ms: i64,
) -> Result<(), String> {
    let mut sources = CLIENT_TIME_ROUTERS.lock().unwrap();
    retain_live_client_sources(&mut sources);
    set_network_utc(router, utc_ms)?;
    // A correction learned against the old host clock no longer applies.
    crate::telemetry_task::reset_absolute_time_correction();
    sources.retain(|source| !source.ptr_eq(&Arc::downgrade(router)));
    Ok(())
}

fn capability_from_linux_status(status: &str) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
        .is_some_and(|caps| caps & (1u64 << 25) != 0) // CAP_SYS_TIME
}

fn os_clock_unavailable_reason() -> Option<String> {
    if crate::flight_sim_runtime::enabled() {
        return Some("OS clock changes are unavailable in isolated FlightSim; simulated network UTC remains separate.".into());
    }
    if !cfg!(target_os = "linux") {
        return Some("OS clock updates require a Linux GroundStation or RRLS host.".into());
    }
    match std::fs::read_to_string("/proc/self/status") {
        Ok(status) if capability_from_linux_status(&status) => None,
        _ => Some("The service needs CAP_SYS_TIME. Run the native service as root and include CAP_SYS_TIME if systemd restricts capabilities.".into()),
    }
}

fn snapshot(permission: bool) -> ClockStatus {
    let unavailable = os_clock_unavailable_reason();
    ClockStatus {
        utc_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        network_utc_ms: crate::telemetry_task::recording_network_utc_ms(),
        can_set_system_time: permission && unavailable.is_none(),
        set_system_time_permission: permission,
        system_time_unavailable_reason: unavailable,
        network_time_base: crate::telemetry_task::network_time_base(),
    }
}
fn time_argument(utc: i64) -> Result<String, &'static str> {
    if !(1_577_836_800_000..4_102_444_800_000).contains(&utc) {
        return Err("Date must be between 2020 and 2100.");
    }
    // systemd's epoch format is independent of the machine's local timezone.
    Ok(format!("@{}.{:03}", utc / 1000, utc % 1000))
}
pub async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(e) => return e,
    };
    Json(snapshot(!p.anonymous && p.permissions.set_system_time)).into_response()
}
pub async fn sync(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<SyncRequest>,
) -> Response {
    let p = match crate::web::authorize_headers(&state, &headers, Permission::SetSystemTime).await {
        Ok(p) => p,
        Err(e) => return e,
    };
    if p.anonymous {
        return (
            StatusCode::UNAUTHORIZED,
            "Sign in with permission to set system time.",
        )
            .into_response();
    }
    let utc = match request {
        SyncRequest::Client { utc_ms } => utc_ms,
        SyncRequest::Network => match crate::telemetry_task::recording_network_utc_ms() {
            Some(utc) => utc,
            None => return (StatusCode::CONFLICT, "No complete network UTC is available. Wait for RF GPS time or use your device clock.").into_response(),
        },
    };
    match time_argument(utc) {
        Ok(_) => {}
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    }
    let Some(router) = state.topology_router.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Network router is not ready; the OS clock was not changed.",
        )
            .into_response();
    };
    if let Some(reason) = os_clock_unavailable_reason() {
        return (StatusCode::SERVICE_UNAVAILABLE, reason).into_response();
    }
    static UPDATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_guard) = UPDATE.try_lock() else {
        return (
            StatusCode::CONFLICT,
            "A clock update is already in progress.",
        )
            .into_response();
    };
    let before = snapshot(true).utc_ms;
    match update_os_and_network_time(utc, set_os_time, |utc| {
        select_host_network_source(router, utc)
    })
    .await
    {
        Ok(()) => {
            log::warn!(
                "System clock changed by {:?}: previous UTC ms={}, requested UTC ms={}",
                p.username,
                before,
                utc
            );
            Json(snapshot(true)).into_response()
        }
        Err(error) => {
            log::error!("System clock update rejected: {error}");
            (StatusCode::SERVICE_UNAVAILABLE, error).into_response()
        }
    }
}

/// Set the primary's SEDSnet UTC source without changing the host wall clock.
/// Authorization is independent of flight state and physical button interlocks.
pub async fn sync_network(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<SyncRequest>,
) -> Response {
    let principal = match crate::web::authorize_headers(&state, &headers, Permission::SetSystemTime)
        .await
    {
        Ok(principal) if !principal.anonymous => principal,
        Ok(_) => return (StatusCode::UNAUTHORIZED, "Sign in to set network UTC.").into_response(),
        Err(error) => return error,
    };
    let SyncRequest::Client { utc_ms } = request else {
        return (
            StatusCode::BAD_REQUEST,
            "Supply a complete UTC date and time.",
        )
            .into_response();
    };
    if crate::rrls::is_rrls() {
        let token = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        return crate::command_proxy::submit(
            &state,
            &principal,
            token,
            crate::command_proxy::Operation::NetworkUtc(utc_ms),
        )
        .await;
    }
    apply_authorized_network_utc(state, principal, utc_ms).await
}

/// The primary owns UTC policy for both local and authenticated proxy calls.
pub(crate) async fn apply_authorized_network_utc(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    utc_ms: i64,
) -> Response {
    if crate::rrls::is_rrls() || principal.anonymous || !principal.permissions.set_system_time {
        return (
            StatusCode::FORBIDDEN,
            "Primary network UTC authority required.",
        )
            .into_response();
    }
    let Some(router) = state.topology_router.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Network router is not ready.",
        )
            .into_response();
    };
    if let Err(error) = time_argument(utc_ms) {
        return (StatusCode::BAD_REQUEST, error).into_response();
    }
    if let Err(error) = select_client_network_source(router, utc_ms) {
        return (StatusCode::SERVICE_UNAVAILABLE, error).into_response();
    }
    log::info!(
        "Network UTC source set by {:?} to {utc_ms} ms",
        principal.username
    );
    Json(snapshot(true)).into_response()
}

/// Hands an operator, client or OS-set UTC to SEDSnet as the station's local
/// time source. SEDSnet decides: off by more than its step threshold (1 s) it
/// steps the network clock and starts a new time-base epoch, which followers
/// adopt within an exchange; otherwise, or while the station's step policy
/// inhibits steps (Armed through Recovery), it slews at the reference rate
/// followers track. The policy is refreshed first so the decision uses the
/// current flight state.
fn set_network_utc(router: &sedsnet::router::Router, utc_ms: i64) -> Result<(), String> {
    time_argument(utc_ms).map_err(str::to_string)?;
    crate::telemetry_task::apply_timesync_step_policy(router);
    admit_network_utc(router, utc_ms)
}

/// [`set_network_utc`] under the step policy already applied to `router`.
fn admit_network_utc(router: &sedsnet::router::Router, utc_ms: i64) -> Result<(), String> {
    time_argument(utc_ms).map_err(str::to_string)?;
    let before = router.timesync_status();
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            utc_ms as u64,
        ))
        .map_err(|error| format!("Network UTC source was not admitted: {error}"))?;
    // Read the clock once so an admitted first UTC anchors at once.
    let _ = router.network_time();
    crate::telemetry_task::log_network_time_step(router, before, "operator UTC");
    if let Some(status) = router.timesync_status()
        && !status.steps_allowed
        && status.offset_ns.unsigned_abs() > 1_000_000_000
    {
        log::warn!(
            "Network UTC is {} ms off the operator's time; steps are inhibited in this flight state, so it slews at the reference rate",
            status.offset_ns / 1_000_000
        );
    }
    Ok(())
}

#[cfg(test)]
mod network_tests;
/// Separately test the irreversible OS update and the fallible SDK admission.
/// No clock mutation occurs until validation and the explicit caller authorize it.
async fn update_os_and_network_time<F, Fut, N>(
    utc_ms: i64,
    set_os: F,
    set_network: N,
) -> Result<(), String>
where
    F: FnOnce(i64) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
    N: FnOnce(i64) -> Result<(), String>,
{
    time_argument(utc_ms).map_err(str::to_string)?;
    set_os(utc_ms).await?;
    set_network(utc_ms).map_err(|error| format!(
        "OS clock was updated, but the network UTC source was not accepted: {error}. Network corrections normally apply gradually."
    ))
}

#[cfg_attr(
    all(target_os = "linux", target_pointer_width = "64"),
    expect(
        clippy::useless_conversion,
        reason = "Keep fallible time_t conversion for 32-bit Linux timestamp range rejection"
    )
)]
async fn set_os_time(utc_ms: i64) -> Result<(), String> {
    time_argument(utc_ms).map_err(str::to_string)?;
    if let Some(reason) = os_clock_unavailable_reason() {
        return Err(reason);
    }
    #[cfg(target_os = "linux")]
    {
        let time = libc::timespec {
            tv_sec: (utc_ms / 1000).try_into().map_err(|_| {
                "Requested UTC is outside this platform's OS clock range.".to_string()
            })?,
            tv_nsec: ((utc_ms % 1000) * 1_000_000) as libc::c_long,
        };
        // CLOCK_REALTIME only: CLOCK_MONOTONIC and all process deadlines remain
        // unchanged. This syscall neither disables NTP nor invokes a shell.
        if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) } != 0 {
            return Err(format!(
                "OS clock was not changed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    Err("OS clock updates require a Linux host.".into())
}
#[cfg(test)]
mod tests;
