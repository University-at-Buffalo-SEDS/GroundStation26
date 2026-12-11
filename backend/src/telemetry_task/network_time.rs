//! Station network time: host/NTP sampling, time-sync step policy and router RX stamps.

use super::*;

#[cfg(test)]
pub(crate) fn refresh_host_network_time(router: &Router, utc_ms: u64) {
    let utc_ms = procedure_clock::for_wall(utc_ms).utc_ms();
    // Calendar range shared with DAQ's timestamped logging validation.
    if (315_532_800_000..4_354_819_200_000).contains(&utc_ms) {
        router.set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(utc_ms));
    }
}
pub(super) static ABSOLUTE_TIME: std::sync::LazyLock<
    std::sync::Mutex<crate::absolute_time::AbsoluteTime>,
> = std::sync::LazyLock::new(Default::default);
/// Loads the learned GPS reporting delay from (and persists it to) `dir`.
pub(crate) fn set_absolute_time_data_dir(dir: &std::path::Path) {
    *ABSOLUTE_TIME.lock().unwrap() = crate::absolute_time::AbsoluteTime::with_data_dir(dir);
}
/// Forgets the absolute correction after the operator set the host clock.
pub(crate) fn reset_absolute_time_correction() {
    ABSOLUTE_TIME.lock().unwrap().reset_correction();
}
/// Station host UTC in ns: the model clock in simulation (ms resolution, the
/// simulator's truth), else CLOCK_REALTIME at full resolution.
pub(super) fn host_utc_ns() -> i64 {
    if crate::simulation_clock_ms().is_some() {
        return (procedure_clock::now().utc_ms() as i64).saturating_mul(1_000_000);
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}
/// Host clock synchronized by NTP (the simulator's model clock is truth).
pub(super) fn host_clock_ntp_synced() -> bool {
    if crate::simulation_clock_ms().is_some() {
        return std::env::var("GS_SIM_HOST_NTP").map_or(true, |v| v != "0");
    }
    crate::absolute_time::host_ntp_synced()
}
/// The station's time status for the network topology message.
pub(crate) fn station_time_status() -> Option<crate::types::StationTimeStatus> {
    let status = NETWORK_TIME_ROUTER.get()?.timesync_status()?;
    let abs = absolute_time_status();
    Some(crate::types::StationTimeStatus {
        sync_state: status.state.code(),
        is_reference: status.is_reference,
        stratum: status.stratum,
        error_bound_us: (status.error_bound_ns != u64::MAX)
            .then_some(status.error_bound_ns / 1_000),
        utc_source: match abs.source {
            crate::absolute_time::AbsoluteSource::GpsPps => "gps_pps",
            crate::absolute_time::AbsoluteSource::Gps => "gps",
            crate::absolute_time::AbsoluteSource::Ntp => "ntp",
            crate::absolute_time::AbsoluteSource::Held => "held",
            crate::absolute_time::AbsoluteSource::Unsynced => "unsynced",
        }
        .to_string(),
        utc_bound_us: abs.bound_us,
        gps_delay_us: abs.gps_delay_us,
        gps_delay_learned: abs.gps_delay_learned,
        time_base: crate::types::NetworkTimeBase::from_status(&status),
    })
}
/// The station router's network time base for the clock status API.
pub(crate) fn network_time_base() -> Option<crate::types::NetworkTimeBase> {
    let status = NETWORK_TIME_ROUTER.get()?.timesync_status()?;
    Some(crate::types::NetworkTimeBase::from_status(&status))
}
/// Absolute-time source and bound for the UI ("UTC via GPS +-X ms").
pub(crate) fn absolute_time_status() -> crate::absolute_time::AbsoluteStatus {
    ABSOLUTE_TIME.lock().unwrap().status()
}
/// Feeds the station's UTC to SEDSnet once a second: host time plus the
/// absolute correction learned from RF GPS reports (or NTP, or held). A coarse
/// step re-anchors the network clock only when `absolute_time::may_step`
/// allows it; otherwise corrections slew.
pub(crate) fn refresh_station_network_time(router: &Router) {
    refresh_station_network_time_at(router, host_utc_ns());
}
/// The same, with the host clock read by the caller: `host_utc_ms` from the
/// same clock keeps the full nanosecond reading; another value (a caller's
/// own host time) is taken as given.
#[cfg(test)]
pub(crate) fn refresh_station_network_time_from_host_ms(router: &Router, host_utc_ms: u64) {
    let now_ns = host_utc_ns();
    let host_ns = if now_ns.div_euclid(1_000_000) == host_utc_ms as i64 {
        now_ns
    } else {
        (host_utc_ms as i64).saturating_mul(1_000_000)
    };
    refresh_station_network_time_at(router, host_ns);
}
pub(super) fn refresh_station_network_time_at(router: &Router, host_ns: i64) {
    refresh_station_network_time_sampled(router, host_ns, router.clock_now_ns());
}
/// `host_ns` read when the router's clock read `sampled_mono_ns`: whatever
/// this refresh waits for below (the absolute-time lock) is added back, so
/// the reading is applied for the instant it describes and a wait never
/// looks like a host clock step.
pub(super) fn refresh_station_network_time_sampled(
    router: &Router,
    host_ns: i64,
    sampled_mono_ns: u64,
) {
    let mut reports: Vec<(i64, u64)> = router
        .take_utc_reference_reports()
        .into_iter()
        .map(|r| (r.offset_ns, r.error_ns))
        .collect();
    let mut abs = ABSOLUTE_TIME.lock().unwrap();
    // Bootstrap: a station with no valid UTC of its own that follows an
    // anchored remote (RF leading with GPS while the Pi has no RTC) adopts
    // that time, then leads again with it.
    if let Some(status) = router.timesync_status()
        && !status.is_reference
        && status.state.is_synced()
        && let Some(net_ns) = router.network_time_ns()
        && net_ns >= sedsnet::timesync::TIMESYNC_UTC_FLOOR_MS as i128 * 1_000_000
    {
        // The leader is RF on raw NMEA time: like an RF report, its GPS delay
        // is still in it, and it is never PPS-grade from this path.
        let fed = host_ns.saturating_add(abs.correction_ns());
        reports.push((
            (net_ns as i64).saturating_sub(fed),
            status.error_bound_ns.saturating_add(20_000_000),
        ));
    }
    let may_step = apply_timesync_step_policy(router);
    let stepped = abs.update(crate::absolute_time::Inputs {
        now: std::time::Instant::now(),
        ntp_synced: host_clock_ntp_synced(),
        reports,
        may_step,
    });
    let status = abs.status();
    let correction_ns = abs.correction_ns();
    drop(abs);
    let waited_ns =
        i64::try_from(router.clock_now_ns().saturating_sub(sampled_mono_ns)).unwrap_or(i64::MAX);
    let utc_ns = host_ns
        .saturating_add(correction_ns)
        .saturating_add(waited_ns);
    // Never feed 1970 or a stale RTC-less boot time as UTC.
    if status.source == crate::absolute_time::AbsoluteSource::Unsynced
        && !(1_577_836_800_000_000_000..4_354_819_200_000_000_000).contains(&utc_ns)
    {
        return;
    }
    let before = router.timesync_status();
    // An absolute coarse set (absolute_time steps its correction beyond
    // 100 ms only while the policy allows a step) is applied as an explicit
    // step. Every other reading, including a host clock the operator or NTP
    // just set, is a plain local source: SEDSnet steps it beyond its 1 s
    // threshold (a new epoch) while steps are allowed and slews it otherwise.
    if stepped && router.step_local_network_time_ns(utc_ns) {
        log::warn!(
            "station UTC coarse-set by {} us ({:?})",
            status.correction_us,
            status.source
        );
    } else if let Some(t) = sedsnet::timesync::NetworkTime::from_unix_ns(i128::from(utc_ns)) {
        router.set_local_network_time(t.into());
    }
    log_network_time_step(router, before, "station host UTC");
    if let Some(diff) = status.gps_minus_ntp_us {
        log::debug!(
            "GPS UTC (delay {} us, {}) minus NTP host UTC: {diff} us",
            status.gps_delay_us,
            if status.gps_delay_learned {
                "learned"
            } else {
                "default"
            }
        );
    }
}
/// Applies the station's step policy to SEDSnet and returns it: local time
/// sources may step the network clock before any board is locked or in
/// Startup/Idle, never from Armed through Recovery (`absolute_time::may_step`).
/// Called before every local time source is handed to the router, so the
/// decision always uses the current flight state.
///
/// An RRLS never steps the network from its own host clock (a Pi without RTC,
/// maybe hours off): it carries the station's time base through a station
/// outage, and its local corrections slew.
pub(crate) fn apply_timesync_step_policy(router: &Router) -> bool {
    let allowed = !crate::rrls::is_rrls()
        && crate::absolute_time::may_step(
            crate::network_variables::flight_state(),
            crate::network_health::any_board_time_locked(),
        );
    router.set_timesync_steps_allowed(allowed);
    allowed
}
/// Logs a step (or epoch change) SEDSnet made since `before` was read.
pub(crate) fn log_network_time_step(
    router: &Router,
    before: Option<sedsnet::timesync::TimeSyncStatus>,
    source: &str,
) {
    let Some(after) = router.timesync_status() else {
        return;
    };
    if before.is_none_or(|before| before.steps != after.steps)
        && let Some(step) = after.last_step
    {
        log::warn!(
            "network time stepped by {} ms from {source} ({}), epoch {} -> {}",
            step.delta_ns / 1_000_000,
            step.reason.name(),
            step.from_epoch,
            step.to_epoch
        );
    }
}
/// When received bytes were read, for time sync receive stamps: the
/// simulator's model clock (the router's clock there) or a host instant.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RxReadStamp {
    pub(super) at: std::time::Instant,
    pub(super) model_ms: Option<u64>,
}
impl RxReadStamp {
    pub(crate) fn now() -> Self {
        Self {
            at: std::time::Instant::now(),
            model_ms: crate::simulation_clock_ms(),
        }
    }
}
/// The read instant on `router`'s monotonic clock.
pub(crate) fn router_rx_ns(router: &Router, stamp: RxReadStamp) -> u64 {
    match stamp.model_ms {
        Some(ms) => ms.saturating_mul(1_000_000),
        None => router
            .clock_now_ns()
            .saturating_sub(stamp.at.elapsed().as_nanos().min(u64::MAX as u128) as u64),
    }
}
/// Reports a radio frame's transmit completion to SEDSnet so a time sync
/// frame is stamped when its last byte left the UART (not when it was
/// queued). `model_end_us` is the simulated wire's stop time; on hardware the
/// write has drained (tcdrain) when this runs. `trailing_bytes` were written
/// after this frame in the same write. Other frames cost a length compare.
pub(crate) fn note_frame_written(
    side: Option<sedsnet::router::RouterSideId>,
    frame: &[u8],
    model_end_us: Option<u64>,
    trailing_bytes: usize,
    baud: u32,
) {
    let (Some(side), Some(router)) = (side, NETWORK_TIME_ROUTER.get()) else {
        return;
    };
    if frame.len() > 128 {
        return;
    }
    let end_ns = model_end_us.map_or_else(|| router.clock_now_ns(), |us| us.saturating_mul(1_000));
    let trailing_ns =
        (trailing_bytes as u64).saturating_mul(10_000_000_000) / u64::from(baud.max(1));
    router.note_frame_sent(side, frame, end_ns.saturating_sub(trailing_ns));
}
pub fn set_network_time_router(router: Arc<Router>) {
    let _ = NETWORK_TIME_ROUTER.set(router);
}
/// The station router network time is judged on (set at boot).
pub(crate) fn network_time_router() -> Option<&'static Router> {
    NETWORK_TIME_ROUTER.get().map(|router| router.as_ref())
}
pub(crate) fn recording_network_utc_ms() -> Option<i64> {
    NETWORK_TIME_ROUTER
        .get()?
        .network_time()?
        .unix_time_ms?
        .try_into()
        .ok()
}
/// The Valve Board tank pressure of a packet: the psi of a valid reading, NaN
/// for an invalid one (NaN on the wire, negative, or at the 2000 psi clamp),
/// None when the packet carries no value. The overpressure monitor needs the
/// invalid ones: they drop its trust in the series.
pub(crate) fn valve_pressure_psi(packet: &Packet) -> Option<f32> {
    let value = telemetry_f32_values(packet)?.first().copied()?;
    Some(
        value
            .filter(|psi| crate::gse::overpressure::valid_psi(*psi))
            .unwrap_or(f32::NAN),
    )
}
pub(crate) fn displayed_network_utc_ms() -> i64 {
    recording_network_utc_ms().unwrap_or_else(|| get_current_timestamp_ms() as i64)
}
pub(super) fn build_launch_packet(
    router: &Router,
    kind: &str,
    owner: &str,
    payload: &[u8],
) -> sedsnet::TelemetryResult<Packet> {
    Packet::new(
        crate::telemetry_schema::data_type(kind),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint(owner),
        ],
        &router.sender(),
        crate::system_clock::control_packet_timestamp_ms(router),
        Arc::from(payload),
    )
}
pub(super) fn vent_valve_known_open_for_launch(state: &Arc<AppState>) -> bool {
    effective_umbilical_valve_state(state, ValveBoardCommands::NormallyOpenOpen as u8) == Some(true)
}
pub(super) fn warn_launch_blocked_by_vent_valve(state: &Arc<AppState>) {
    emit_notification_warning(
        state,
        "Vent valve is still reported open. Close it before initiating the launch sequence.",
    );
}
/// HITL runs with whichever boards are on the bench. Normally the Valve
/// Board's sequence status starts the T-clock; with no Valve Board on the
/// network nothing would, so the station starts it when it sends Launch.
pub(super) fn start_hitl_launch_clock_without_valve_board(state: &Arc<AppState>) {
    if !crate::runtime_mode::is_hitl() {
        return;
    }
    let valve = crate::board_abort::BOARDS
        .iter()
        .position(|b| *b == crate::types::Board::ValveBoard);
    if valve.is_some_and(|i| crate::board_abort::present_mask(state) & (1 << i) == 0) {
        start_launch_clock_from_valve_sequence_status(state);
    }
}
pub(super) fn start_launch_clock_from_valve_sequence_status(state: &Arc<AppState>) {
    if crate::gse::cold_flow::active(state) {
        return;
    }
    if matches!(
        state.launch_clock_snapshot().kind,
        LaunchClockKind::TMinus | LaunchClockKind::TPlus
    ) {
        return;
    }

    // The countdown takes over from the pending Launch: start it first, so
    // there is no instant at which neither holds station mode changes.
    let now_ms = procedure_clock::timestamp_ms();
    state.set_launch_clock(launch_countdown_clock(now_ms));
    state.clear_launch_sequence_command_pending();

    gs_debug_println!(
        "Valve-board sequence started launch clock; T-0 in {} ms",
        crate::state::LAUNCH_COUNTDOWN_DURATION_MS
    );
}
pub(super) fn transition_launch_clock_to_t_plus_from_pilot_open(state: &Arc<AppState>) {
    if crate::gse::cold_flow::active(state) {
        return;
    }
    if state.launch_clock_snapshot().kind != LaunchClockKind::TMinus {
        return;
    }

    state.set_launch_clock(LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(procedure_clock::timestamp_ms()),
        duration_ms: None,
    });
    gs_debug_println!("Pilot valve open status received; launch clock switched to T+");
}
pub(super) async fn handle_local_ground_station_launch_command(
    state: Arc<AppState>,
    router: Arc<Router>,
    launch_revision: Option<u64>,
) {
    send_local_ground_station_launch(state, router, launch_revision, None).await;
}
