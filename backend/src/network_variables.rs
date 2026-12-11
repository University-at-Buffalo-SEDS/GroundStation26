use crate::network_stamp::Stamp;
use crate::telemetry_task::get_current_timestamp_ms;
use crate::types::{Board, FlightState, NetworkFlightState};
use anyhow::{Context, Result};
use sedsnet::packet::Packet;
use sedsnet::router::{NetworkVariablePermissions, Router};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

mod daq_calibration;
mod flight_state;
mod network_output;
mod station_roles;
pub use daq_calibration::*;
pub use flight_state::*;
pub use network_output::*;
pub use station_roles::*;

// One durable desired revision, not a periodic route/clock refresh. An older
// in-flight submission must never clear or replace a newer T0/reset request.
#[derive(Default)]
struct PendingDaqClock {
    desired: Option<([u64; 2], u64)>,
    highest_revision: u64,
}
impl PendingDaqClock {
    fn record(&mut self, pair: [u64; 2], revision: u64) {
        if revision >= self.highest_revision {
            self.highest_revision = revision;
            self.desired = Some((pair, revision));
        }
    }
    fn accepted(&mut self, snapshot: ([u64; 2], u64)) {
        if self.desired == Some(snapshot) {
            self.desired = None;
        }
    }
}
static PENDING_DAQ_CLOCK: Mutex<PendingDaqClock> = Mutex::new(PendingDaqClock {
    desired: None,
    highest_revision: 0,
});
static DAQ_CLOCK_RETRY_FAILURES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static DAQ_CLOCK_RETRY_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

const DEFAULT_CACHE_PATH: &str = "backend/data/network_variables.json";
const UNDERGLOW_TYPE: &str = "AV_BAY_UNDERGLOW";
const FLIGHT_BUZZER_TYPE: &str = "FLIGHT_BUZZER";
const FLIGHT_STATE_TYPE: &str = "FLIGHT_STATE";
const DAQ_CALIBRATION_TYPE: &str = "DAQ_LOADCELL_CALIBRATION";
const DAQ_KG50_CALIBRATION_TYPE: &str = "DAQ_KG50_CALIBRATION";
const DAQ_MCP_REFERENCE_TYPE: &str = "DAQ_MCP_REFERENCE";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
struct PersistentVariables {
    #[serde(default)]
    av_bay_underglow: bool,
    #[serde(default)]
    flight_buzzer: bool,
    #[serde(default)]
    flight_state: u8,
    /// Original network timestamp; zero denotes an unknown legacy origin.
    #[serde(default)]
    flight_state_stamp: u64,
    /// Time-base epoch of `flight_state_stamp` (records written before
    /// SEDSnet 6 read as epoch 0). At boot the router's epoch is raised to it
    /// so a re-sent retained state never names an epoch the network left.
    #[serde(default)]
    flight_state_epoch: u16,
    #[serde(default)]
    daq_log_clock: [u64; 2],
    #[serde(default)]
    daq_log_clock_stamp: u64,
    #[serde(default)]
    daq_log_last_session: u64,
}

struct VariableStore {
    path: PathBuf,
    values: PersistentVariables,
    durable: bool,
    revision: u64,
    automatic_idle: Option<AutomaticLiveIdentity>,
    /// `values.flight_state`, for readers that must not wait for a save.
    saved_flight_state: Arc<AtomicU8>,
}

impl VariableStore {
    fn new(path: PathBuf) -> Self {
        let persisted = read_persisted(&path);
        let values = persisted.unwrap_or_else(default_values);
        Self {
            path,
            saved_flight_state: Arc::new(AtomicU8::new(values.flight_state)),
            values,
            durable: persisted.is_some(),
            revision: 1,
            automatic_idle: None,
        }
    }

    fn commit(&mut self, values: PersistentVariables) -> Result<()> {
        // Mutation identity is cancellation only. Exhaustion retires ordinary
        // automatic publication, never existing critical durable writers.
        self.revision = self.revision.saturating_add(1);
        if self.durable && self.values == values {
            return Ok(());
        }
        persist(&self.path, values)?;
        self.values = values;
        self.saved_flight_state
            .store(values.flight_state, Ordering::Release);
        self.durable = true;
        Ok(())
    }
    fn commit_flight_state(&mut self, values: PersistentVariables) -> Result<()> {
        self.commit(values)?;
        self.automatic_idle = None;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AutomaticIdleSnapshot {
    revision: u64,
    state: u8,
    stamp: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AutomaticIdleIdentity {
    pub(crate) packet_id: u64,
    pub(crate) timestamp: u64,
    pub(crate) generation: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutomaticLiveIdentity {
    Idle(AutomaticIdleIdentity),
    Phase(AutomaticPhaseIdentity),
}
impl AutomaticLiveIdentity {
    fn original(self) -> AutomaticIdleIdentity {
        match self {
            Self::Idle(identity) => identity,
            Self::Phase(identity) => identity.original,
        }
    }
    fn phase(self) -> u8 {
        match self {
            Self::Idle(_) => 1,
            Self::Phase(identity) => identity.phase,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AutomaticPhaseIdentity {
    pub(crate) original: AutomaticIdleIdentity,
    pub(crate) phase: u8,
}
#[derive(Clone, Copy)]
pub(crate) struct AutomaticPhaseSnapshot {
    revision: u64,
    state: u8,
    stamp: u64,
    live: Option<AutomaticLiveIdentity>,
}
pub(crate) fn capture_automatic_phase_store(
    expected: u8,
    generation: u64,
) -> Option<AutomaticPhaseSnapshot> {
    let guard = STORE.get()?.try_lock().ok()?;
    if guard.revision >= u64::MAX - 1
        || expected > 6
        || guard.values.flight_state > 6
        || guard.automatic_idle.is_some_and(|live| {
            live.phase() != expected || live.original().generation != generation
        })
    {
        return None;
    }
    Some(AutomaticPhaseSnapshot {
        revision: guard.revision,
        state: guard.values.flight_state,
        stamp: guard.values.flight_state_stamp,
        live: guard.automatic_idle,
    })
}
pub(crate) fn automatic_phase_packet(router: &Router, phase: u8) -> Result<Packet> {
    anyhow::ensure!(
        (1..=6).contains(&phase),
        "invalid automatic prelaunch phase"
    );
    flight_state_wire_packet(network_phase(phase)?, control_stamp(router)?)
}
pub(crate) struct AutomaticIdleStoreGuard<'a>(std::sync::MutexGuard<'a, VariableStore>);
impl AutomaticIdleStoreGuard<'_> {
    pub(crate) fn matches_phase(&self, expected: AutomaticPhaseSnapshot) -> bool {
        expected.revision < u64::MAX - 1
            && self.0.revision == expected.revision
            && (self.0.values.flight_state, self.0.values.flight_state_stamp)
                == (expected.state, expected.stamp)
            && self.0.automatic_idle == expected.live
    }
    pub(crate) fn admitted_phase(&mut self, identity: AutomaticPhaseIdentity) {
        self.0.revision += 1; // prevalidated by matches_phase; never wrap/allocate
        self.0.automatic_idle = Some(AutomaticLiveIdentity::Phase(identity));
    }

    pub(crate) fn matches(&self, expected: AutomaticIdleSnapshot) -> bool {
        expected.revision != u64::MAX
            && self.0.revision == expected.revision
            && (self.0.values.flight_state, self.0.values.flight_state_stamp)
                == (expected.state, expected.stamp)
            && expected.state == 0
            && self.0.automatic_idle.is_none()
    }
    pub(crate) fn admitted(&mut self, identity: AutomaticIdleIdentity) {
        self.0.revision = self.0.revision.saturating_add(1);
        self.0.automatic_idle = Some(AutomaticLiveIdentity::Idle(identity));
    }
}
pub(crate) fn capture_automatic_idle_store() -> Option<AutomaticIdleSnapshot> {
    // Main initializes STORE before constructing AppState/workers. Missing
    // initialization is not permission to perform file IO in event capture.
    let guard = STORE.get()?.lock().ok()?;
    (guard.revision != u64::MAX && guard.values.flight_state == 0 && guard.automatic_idle.is_none())
        .then_some(AutomaticIdleSnapshot {
            revision: guard.revision,
            state: guard.values.flight_state,
            stamp: guard.values.flight_state_stamp,
        })
}
pub(crate) fn try_automatic_idle_store() -> Option<AutomaticIdleStoreGuard<'static>> {
    STORE.get()?.try_lock().ok().map(AutomaticIdleStoreGuard)
}
pub(crate) fn automatic_idle_packet(router: &Router) -> Result<Packet> {
    flight_state_wire_packet(NetworkFlightState::Idle, control_stamp(router)?)
}
pub(crate) fn automatic_idle_batch_limits() -> sedsnet::router::ManagedBatchPreparationLimits {
    // Nine actual registered variables, one original, and a complete registry
    // headroom. No runtime growth/reservation or fallback admission.
    sedsnet::router::ManagedBatchPreparationLimits {
        max_batch_packets: 1,
        max_snapshot_types: 19,
        max_snapshot_entries: 19,
        max_original_payload_bytes: 1,
        max_snapshot_logical_bytes: 1024 * 1024,
    }
}

static STORE: OnceLock<crate::unpin::Mutex<VariableStore>> = OnceLock::new();
static SAVED_FLIGHT_STATE: OnceLock<Arc<AtomicU8>> = OnceLock::new();
static NETWORK_VARIABLE_NONCE: AtomicU16 = AtomicU16::new(1);

fn cache_path() -> PathBuf {
    std::env::var_os("GS_NETWORK_VARIABLE_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(default_cache_path)
}

fn default_cache_path() -> PathBuf {
    #[cfg(not(test))]
    {
        PathBuf::from(DEFAULT_CACHE_PATH)
    }
    #[cfg(test)]
    {
        // A test binary may re-exec itself while the parent suite is still
        // writing. Its process-local STORE mutex cannot protect the parent's
        // JSON or rename temporary file, nor should tests touch operator data.
        static PATH: OnceLock<PathBuf> = OnceLock::new();
        PATH.get_or_init(|| {
            std::env::temp_dir()
                .join(format!(
                    "groundstation-network-variables-test-{}-{}",
                    std::process::id(),
                    rand::random::<u128>()
                ))
                .join("network_variables.json")
        })
        .clone()
    }
}

fn read_persisted(path: &Path) -> Option<PersistentVariables> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|values: &PersistentVariables| {
            crate::types::u8_to_flight_state(values.flight_state).is_some()
        })
}

#[cfg(test)]
fn load(path: &Path) -> PersistentVariables {
    read_persisted(path).unwrap_or_else(default_values)
}

fn default_values() -> PersistentVariables {
    PersistentVariables {
        av_bay_underglow: std::env::var("GS_AV_BAY_UNDERGLOW_DEFAULT")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "on")),
        flight_buzzer: std::env::var("GS_FLIGHT_BUZZER_DEFAULT")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "on")),
        flight_state: std::env::var("GS_FLIGHT_STATE_DEFAULT")
            .ok()
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|value| *value <= 15)
            .unwrap_or(0),
        daq_log_clock: [0, 0],
        flight_state_stamp: 0,
        flight_state_epoch: 0,
        daq_log_clock_stamp: 0,
        daq_log_last_session: 0,
    }
}

fn store() -> &'static crate::unpin::Mutex<VariableStore> {
    STORE.get_or_init(|| {
        let store = VariableStore::new(cache_path());
        let _ = SAVED_FLIGHT_STATE.set(store.saved_flight_state.clone());
        crate::unpin::Mutex::new(store)
    })
}

fn persist(path: &Path, values: PersistentVariables) -> Result<()> {
    #[cfg(test)]
    crate::disk_stall::wait(crate::disk_stall::Site::Variables);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "create network-variable cache directory {}",
                parent.display()
            )
        })?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(&values)?)
        .with_context(|| format!("write network-variable cache {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("replace network-variable cache {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
fn packet(data_type: &str, endpoint: &str, value: u8) -> Result<Packet> {
    packet_bytes(data_type, endpoint, Arc::from([value]))
}

fn packet_bytes(data_type: &str, endpoint: &str, payload: Arc<[u8]>) -> Result<Packet> {
    packet_bytes_at(data_type, endpoint, payload, get_current_timestamp_ms())
}

/// A cosmetic output's write, stamped like a control: a board takes a
/// station's timestamp as station time, and an RRLS host clock can be hours
/// off (fullnet C-fix3, +1 h). Network UTC once established; before that the
/// station's own UTC, the clock its network UTC is then taken from (the
/// simulator's model clock, else the host clock), so the seed and early
/// writes are in the same time domain as later ones. The stamp is also kept
/// above this station's own latest value of the variable (see
/// [`rising_output_stamp`]).
pub(crate) fn network_output_packet(
    router: &Router,
    output: NetworkOutput,
    value: bool,
) -> Result<Packet> {
    let fresh = crate::system_clock::required_control_network_stamp(router).unwrap_or_else(|_| {
        Stamp::new(
            router.network_time_epoch(),
            crate::telemetry_task::procedure_clock::timestamp_ms(),
        )
    });
    let stamp = rising_output_stamp(
        fresh,
        router
            .own_network_variable(crate::telemetry_schema::data_type(output.data_type()))
            .as_ref(),
    );
    Ok(packet_bytes_at(
        output.data_type(),
        output.endpoint(),
        Arc::from([u8::from(value)]),
        stamp.ms.max(0) as u64,
    )?
    .with_time_epoch(stamp.epoch))
}

/// The stamp for a new cosmetic-output write: `fresh`, unless that would not
/// order after `own`, this station's latest value of the variable (its seed or
/// its last write), and then just after `own`. Every router orders one
/// sender's updates by (epoch, timestamp) and silently drops an older one, so
/// a write must never look older than the station's previous one. It would,
/// whenever the clock behind the stamp changed underneath: the seed and any
/// write made before network UTC carried the host wall clock, later writes
/// network UTC, and a host clock ahead of network time (a Pi without NTP, the
/// simulator's 2026-01-01 network epoch) then had RF, PB and FC drop every
/// later underglow and buzzer write.
pub(crate) fn rising_output_stamp(fresh: Stamp, own: Option<&Packet>) -> Stamp {
    let Some(own) = own else {
        return fresh;
    };
    let own_ms = i64::try_from(own.timestamp()).unwrap_or(i64::MAX);
    if (fresh.epoch, fresh.ms) > (own.time_epoch(), own_ms) {
        fresh
    } else {
        Stamp::new(own.time_epoch(), own_ms.saturating_add(1))
    }
}

/// The single FLIGHT_STATE wire funnel. Only set (a) is ever built here; the
/// store keeps the GS-internal phase, and fill sub-phases leave as Fill.
/// A FLIGHT_STATE write stamped `stamp`: its timestamp with the time-base
/// epoch it was taken in, so boards order it by (epoch, timestamp) also when
/// it is re-sent after a network clock step.
fn flight_state_wire_packet(state: NetworkFlightState, stamp: Stamp) -> Result<Packet> {
    note_flight_state_wire(state);
    build_flight_state_packet(state, stamp)
}
/// A FLIGHT_STATE write goes on the wire.
fn note_flight_state_wire(state: NetworkFlightState) {
    // The simulator's set-(a) wire assertion reads this line.
    log::info!(
        "FLIGHT_STATE wire value={} ({})",
        state as u8,
        state.label()
    );
    // Network time (FLIGHT_STATE_SETTLE), sampled before taking the lock.
    let at = crate::network_instant_now();
    SETTLE.lock().unwrap().last_write = Some(at);
}
fn build_flight_state_packet(state: NetworkFlightState, stamp: Stamp) -> Result<Packet> {
    if state == NetworkFlightState::Aborted {
        // The AV bay's Abort pushes echo this stamp (abort_progress).
        crate::abort_progress::note_token(stamp.ms.max(0) as u64);
    }
    Ok(packet_bytes_at(
        FLIGHT_STATE_TYPE,
        "FLIGHT_STATE",
        Arc::from([state as u8]),
        stamp.ms.max(0) as u64,
    )?
    .with_time_epoch(stamp.epoch))
}

/// A fresh control stamp from the station's network clock (with its epoch).
fn control_stamp(router: &Router) -> Result<Stamp> {
    Ok(crate::system_clock::required_control_network_stamp(router)?)
}
/// A stored (GS-internal) phase as it goes on the wire.
fn network_phase(phase: u8) -> Result<NetworkFlightState> {
    crate::types::u8_to_flight_state(phase)
        .map(FlightState::network)
        .ok_or_else(|| anyhow::anyhow!("invalid flight-state value {phase}"))
}

fn packet_bytes_at(
    data_type: &str,
    endpoint: &str,
    payload: Arc<[u8]>,
    timestamp: u64,
) -> Result<Packet> {
    packet_from(data_type, endpoint, payload, timestamp, station_sender())
}

/// The sender every network variable this station writes carries: an RRLS
/// writes only in a takeover, and its writes must neither pass as the
/// primary's (whose FLIGHT_STATE handler seeds its desired state from "GS",
/// and whose same-sender writes the SDK orders against an RRLS write by
/// timestamp alone) nor lose the re-send rules, which re-send only this
/// router's own latest value. RF, FC and PB accept "RRLS" as a station.
fn station_sender() -> &'static str {
    if crate::rrls::is_rrls() {
        "RRLS"
    } else {
        Board::GroundStation.sender_id()
    }
}

fn packet_from(
    data_type: &str,
    endpoint: &str,
    payload: Arc<[u8]>,
    timestamp: u64,
    sender: &str,
) -> Result<Packet> {
    Ok(Packet::new(
        crate::telemetry_schema::data_type(data_type),
        &[crate::telemetry_schema::endpoint(endpoint)],
        sender,
        timestamp,
        payload,
    )?
    .with_nonce(NETWORK_VARIABLE_NONCE.fetch_add(1, Ordering::Relaxed)))
}

pub fn initialize(router: &Router) -> Result<()> {
    initialize_for_role(router, crate::rrls::is_rrls())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod thermal_wire_tests {
    use super::*;
    #[test]
    fn thermal_payload_is_fixed_order_and_defaults_disabled() {
        crate::telemetry_schema::initialize().unwrap();
        let mut cfg = crate::loadcell::LoadcellCalibrationFile::default();
        for i in 0..6 {
            crate::loadcell::capture_thermal_zero(
                &mut cfg,
                "KG1000",
                10. + i as f32 * 0.5,
                20. + i as f32 * 2.,
            )
            .unwrap();
        }
        let p = thermal_packet(&cfg).unwrap();
        assert_eq!(
            p.data_type(),
            crate::telemetry_schema::data_type("DAQ_THERMAL_CALIBRATION")
        );
        let values: Vec<f32> = p
            .payload()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(values, vec![20., 0.25, 0., 0.]);
    }
}

#[cfg(test)]
mod persistence_callback_tests;

/// Read a legacy durable pair without stamping or inferring its launch T0.
pub fn persisted_daq_log_clock() -> Option<[u64; 2]> {
    let guard = store()
        .lock()
        .expect("network-variable store lock poisoned");
    guard.durable.then_some(guard.values.daq_log_clock)
}

mod network_confirmation;

#[cfg(test)]
#[path = "network_variables/takeover_confirm_tests.rs"]
mod takeover_confirm_tests;

#[cfg(test)]
#[path = "network_variables/daq_clock_tests.rs"]
mod daq_clock_tests;

/// Retry the current durable metadata only with a live host admission lease.
/// Closing admission pauses retries without changing their original revision.
pub(crate) fn retry_pending_daq_log_clock_for_state(
    state: &crate::state::AppState,
    router: &Router,
) -> Result<bool> {
    let generation = crate::gse::automatic_generation(state);
    let Some(_claim) = crate::gse::claim_operator_dispatch(state, generation) else {
        return Ok(false);
    };
    retry_pending_daq_log_clock(router)
}
#[cfg(test)]
mod clock_admission_tests;

#[cfg(test)]
#[path = "network_variables/unknown_origin_tests.rs"]
mod unknown_origin_tests;

#[cfg(test)]
mod automatic_idle_tests;

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AutomaticIdleTestSnapshot {
    values: PersistentVariables,
    revision: u64,
    volatile: Option<AutomaticLiveIdentity>,
    bytes: Option<Vec<u8>>,
}
#[cfg(test)]
pub(crate) fn automatic_idle_test_snapshot() -> AutomaticIdleTestSnapshot {
    let guard = store().lock().unwrap();
    AutomaticIdleTestSnapshot {
        values: guard.values,
        revision: guard.revision,
        volatile: guard.automatic_idle,
        bytes: fs::read(&guard.path).ok(),
    }
}

#[cfg(test)]
impl AutomaticIdleTestSnapshot {
    #[cfg(not(feature = "firmware_sim"))]
    pub(crate) fn live_phase_identity(&self) -> Option<AutomaticPhaseIdentity> {
        self.volatile.map(|live| AutomaticPhaseIdentity {
            original: live.original(),
            phase: live.phase(),
        })
    }
    pub(crate) fn durable_unchanged(&self, previous: &Self) -> bool {
        self.values == previous.values && self.bytes == previous.bytes
    }
}

#[cfg(test)]
mod republish_backoff_tests {
    use super::*;
    /// Faithful bench run (S5=10, downlink lost): AV_BAY_UNDERGLOW and
    /// FLIGHT_BUZZER republishes exhausted their ordered retries every
    /// 10-15 s (90 frames each in 75 s) with the FC unreachable. Automatic
    /// republishes now back off 10 -> 20 -> 30 s; an operator request
    /// publishes at once and starts over.
    #[test]
    fn automatic_republish_backs_off_while_unconfirmed_and_resets_on_a_fresh_request() {
        let second = std::time::Duration::from_secs(1);
        let mut t = std::time::Instant::now();
        let mut backoff = RepublishBackoff::default();
        assert!(backoff.due(t), "the first republish is not held");
        backoff.republished(t);
        for wait in [10u32, 20, 30, 30] {
            assert!(
                !backoff.due(t + second * wait - std::time::Duration::from_millis(1)),
                "{wait}"
            );
            t += second * wait;
            assert!(backoff.due(t), "{wait}");
            backoff.republished(t);
        }
        backoff.reset();
        assert!(
            backoff.due(t),
            "a fresh operator request or a confirmation starts over"
        );
    }
}
