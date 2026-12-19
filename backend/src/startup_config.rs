//! Startup configuration: network delivery tuning, the simulation clock, validation waits and diagnostic switches.

use super::*;

pub(super) fn network_delivery_tuning() -> sedsnet::config::RuntimeTuningConfig {
    // Radio schema frames are bounded to 256 bytes. At the configured
    // 40% share of a 64 kbps link, one framed chunk takes under 90 ms.
    // Retry at 400 ms, 12 attempts: a 4.8 s window, still at least the 4.5 s
    // a schema transfer needs.
    // With air turn-taking an ACK can wait up to one 200 ms AV-bay turn, so the
    // bench-calibrated model (FirmwareSimulator docs/rfd-air-scheduling.md)
    // puts spurious resends at 4.8% for 400 ms against 56% for 250 ms.
    sedsnet::config::RuntimeTuningConfig {
        // Embedded peers omit the zstd decoder. Header templates still reduce
        // link overhead, but canonical payloads must remain decodable there.
        payload_compress_threshold: usize::MAX,
        reliable_retransmit_ms: env_usize("GS_RELIABLE_RETRANSMIT_MS", 400, 100, 5000) as u32,
        reliable_max_retries: 11,
        // The end-to-end reliable window is ONE pool shared by every side.
        // At the SDK default (32), commands to slow or unreachable radio
        // boards, each held for the delivery window (then 4.5 s), filled it and
        // starved the wired umbilical boards: their commands and recovery
        // queries waited for slots and answered only in bursts, every 4–8 s.
        // A larger pool keeps room for the umbilical while the radio backs
        // up; each entry stays bounded by the network memory budget below.
        reliable_max_end_to_end_pending: env_usize("GS_RELIABLE_MAX_E2E_PENDING", 1024, 32, 8192),
        ..Default::default()
    }
}
pub(super) fn network_memory_config() -> sedsnet::config::RuntimeMemoryConfig {
    // This is a ceiling, not a preallocation. Keep physical transport queues
    // short so a stalled radio cannot turn extra host RAM into command latency.
    let budget = env_usize(
        "GS_NETWORK_MEMORY_BUDGET_BYTES",
        2 * 1024 * 1024 * 1024,
        1024 * 1024,
        2 * 1024 * 1024 * 1024,
    );
    sedsnet::config::RuntimeMemoryConfig::new(budget, 4096, 4096, 1.25)
        .expect("bounded host network memory configuration")
}
pub(super) const RADIO_SIDE_MAX_FRAME_BYTES: usize = 192;
pub(super) fn network_router_time_divisor() -> u64 {
    std::env::var("GS_SIM_ROUTER_TIME_DIVISOR")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1)
}
pub(super) static SIMULATION_CLOCK_PATH: std::sync::OnceLock<Option<std::path::PathBuf>> =
    std::sync::OnceLock::new();
pub(super) static SIMULATION_CLOCK_LAST: AtomicU64 = AtomicU64::new(0);
pub(super) static SIMULATION_CLOCK_VALID: AtomicBool = AtomicBool::new(false);
pub(super) static SIMULATION_CLOCK_SAMPLE: AtomicU64 = AtomicU64::new(0);
// A configured model source is one coherent observation, including its existing
// SDK clamp and diagnostic publication. Physical/no-file clocks never take this.
pub(super) static SIMULATION_CLOCK_OBSERVATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// No filesystem access: used only after the existing SDK clock sampled its source.
pub(super) fn cached_simulation_clock_sample() -> Option<(Option<u64>, u64)> {
    match SIMULATION_CLOCK_PATH.get()? {
        None => Some((None, 0)),
        Some(_) if SIMULATION_CLOCK_VALID.load(Ordering::Acquire) => Some((
            Some(SIMULATION_CLOCK_LAST.load(Ordering::Acquire)),
            SIMULATION_CLOCK_SAMPLE.load(Ordering::Acquire),
        )),
        Some(_) => None,
    }
}
pub(super) fn simulation_clock_ms() -> Option<u64> {
    let path = SIMULATION_CLOCK_PATH
        .get_or_init(|| {
            // RUNTIME-MODE-BOOT: the clock source is chosen once, at the first
            // sample (during start), from the boot mode. A station clock must not
            // change source in process; GS_SIM_CLOCK_FILE is set only by the
            // simulator qualification harness, which never switches modes.
            if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
                std::env::var_os("GS_SIM_CLOCK_FILE").map(std::path::PathBuf::from)
            } else {
                None
            }
        })
        .as_ref()?;
    // Serialize only an explicitly configured simulator source. An older parsed
    // value must not race a newer fetch_max and impersonate source rollback.
    // A path is configured only in HITL or simulator builds (see above).
    let (_source_guard, source_poisoned) = match SIMULATION_CLOCK_OBSERVATION.lock() {
        Ok(guard) => (guard, false),
        Err(error) => (error.into_inner(), true),
    };
    // The guard remains held through the complete source/clamp/cache/finish
    // observation. Poison never clears: return the existing clamp but invalidate
    // this observation, preserving the original fail-closed recovery fence.
    let final_observation = final_proof_clock::begin_model_observation();
    let (value, valid, raw) = if source_poisoned {
        (SIMULATION_CLOCK_LAST.load(Ordering::Relaxed), false, None)
    } else {
        read_simulation_clock_details(path, &SIMULATION_CLOCK_LAST)
    };
    SIMULATION_CLOCK_VALID.store(valid, Ordering::Release);
    let _ = SIMULATION_CLOCK_SAMPLE.try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
        value.checked_add(1)
    });
    final_observation.finish(value, raw);
    Some(value)
}
#[cfg(test)]
pub(super) fn read_simulation_clock(
    path: &std::path::Path,
    last: &std::sync::atomic::AtomicU64,
) -> u64 {
    read_simulation_clock_observed(path, last).0
}
#[cfg(test)]
pub(super) fn read_simulation_clock_observed(
    path: &std::path::Path,
    last: &std::sync::atomic::AtomicU64,
) -> (u64, bool) {
    let (value, valid, _) = read_simulation_clock_details(path, last);
    (value, valid)
}
pub(super) fn read_simulation_clock_details(
    path: &std::path::Path,
    last: &std::sync::atomic::AtomicU64,
) -> (u64, bool, Option<u64>) {
    #[cfg(test)]
    if crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim") {
        final_proof_clock::tests::before_source_read(path);
    }
    // Preserve the SDK clock's existing read/parse/monotonic clamp exactly.
    // Raw input is retained ONLY for final recovery-proof eligibility.
    if let Ok(text) = std::fs::read_to_string(path)
        && let Ok(value) = text.trim().parse::<u64>()
    {
        last.fetch_max(value, Ordering::Relaxed);
        return (last.load(Ordering::Relaxed), true, Some(value));
    }
    (last.load(Ordering::Relaxed), false, None)
}
/// A point in network time: the clock the router runs on (the simulator's
/// model clock, else wall time divided by GS_SIM_ROUTER_TIME_DIVISOR, which
/// is one on a station). Measured with `validation_elapsed_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ValidationInstant {
    pub(super) wall: Instant,
    pub(super) simulated_ms: Option<u64>,
}
impl ValidationInstant {
    pub(super) fn now() -> Self {
        Self {
            wall: Instant::now(),
            simulated_ms: simulation_clock_ms(),
        }
    }
}
pub(super) fn validation_elapsed_ms(started: ValidationInstant) -> u64 {
    elapsed_network_ms(started, simulation_clock_ms())
}
fn elapsed_network_ms(started: ValidationInstant, simulated_now: Option<u64>) -> u64 {
    if let (Some(start), Some(now)) = (started.simulated_ms, simulated_now) {
        return now.saturating_sub(start);
    }
    u64::try_from(started.wall.elapsed().as_millis()).unwrap_or(u64::MAX)
        / network_router_time_divisor()
}
/// The router's last sample of the simulator's model clock, without reading
/// the source again (no file access, no final-proof observation): for station
/// timers such as FLIGHT_STATE_SETTLE that sit on the Abort path.
fn cached_model_ms() -> Option<u64> {
    cached_simulation_clock_sample().and_then(|(model_ms, _)| model_ms)
}
/// `ValidationInstant::now` from the router's cached model-clock sample.
pub(super) fn network_instant_now() -> ValidationInstant {
    ValidationInstant {
        wall: Instant::now(),
        simulated_ms: cached_model_ms(),
    }
}
/// `validation_elapsed_ms` from the router's cached model-clock sample.
pub(super) fn network_elapsed_ms(started: ValidationInstant) -> u64 {
    elapsed_network_ms(started, cached_model_ms())
}
pub(super) fn validation_latency_limit_ms(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}
pub(super) async fn wait_for_validation_idle(router: &sedsnet::router::Router) -> bool {
    let started = ValidationInstant::now();
    loop {
        let stats = router.export_runtime_stats();
        if stats.reliable.end_to_end_pending_destination_count == 0 {
            log::info!(
                "full-bay prior reliable traffic drained before managed-variable measurement: {} ms",
                validation_elapsed_ms(started)
            );
            return true;
        }
        if validation_elapsed_ms(started) >= 30_000 {
            log::error!(
                "full-bay prior reliable traffic did not drain: tx={}, pending={}",
                stats.queues.tx_len,
                stats.reliable.end_to_end_pending_destination_count
            );
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
/// Follows one round's reliable delivery to completion. A missed latency
/// bound is logged (and fails the run's latency assertions) but never ends
/// the observation early, and the caller keeps going: the later rounds are
/// what bring every board to the final values.
///
/// Called right after the round's writes: the station's own latest value of
/// each type is the round's write, and only those packets' ACKs are the
/// round's. A later write of the same type (the FLIGHT_STATE settle re-send,
/// a recovery re-send) is a separate delivery, not this round's latency; a
/// round write held behind an earlier one stays pending itself and counts.
pub(super) async fn wait_for_validation_reliable_delivery(
    router: &sedsnet::router::Router,
    label: &str,
    tx_before: &[(sedsnet::config::DataType, u64)],
) -> crate::validation_delivery::RoundDelivery {
    use crate::validation_delivery::{DeliveryStep, DeliveryTracker, RoundDelivery};
    let started = ValidationInstant::now();
    let round_packets = tx_before
        .iter()
        .map(|(ty, _)| {
            let id = router.own_network_variable(*ty).map(|p| p.packet_id());
            (*ty, id)
        })
        .collect::<Vec<_>>();
    let latency_limit_ms =
        validation_latency_limit_ms("GS_SIM_MANAGED_VARIABLE_MAX_LATENCY_MS", 2_500);
    let timeout_ms = std::env::var("GS_SIM_RELIABLE_ACK_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(30_000);
    let minimum_observation_ms = std::env::var("GS_SIM_MANAGED_VARIABLE_SETTLE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1_000);
    // A 100 ms wall poll can report a sub-500 ms model receipt after its
    // deadline. Sample more closely in simulation; keep the source clock,
    // minimum observation period and delivery limit unchanged.
    let poll_interval = if started.simulated_ms.is_some() {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(100)
    };
    let mut tracker = DeliveryTracker::new(latency_limit_ms, minimum_observation_ms, timeout_ms);
    let mut deadline_reported = false;
    let mut last_pending = Vec::new();
    loop {
        let stats = router.export_runtime_stats();
        let details = router.export_reliable_pending_stats();
        let pending: usize = details
            .iter()
            .filter(|entry| {
                crate::validation_delivery::is_round_packet(
                    &round_packets,
                    entry.data_type,
                    entry.packet_id,
                )
            })
            .map(|entry| entry.pending_destinations.len())
            .sum();
        if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some() && details != last_pending {
            log::info!("full-bay reliable pending for {label}: {details:?}");
            last_pending.clone_from(&details);
        }
        let transmission_counts = tx_before
            .iter()
            .map(|(expected, before)| {
                let now = stats
                    .sides
                    .iter()
                    .flat_map(|side| side.data_types.iter())
                    .filter(|kind| kind.data_type == *expected)
                    .map(|kind| kind.tx_packets)
                    .sum::<u64>();
                (*expected, *before, now)
            })
            .collect::<Vec<_>>();
        let elapsed_ms = validation_elapsed_ms(started);
        // Test the round's actual transmissions and destination ACKs. A busy
        // telemetry/schema queue is not a missing ACK, and need not be empty
        // for controls to complete under continuous network load.
        let delivered = pending == 0
            && transmission_counts
                .iter()
                .all(|(_, before, after)| after > before);
        match tracker.observe(elapsed_ms, delivered) {
            DeliveryStep::Waiting => {}
            DeliveryStep::DeadlineMissed => {
                deadline_reported = true;
                log::error!(
                    "full-bay reliable delivery missed latency deadline for {label}: {elapsed_ms} ms > {latency_limit_ms} ms, {pending} destination ACK(s) pending, per-type tx before/after={transmission_counts:?}, round packets={round_packets:?}, pending deliveries={details:?}; still following the round"
                );
            }
            DeliveryStep::Done(outcome @ RoundDelivery::WithinBound { delivery_ms }) => {
                log::info!(
                    "full-bay managed-variable latency within bound: {delivery_ms} ms <= {latency_limit_ms} ms ({label}); observed for {elapsed_ms} ms; first completion recorded; per-type tx before/after={transmission_counts:?}; round packets={round_packets:?}"
                );
                return outcome;
            }
            DeliveryStep::Done(outcome @ RoundDelivery::Late { delivery_ms }) => {
                if deadline_reported {
                    // The miss is already on record; this only says the
                    // round settled (ACK or retry exhaustion).
                    log::warn!(
                        "full-bay reliable delivery for {label} settled late at {delivery_ms} ms (bound {latency_limit_ms} ms); per-type tx before/after={transmission_counts:?}"
                    );
                } else {
                    log::error!(
                        "full-bay reliable delivery exceeded latency bound for {label}: {delivery_ms} ms > {latency_limit_ms} ms"
                    );
                }
                return outcome;
            }
            DeliveryStep::Done(outcome @ RoundDelivery::TimedOut) => {
                log::error!(
                    "full-bay reliable delivery timed out for {label}: {pending} destination ACK(s) pending, tx queue depth {}, per-type tx before/after={transmission_counts:?}",
                    stats.queues.tx_len,
                );
                return outcome;
            }
        }
        tokio::time::sleep(poll_interval).await;
    }
}
pub(crate) fn debug_prints_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("GS_DEBUG_PRINTS")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    })
}
pub(crate) fn radio_diagnostics_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("GS_RADIO_DIAGNOSTICS")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    })
}
pub(crate) fn ws_diagnostics_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("GS_WS_DIAGNOSTICS")
            .ok()
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false)
    })
}
pub(super) fn router_hop_reliable_enabled(link: &CommsLinkConfig) -> bool {
    match link {
        // Pico-Fi's polled I2C bridge owns delivery and cannot sustain
        // SEDSNet's bidirectional hop-ACK traffic without starving Gateway.
        CommsLinkConfig::I2c { .. } | CommsLinkConfig::PicoFiTcp { .. } => false,
        // RF disables hop sequencing on its RFD900x side. Match that policy:
        // enabling it only here leaves unacknowledged frames in hop history.
        // Router end-to-end command delivery remains enabled independently.
        CommsLinkConfig::Serial { serial }
        | CommsLinkConfig::RaspberryPiGpioUart { serial }
        | CommsLinkConfig::CustomSerial { serial } => {
            serial.protocol != crate::comms_config::SerialProtocol::RawUart
        }
        CommsLinkConfig::Spi { .. } | CommsLinkConfig::Can { .. } => true,
    }
}
/// Discovery schema snapshots and schema requests never go out on the radio.
/// Every AV-bay board's compiled schema is a subset of the station's
/// (`av_bay_schema_contract` keeps that a test), and the SDK keeps a compiled
/// definition over any received one, so an exchange over the radio teaches
/// neither end anything. At 192 B frames it was a 26-chunk transfer each way
/// that rarely completed under radio loss and was then requested again, about
/// 1.4 kB/s of air. The radio side carries both the direct AV-bay link and
/// the RRLS relay (which forwards the station's own frames), so this one deny
/// covers both. Schema still flows on every wired side.
pub(crate) fn keep_schema_exchange_off_the_radio(
    router: &sedsnet::router::Router,
    radio: sedsnet::router::RouterSideId,
    wired: &[sedsnet::router::RouterSideId],
) -> sedsnet::TelemetryResult<()> {
    let sources = [None, Some(radio)]
        .into_iter()
        .chain(wired.iter().copied().map(Some));
    for src in sources {
        for ty in [
            sedsnet::config::DataType::DiscoverySchema,
            sedsnet::config::DataType::DiscoverySchemaRequest,
        ] {
            router.set_typed_route(src, ty, radio, false)?;
            // A typed override for (src, ty) makes every unlisted destination
            // closed, so the wired sides are opened explicitly.
            for &side in wired.iter().filter(|side| src != Some(**side)) {
                router.set_typed_route(src, ty, side, true)?;
            }
        }
    }
    Ok(())
}
pub(super) fn rocket_router_side_options(
    link: &CommsLinkConfig,
    observer: bool,
) -> RouterSideOptions {
    RouterSideOptions {
        reliable_enabled: router_hop_reliable_enabled(link),
        // RRLS forwards original frames through Mesh, not its local SDK.
        // Suppress local discovery/managed queries before they enter TX queues.
        egress_enabled: !observer,
        // Offer compact bundles on the AV-bay radio. They are used only while
        // every live peer on the link offers them too (SEDSnet negotiates it
        // through discovery), so an older board keeps the legacy format.
        compact_bundle: compact_bundle_enabled(),
        ..Default::default()
    }
    .with_small_packet_transport(RADIO_SIDE_MAX_FRAME_BYTES)
    // Packet FEC on the radio: k = 2, r = 1, flush 400 ms, adaptive. With
    // compact bundles the router does not protect the bundles itself: the
    // station's radio writer does (comms::radio_fec).
    .with_fec(sedsnet::fec::FecParams::RADIO)
}
/// `GS_COMPACT_BUNDLE=0` withdraws the compact-bundle offer (A/B and field fallback).
pub(super) fn compact_bundle_enabled() -> bool {
    std::env::var("GS_COMPACT_BUNDLE").map_or(true, |value| value.trim() != "0")
}
pub(super) struct ValvePowerFreshness {
    pub(super) clock: ValidationInstant,
    pub(super) last_source: [Option<u64>; 2],
    pub(super) last_received: [Option<u64>; 2],
    pub(super) stale_reported: [bool; 2],
}
impl Default for ValvePowerFreshness {
    fn default() -> Self {
        Self {
            clock: ValidationInstant::now(),
            last_source: [None; 2],
            last_received: [None; 2],
            stale_reported: [false; 2],
        }
    }
}
impl ValvePowerFreshness {
    pub(super) fn observe(&mut self, index: usize, source: u64, now: u64) -> Option<u64> {
        if self.last_source[index] == Some(source) {
            return None;
        }
        let gap = self.check(index, now);
        self.last_source[index] = Some(source);
        self.last_received[index] = Some(now);
        self.stale_reported[index] = false;
        gap
    }
    pub(super) fn check(&mut self, index: usize, now: u64) -> Option<u64> {
        let gap = now.saturating_sub(self.last_received[index]?);
        if gap > 3_000 && !self.stale_reported[index] {
            self.stale_reported[index] = true;
            Some(gap)
        } else {
            None
        }
    }
}
#[derive(Default)]
pub(super) struct StreamRateProbe {
    // Source cadence is independent of unordered transport arrival order.
    // Keep only the bounded window required by the existing cadence gates.
    pub(super) timestamps: [u64; 6],
    pub(super) count: usize,
}
impl StreamRateProbe {
    pub(super) fn observe(
        &mut self,
        timestamp_ms: u64,
        minimum_interval_ms: u64,
        maximum_interval_ms: u64,
        required_intervals: u32,
    ) -> bool {
        let needed = required_intervals as usize + 1;
        if needed < 2 || needed > self.timestamps.len() {
            return false;
        }
        if self.count > needed {
            self.timestamps
                .copy_within(self.count - needed..self.count, 0);
            self.count = needed;
        }
        if self.timestamps[..self.count].contains(&timestamp_ms) {
            return false;
        }
        if self.count == needed {
            if timestamp_ms < self.timestamps[0] {
                return false;
            }
            self.timestamps.copy_within(1..needed, 0);
            self.count -= 1;
        }
        let position = self.timestamps[..self.count].partition_point(|&t| t < timestamp_ms);
        self.timestamps
            .copy_within(position..self.count, position + 1);
        self.timestamps[position] = timestamp_ms;
        self.count += 1;
        self.count == needed
            && self.timestamps[..needed].windows(2).all(|pair| {
                (minimum_interval_ms..=maximum_interval_ms).contains(&(pair[1] - pair[0]))
            })
    }
}
/// Source-cadence expectation for the simulator observer only. This never
/// changes acquisition/publication rates or transport/receipt/freshness gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DaqLoadcellCadence {
    pub(super) hz: u32,
    pub(super) minimum_interval_ms: u64,
    pub(super) maximum_interval_ms: u64,
}
impl DaqLoadcellCadence {
    pub(super) const ENV: &'static str = "GS_SIM_DAQ_LOADCELL_HZ";

    pub(super) fn parse(raw: Option<&str>) -> anyhow::Result<Self> {
        let hz = match raw {
            None => 250,
            Some(value) => value.parse::<u32>().map_err(|_| {
                anyhow::anyhow!("{} must be an integer from 1 through 1000", Self::ENV)
            })?,
        };
        anyhow::ensure!(
            (1..=1000).contains(&hz),
            "{} must be from 1 through 1000",
            Self::ENV
        );
        // The source timestamp is an integer number of milliseconds. Retain
        // the original +/-50% period bounds (250Hz =>2..6ms), quantized down.
        Ok(Self {
            hz,
            minimum_interval_ms: 500 / u64::from(hz),
            maximum_interval_ms: 1500 / u64::from(hz),
        })
    }

    pub(super) fn from_env() -> anyhow::Result<Self> {
        let raw = match std::env::var(Self::ENV) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(anyhow::anyhow!("{}: {error}", Self::ENV)),
        };
        Self::parse(raw.as_deref())
    }
}
// All three DAQ load-cell wire formats are observed only inside the explicit
// GS_SIM_VALIDATE_TELEMETRY_RETURN block. Packet source time stays original.
pub(super) fn validation_loadcell_source_timestamp(
    board: Option<Board>,
    pkt: &sedsnet::packet::Packet,
) -> Option<u64> {
    sim_daq_cadence::captured_loadcell(board, pkt).map(|(_, source_timestamp)| source_timestamp)
}
pub(super) fn request_startup_topology(
    router: &sedsnet::router::Router,
) -> sedsnet::TelemetryResult<()> {
    router.request_topology()
}
/// The SDK's runtime tuning is process-wide. Tests that change it hold this
/// lock, so a model that depends on retry timing never sees another test's
/// tuning mid-run.
#[cfg(test)]
pub(crate) static RUNTIME_TUNING_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Installs the station's delivery tuning (retry span 400 ms x 12) for one
/// test and restores the previous tuning when dropped.
#[cfg(test)]
pub(crate) struct StationDeliveryTuning {
    pub(super) previous: sedsnet::config::RuntimeTuningConfig,
    pub(super) _serial: std::sync::MutexGuard<'static, ()>,
}
#[cfg(test)]
pub(crate) fn network_delivery_tuning_for_test() -> StationDeliveryTuning {
    let serial = RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(network_delivery_tuning()).unwrap();
    StationDeliveryTuning {
        previous,
        _serial: serial,
    }
}
#[cfg(test)]
impl Drop for StationDeliveryTuning {
    fn drop(&mut self) {
        sedsnet::config::set_runtime_tuning_config(self.previous).unwrap();
    }
}
