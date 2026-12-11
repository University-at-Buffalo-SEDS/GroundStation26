//! Radio tunables from the environment and radio command/link logging.

use super::*;

pub(super) fn radio_follow_timeout_ms() -> u64 {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    *TIMEOUT_MS.get_or_init(|| env_usize("GS_RADIO_FOLLOW_TIMEOUT_MS", 4_500, 50, 20_000) as u64)
}
pub(super) fn radio_rx_poll_idle_ms() -> u64 {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    *TIMEOUT_MS.get_or_init(|| env_usize("GS_RADIO_RX_POLL_IDLE_MS", 2, 0, 50) as u64)
}
pub(super) fn radio_rx_poll_uplink_ms() -> u64 {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    *TIMEOUT_MS.get_or_init(|| env_usize("GS_RADIO_RX_POLL_UPLINK_MS", 0, 0, 10) as u64)
}
pub(super) fn radio_rx_poll_downlink_ms() -> u64 {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    *TIMEOUT_MS.get_or_init(|| env_usize("GS_RADIO_RX_POLL_DOWNLINK_MS", 1, 0, 20) as u64)
}
pub(super) fn radio_rx_packets_idle() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_usize("GS_RADIO_RX_PACKETS_IDLE", 16, 1, 128))
}
pub(super) fn radio_rx_packets_uplink() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_usize("GS_RADIO_RX_PACKETS_UPLINK", 1, 1, 16))
}
pub(super) fn radio_rx_packets_downlink() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_usize("GS_RADIO_RX_PACKETS_DOWNLINK", 16, 1, 256))
}
pub(super) fn radio_window_max_age_ms() -> u64 {
    static TIMEOUT_MS: OnceLock<u64> = OnceLock::new();
    *TIMEOUT_MS.get_or_init(|| env_usize("GS_RADIO_WINDOW_MAX_AGE_MS", 1_000, 50, 5_000) as u64)
}
pub(super) fn radio_tx_backlog_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_usize("GS_RADIO_TX_BACKLOG_LIMIT", 256, 1, 256))
}
pub(super) fn radio_tx_packets_per_window() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| env_usize("GS_RADIO_TX_PACKETS_PER_WINDOW", 5, 1, 128))
}
pub(super) fn radio_uplink_window_ms() -> u64 {
    static DELAY_MS: OnceLock<u64> = OnceLock::new();
    *DELAY_MS.get_or_init(|| env_usize("GS_RADIO_UPLINK_WINDOW_MS", 4_000, 500, 20_000) as u64)
}
pub(super) fn radio_flight_command_repeats() -> usize {
    1
}
pub(super) fn radio_uplink_turnaround_ms() -> u64 {
    static DELAY_MS: OnceLock<u64> = OnceLock::new();
    *DELAY_MS.get_or_init(|| env_usize("GS_RADIO_UPLINK_TURNAROUND_MS", 0, 0, 5_000) as u64)
}
pub(super) fn radio_uplink_tx_guard_ms() -> u64 {
    static DELAY_MS: OnceLock<u64> = OnceLock::new();
    *DELAY_MS.get_or_init(|| env_usize("GS_RADIO_UPLINK_TX_GUARD_MS", 150, 0, 1_000) as u64)
}
pub(super) fn radio_uplink_yield_grace_ms() -> u64 {
    static DELAY_MS: OnceLock<u64> = OnceLock::new();
    *DELAY_MS.get_or_init(|| env_usize("GS_RADIO_UPLINK_YIELD_GRACE_MS", 75, 0, 1_000) as u64)
}
pub(super) fn radio_air_bit_rate_bps() -> u64 {
    static BPS: OnceLock<u64> = OnceLock::new();
    // User-confirmed ATS2=64. UART remains 115200; RF firmware uses the same budget.
    *BPS.get_or_init(|| env_usize("GS_RADIO_AIR_BIT_RATE_BPS", 64_000, 300, 250_000) as u64)
}
pub(super) fn radio_air_frame_overhead_bytes() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| env_usize("GS_RADIO_AIR_FRAME_OVERHEAD_BYTES", 16, 0, 128) as u64)
}
pub(super) fn radio_tx_cooldown_ms() -> u64 {
    static DELAY_MS: OnceLock<u64> = OnceLock::new();
    *DELAY_MS.get_or_init(|| env_usize("GS_RADIO_TX_COOLDOWN_MS", 0, 0, 1_000) as u64)
}
pub(super) fn radio_air_budget(
    payload_len: usize,
    air_bps: u64,
    share_percent: u64,
    overhead: u64,
) -> Duration {
    let bytes = payload_len as u128 + 4 + overhead as u128;
    let bps = (air_bps as u128 * share_percent.clamp(1, 100) as u128 / 100).max(1);
    let ms = (bytes * 8 * 1_000).div_ceil(bps).min(u64::MAX as u128);
    Duration::from_millis(ms as u64)
}
pub(super) fn radio_air_time_for_payload(payload_len: usize) -> Duration {
    // Each end may consume 40% of the shared half-duplex link. Keep packets in
    // the bounded priority queue rather than flooding the modem without CTS.
    // With optional RRLS voice, two hosts may share the radio with RF.
    // 25% + 25% + RF's 40% leaves 10% for additional modem overhead.
    let voice_enabled = std::env::var("GS_RRLS_VOICE").as_deref() == Ok("1");
    let share = env_usize(
        "GS_RADIO_AIR_SHARE_PERCENT",
        if voice_enabled { 25 } else { 40 },
        1,
        100,
    ) as u64;
    radio_air_budget(
        payload_len,
        radio_air_bit_rate_bps(),
        share,
        radio_air_frame_overhead_bytes(),
    )
    .saturating_add(Duration::from_millis(radio_tx_cooldown_ms()))
}
pub(super) fn maybe_log_green_radio_command_send(worker_name: &str, payload: &[u8]) {
    if !crate::radio_diagnostics_enabled() {
        return;
    }
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return;
    };
    if pkt.data_type() != crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
        return;
    }
    let cmd_bytes = pkt.payload();
    let cmd_preview = cmd_bytes
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!(
        "\x1b[32m{worker_name} radio TX FlightCommand sender={} endpoints={:?} payload={}\x1b[0m",
        pkt.sender(),
        pkt.endpoints(),
        cmd_preview
    );
}
pub(in crate::telemetry_task) fn radio_command_log_line(
    event: &str,
    worker_name: &str,
    payload: &[u8],
) -> Option<String> {
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return None;
    };
    let ty = pkt.data_type();
    let is_command = [
        "VALVE_COMMAND",
        "FLIGHT_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_STATE",
        "ABORT",
    ]
    .into_iter()
    .any(|name| ty == crate::telemetry_schema::data_type(name));
    if !is_command {
        return None;
    }

    let payload_preview = pkt
        .payload()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    Some(format!(
        "{worker_name}: {event} {:?} sender={} endpoints={:?} payload={payload_preview}",
        pkt.data_type(),
        pkt.sender(),
        pkt.endpoints(),
    ))
}
pub(super) fn log_radio_command_event(event: &str, worker_name: &str, payload: &[u8]) {
    if !crate::radio_diagnostics_enabled() {
        return;
    }
    if let Some(message) = radio_command_log_line(event, worker_name, payload) {
        eprintln!("{message}");
    }
}
pub(super) fn log_link_control_send(worker_name: &str, payload: &[u8]) {
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return;
    };
    if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()
        && ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"]
            .iter()
            .any(|name| pkt.data_type() == crate::telemetry_schema::data_type(name))
    {
        log::info!(
            "full-bay control transport TX side={worker_name} sim={:?} type={:?} source_ms={} packet_id={:#x} owners={:?}",
            crate::simulation_clock_ms(),
            pkt.data_type(),
            pkt.timestamp(),
            pkt.packet_id(),
            serialize::peek_envelope(payload).map(|envelope| envelope.target_senders)
        );
    }
    if pkt.data_type() != crate::telemetry_schema::data_type("FLIGHT_STATE") {
        return;
    }
    let payload_preview = pkt
        .payload()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    // Success here means the transport accepted the packet; an RRLS observer
    // may deliberately discard it before any serial write.
    log::debug!(
        "link tx accepted side={worker_name} ty={:?} sender={} endpoints={:?} payload={payload_preview}",
        pkt.data_type(),
        pkt.sender(),
        pkt.endpoints(),
    );
}
pub(super) fn log_radio_packet_event(event: &str, worker_name: &str, payload: &[u8]) {
    if !crate::radio_diagnostics_enabled() {
        return;
    }
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return;
    };
    eprintln!(
        "{worker_name}: {event} {:?} sender={} endpoints={:?} payload_len={}",
        pkt.data_type(),
        pkt.sender(),
        pkt.endpoints(),
        pkt.payload().len(),
    );
}
pub(super) fn log_radio_uplink_available(worker_name: &str, credit: usize, backlog_len: usize) {
    if !crate::radio_diagnostics_enabled() {
        return;
    }
    eprintln!("{worker_name}: radio uplink grant credit={credit} queued_commands={backlog_len}");
}
pub(super) fn is_command_payload(payload: &[u8]) -> bool {
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return false;
    };
    let ty = pkt.data_type();
    [
        "VALVE_COMMAND",
        "FLIGHT_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_STATE",
        "ABORT",
    ]
    .into_iter()
    .any(|name| ty == crate::telemetry_schema::data_type(name))
}
pub(super) fn is_flight_command_payload(payload: &[u8]) -> bool {
    let Ok(pkt) = serialize::unpack_packet(payload) else {
        return false;
    };
    pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND")
}
