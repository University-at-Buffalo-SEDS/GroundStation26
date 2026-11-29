//! Durable clock identity and non-actuating recovery observations.
use crate::network_stamp::Stamp;
use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

pub mod api;
#[path = "launch_history/writer.rs"]
mod writer;
pub use writer::Writer;

mod store_launch;
mod store_primary;
mod store_recovery;
const MAX_EVENTS: usize = 4096;
const MAX_SESSIONS: usize = 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClockRecord {
    pub authority: String,
    pub revision: u64,
    pub session: String,
    pub clock: LaunchClockMsg,
    pub t0_utc_ms: Option<i64>,
}
impl ClockRecord {
    fn fresh() -> Self {
        Self {
            authority: format!("{:032x}", rand::random::<u128>()),
            revision: 0,
            session: format!("{:032x}", rand::random::<u128>()),
            clock: LaunchClockMsg::idle(),
            t0_utc_ms: None,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [&self.authority, &self.session]
                .iter()
                .all(|value| value.len() == 32 && value.bytes().all(|c| c.is_ascii_hexdigit())),
            "Invalid clock identity"
        );
        ensure!(
            self.t0_utc_ms == t0(&self.clock),
            "Clock anchor does not match T0"
        );
        ensure!(
            self.clock.duration_ms.is_none_or(|d| d >= 0),
            "Invalid countdown duration"
        );
        ensure!(
            self.clock.kind == LaunchClockKind::Idle || self.t0_utc_ms.is_some(),
            "Clock has no T0"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryEvent {
    pub id: String,
    pub launch_session: String,
    pub authority: String,
    pub clock_revision: u64,
    pub t0_utc_ms: i64,
    pub reached_utc_ms: i64,
    pub t_relative_ms: i64,
    pub actor: String,
    pub auth_session: String,
    pub station: String,
    pub primary_verified: bool,
}

/// Durable fail-closed host recovery intent. Never contains an auth token.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryPending {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_policy: Option<ResetProofPolicy>,
    pub owner: u64,
    pub backend: String,
    pub generation: u64,
    pub manual_epoch: u64,
    pub observed_manual_epoch: u64,
    pub origin_utc_ms: u64,
    /// Time-base epoch of `origin_utc_ms` (records written before SEDSnet 6
    /// read as epoch 0). Recovery boundaries order by (epoch, timestamp).
    #[serde(default, skip_serializing_if = "is_zero_epoch")]
    pub origin_epoch: u16,
    pub prior_automatic_actions_inhibited: bool,
    pub targets: Vec<RecoveryTarget>,
    pub verified: bool,
    pub published: bool,
}
/// Application journal evidence only; never restored live board readback.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetProofPolicy {
    pub mode: crate::station_mode::Mode,
    pub required_mask: u8,
    pub verified_mask: u8,
}
impl ResetProofPolicy {
    fn valid_for(&self, targets: &[RecoveryTarget]) -> bool {
        // Journals from before the available-boards reset still carry a nonzero mask.
        self.required_mask & !0x7f == 0
            && self.verified_mask & !0x7f == 0
            && self.verified_mask & self.required_mask == self.required_mask
            && targets.len() == self.verified_mask.count_ones() as usize
            && targets.iter().all(|t| {
                t.desired == 0
                    && board_bit(&t.board).is_some_and(|bit| self.verified_mask & bit != 0)
            })
    }
}
fn board_bit(board: &str) -> Option<u8> {
    ["RF", "FC", "PB", "AB", "VB", "GB", "DAQ"]
        .iter()
        .position(|b| *b == board)
        .map(|i| 1 << i)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryIntent {
    pub body: [u8; 32],
    pub source_utc_ms: u64,
    pub backend: String,
    pub principal_context: String,
    /// Time-base epoch of `source_utc_ms` (the request's packet epoch).
    #[serde(default, skip_serializing_if = "is_zero_epoch")]
    pub source_epoch: u16,
}
fn is_zero_epoch(value: &u16) -> bool {
    *value == 0
}
impl RecoveryIntent {
    /// The request's network stamp (epoch, timestamp).
    pub(crate) fn source(&self) -> Stamp {
        Stamp::new(self.source_epoch, self.source_utc_ms as i64)
    }
    pub(crate) fn boot(&self) -> u64 {
        u64::from_le_bytes(self.body[12..20].try_into().unwrap())
    }
    pub(crate) fn nonce(&self) -> u64 {
        u64::from_le_bytes(self.body[4..12].try_into().unwrap())
    }
    fn validate(&self, board: &str) -> Result<()> {
        let epoch = u32::from_le_bytes(self.body[20..24].try_into().unwrap());
        ensure!(
            self.backend.len() == 32
                && self.principal_context.len() == 32
                && self.backend.bytes().all(|byte| byte.is_ascii_hexdigit())
                && self
                    .principal_context
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "Invalid sealed intent actor/backend identity"
        );
        let mut issuer_bytes = [0u8; 8];
        for (at, byte) in issuer_bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&self.backend[at * 2..at * 2 + 2], 16)?;
        }
        ensure!(
            self.body[24..32] == issuer_bytes,
            "Sealed intent issuer differs from original backend identity"
        );
        // RECOVER (1) targets Startup, or Idle on AB/VB. RESYNC (2) targets a
        // fill phase or Armed on AB/VB only, from a known boot generation.
        let resync = self.body[1] == 2
            && matches!(board, "AB" | "VB")
            && self.body[2] <= 6
            && self.boot() != u64::MAX;
        // RESET_STARTUP_ANY (3): the FC to Startup from any state, from a
        // known boot generation (CONTRACT.md "Reset protocol").
        let fc_reset_any =
            self.body[1] == 3 && board == "FC" && self.body[2] == 0 && self.boot() != u64::MAX;
        ensure!(
            self.body[0] == 1
                && (self.body[1] == 1 || resync || fc_reset_any)
                && self.body[3] == 0
                && (resync
                    || self.body[2] == 0
                    || self.body[2] == 1 && matches!(board, "AB" | "VB"))
                && self.source_utc_ms != 0
                && self.nonce() != 0
                && self.boot() != 0
                && epoch != 0
                && epoch < u32::MAX - 1
                && u64::from_le_bytes(self.body[24..32].try_into().unwrap()) != 0,
            "Invalid sealed recovery request"
        );
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryIntentKind {
    Normal,
    First,
    ReconcileFirst,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryTarget {
    pub board: String,
    pub desired: u8,
    pub boot: u64,
    pub epoch: u32,
    pub intent: RecoveryIntent,
    pub kind: RecoveryIntentKind,
    pub original_first: Option<RecoveryIntent>,
    pub uncertain_first: Option<RecoveryIntent>,
}
impl RecoveryTarget {
    /// A target an explicit targeted retry carried unchanged from an earlier
    /// unfinished attempt (possibly of an earlier backend process): an
    /// ordinary (non-commissioning) target sealed strictly before this
    /// attempt's boundary. A Reset all marker never carries targets.
    fn carried_into(&self, pending: &RecoveryPending) -> bool {
        pending.reset_policy.is_none()
            && self.kind == RecoveryIntentKind::Normal
            && self.original_first.is_none()
            && self.uncertain_first.is_none()
            && self.intent.source() < pending.origin()
    }
}
impl RecoveryPending {
    /// The attempt's boundary as a network stamp (epoch, timestamp).
    pub(crate) fn origin(&self) -> Stamp {
        Stamp::new(self.origin_epoch, self.origin_utc_ms as i64)
    }
    pub(crate) fn verified_startup_policy(&self) -> bool {
        self.verified
            && self.targets.iter().all(|t| t.desired == 0)
            && self
                .reset_policy
                .as_ref()
                .map_or(self.targets.len() == 7, |p| {
                    p.mode == crate::station_mode::local_mode() && p.valid_for(&self.targets)
                })
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !matches!(self.owner, 0 | u64::MAX)
                && !matches!(self.generation, 0 | u64::MAX)
                && self.manual_epoch != u64::MAX
                && self.observed_manual_epoch != u64::MAX
                && self.origin_utc_ms != 0
                && self.backend.len() == 32
                && self.backend.bytes().all(|c| c.is_ascii_hexdigit())
                && (!self.published || self.verified)
                && (self
                    .reset_policy
                    .as_ref()
                    .map_or((1..=7).contains(&self.targets.len()), |p| p
                        .valid_for(&self.targets))),
            "Invalid pending recovery identity"
        );
        // At least one target is this attempt's own (sealed at its boundary);
        // the others may be carried unchanged from an earlier attempt.
        ensure!(
            self.targets.is_empty()
                || self.targets.iter().any(|t| t.intent.source() == self.origin() && t.intent.backend == self.backend),
            "Pending recovery has no target of its own attempt"
        );
        let mut seen = std::collections::HashSet::new();
        for target in &self.targets {
            ensure!(
                matches!(
                    target.board.as_str(),
                    "RF" | "FC" | "PB" | "AB" | "VB" | "GB" | "DAQ"
                ) && seen.insert(&target.board)
                    && target.boot != 0
                    && target.epoch != 0
                    && target.epoch < u32::MAX - 1
                    && (target.desired == 0
                        || (target.desired == 1 && matches!(target.board.as_str(), "AB" | "VB"))
                        || (target.intent.body[1] == 2
                            && target.kind == RecoveryIntentKind::Normal
                            && matches!(target.board.as_str(), "AB" | "VB"))),
                "Invalid pending recovery target"
            );
            target.intent.validate(&target.board)?;
            ensure!(
                target.intent.boot() == target.boot
                    && target.intent.body[2] == target.desired
                    && u32::from_le_bytes(target.intent.body[20..24].try_into().unwrap())
                        == target.epoch
                    && (target.intent.source() == self.origin()
                        && target.intent.backend == self.backend
                        || target.carried_into(self)),
                "Pending intent differs from frozen target/boundary"
            );
            for first in [&target.original_first, &target.uncertain_first]
                .into_iter()
                .flatten()
            {
                first.validate(&target.board)?;
                ensure!(
                    first.boot() == u64::MAX && first.source() <= self.origin(),
                    "Invalid retained FIRST lineage"
                );
            }
            ensure!(
                match target.kind {
                    RecoveryIntentKind::Normal => target.boot != u64::MAX,
                    RecoveryIntentKind::First =>
                        target.boot == u64::MAX && target.original_first.is_some(),
                    RecoveryIntentKind::ReconcileFirst =>
                        target.boot == u64::MAX
                            && target.original_first.is_some()
                            && target
                                .uncertain_first
                                .as_ref()
                                .is_some_and(|first| first.source() < self.origin()
                                    && first.nonce() != target.intent.nonce()),
                },
                "Invalid recovery lineage kind"
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    version: u8,
    #[serde(default, skip_serializing_if = "is_zero_manual_ceiling")]
    manual_abort_utc_ceiling: u64,
    /// Time-base epoch of `manual_abort_utc_ceiling`.
    #[serde(default, skip_serializing_if = "is_zero_epoch")]
    manual_abort_utc_ceiling_epoch: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_pending: Option<RecoveryPending>,
    /// Sticky across clock resets; only explicit board/startup recovery, or the
    /// verified healthy-board release of a launch attempt, may clear it.
    #[serde(default)]
    automatic_actions_inhibited: bool,
    /// A real Launch/Fire attempt since the last release. Only the launch
    /// admission path sets it; a recovery attempt never does. `None` is a
    /// journal written before this field: its inhibition might have come from
    /// a launch, so it is kept as a launch lock until released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch_attempt: Option<bool>,
    current: ClockRecord,
    past_sessions: Vec<ClockRecord>,
    events: Vec<RecoveryEvent>,
    daq_clock: [u64; 2],
    #[serde(default)]
    daq_stamp: u64,
    #[serde(default)]
    legacy_anchor_unknown: bool,
    #[serde(default)]
    awaiting_new_launch: bool,
    #[serde(default)]
    new_cycle_confirmed: bool,
    /// Administrator decisions to finish an unfinished recovery without
    /// boards that were absent from the network (newest last, bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recovery_waivers: Vec<RecoveryWaiver>,
    /// Operator Recover station actions: the station's own Abort latch
    /// cleared without resetting any board (newest last, bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    station_recoveries: Vec<StationRecovery>,
    /// Launch attempts refused with nothing sent and undone, so Launch was
    /// available again (newest last, bounded). Evidence only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    undone_launches: Vec<UndoneLaunch>,
}
/// A Launch attempt the station recorded, then refused before the SDK took
/// any of its packets (no board received anything), and undid: its Fire
/// stage, inhibition and launch lock were reverted.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct UndoneLaunch {
    pub utc_ms: u64,
    pub mode: crate::station_mode::Mode,
    /// Packets the Launch had; none of them was taken.
    pub packets: usize,
    pub reason: String,
}
const UNDONE_LAUNCH_LIMIT: usize = 32;
/// One explicit "finish recovery without absent boards" decision.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecoveryWaiver {
    pub utc_ms: u64,
    pub actor: String,
    pub boards: Vec<String>,
}
const RECOVERY_WAIVER_LIMIT: usize = 32;
/// One operator Recover station: who, when, and the station state it left
/// (None when only the latch was set and the station was already in Startup
/// or Idle) and entered.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct StationRecovery {
    pub utc_ms: u64,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_state: Option<String>,
}
const STATION_RECOVERY_LIMIT: usize = 32;

fn is_zero_manual_ceiling(value: &u64) -> bool {
    *value == 0
}
impl Disk {
    /// The manual UTC ceiling as a network stamp (epoch, timestamp).
    fn manual_ceiling(&self) -> Stamp {
        Stamp::new(
            self.manual_abort_utc_ceiling_epoch,
            self.manual_abort_utc_ceiling as i64,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ManualUtcKey {
    pub owner: u64,
    pub generation: u64,
    pub boundary: Stamp,
    pub boots: [u64; 3], // AB, VB, FC
    pub epochs: [u32; 3],
    pub ceiling: Stamp,
    pub ticket: u64,
}
pub(crate) struct ManualUtcReceipt {
    key: ManualUtcKey,
    path: PathBuf,
    marker: RecoveryPending,
    writer: Arc<Writer>,
}
impl ManualUtcReceipt {
    pub(crate) fn wait_and_verify(&self) -> Result<()> {
        self.writer.wait(self.key.ticket)?;
        let mut bytes = Vec::new();
        fs::File::open(&self.path)?
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4 * 1024 * 1024, "Journal exceeds limit");
        let disk: Disk = serde_json::from_slice(&bytes)?;
        ensure!(
            disk.version == 1
                && disk.manual_ceiling() >= self.key.ceiling
                && disk.manual_abort_utc_ceiling != u64::MAX
                && disk.recovery_pending.as_ref() == Some(&self.marker),
            "Manual UTC reservation readback changed"
        );
        disk.current.validate()?;
        self.marker.validate()
    }
    pub(crate) fn key(&self) -> ManualUtcKey {
        self.key
    }
}

pub struct Store {
    analytics: crate::launch_analytics::Journal,
    path: Option<PathBuf>,
    writer: Option<Arc<Writer>>,
    last_write: u64,
    closed: bool,
    recovery_owner: u64,
    recovery_revision_staged: bool,
    recovery_activation_pending: bool,
    last_reset: Option<(ClockRecord, ClockRecord)>,
    data: Disk,
    observer: bool,
    pub synchronized: bool,
    pub error: Option<String>,
    born: Instant,
    /// When the current launch lock began (process start for a restored lock).
    /// Board readbacks must be observed after this to release it.
    launch_locked_at: Instant,
    /// Bumped whenever inhibition or the launch lock is set or released, so
    /// an undo can tell that nothing else changed them since its Launch.
    launch_inhibit_serial: u64,
    baseline_mono_ms: u64,
    baseline_elapsed_ms: Option<i64>,
}
/// Captures the actual durable primary journal prefix and RAM close owner.
/// This fence alone is never permission to reset physical boards.
#[derive(Clone)]
pub(crate) struct RecoveryFence {
    owner: u64,
    ticket: u64,
    clock: ClockRecord,
    writer: Arc<Writer>,
    revision_staged: bool,
}
pub type Shared = Arc<crate::unpin::Mutex<Store>>;

fn t0(clock: &LaunchClockMsg) -> Option<i64> {
    match clock.kind {
        LaunchClockKind::Idle => None,
        LaunchClockKind::TPlus => clock.anchor_timestamp_ms,
        LaunchClockKind::TMinus => clock
            .anchor_timestamp_ms
            .map(|at| at.saturating_add(clock.duration_ms.unwrap_or(0))),
    }
}
fn atomic_save(path: &Path, data: &Disk) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = path.with_extension(format!("clock-pending-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(data)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "Launch history file is full; export/archive before recording more events"
    );
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}
impl Store {
    /// Launch stays locked after a real Launch/Fire attempt until the boards
    /// verify healthy (`release_launch_lock`) or Reset all boards completes.
    /// A recovery attempt alone, an Abort or a T-clock reset never sets it.
    // Safety catalog (About safety): launch-lock-reset. Keep backend/src/safety_catalog_rules.rs in step.
    pub fn launch_locked(&self) -> bool {
        self.data
            .launch_attempt
            .unwrap_or(self.data.automatic_actions_inhibited)
    }
}

/// Await a captured persistence ticket off the async/RX thread, without holding clock locks.
pub async fn flush(waiter: Option<(Arc<Writer>, u64)>) -> Result<()> {
    if let Some((writer, ticket)) = waiter {
        tokio::task::spawn_blocking(move || writer.wait(ticket)).await??;
    }
    Ok(())
}

#[cfg(test)]
#[path = "launch_history/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "launch_history/carried_recovery_tests.rs"]
mod carried_recovery_tests;
#[cfg(test)]
#[path = "launch_history/reset_policy_tests.rs"]
mod reset_policy_tests;
#[cfg(test)]
#[path = "launch_history/resync_journal_tests.rs"]
mod resync_journal_tests;
