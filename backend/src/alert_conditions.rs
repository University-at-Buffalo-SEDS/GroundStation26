//! Explicit application condition lifecycle. Event acknowledgment is deliberately absent.
//! No disk, network, threshold evaluation, interlock, or actuator operation lives here.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub const HISTORY_PER_SEVERITY: usize = 500;
/// Every key the registry can hold (`Key::all`, test builds): board_offline and
/// board_abort for each board, the three station keys, and
/// safety_types_not_urgent for the boards that report it. The served snapshot
/// lists at most this many `evaluated` and `awaiting_evidence` keys and
/// `HISTORY_PER_SEVERITY * 2 + MAX_KEYS` records; the contract fixture
/// `alerts/condition-limits` gives both to the clients, whose limits follow.
pub const MAX_KEYS: usize = BoardKey::ALL.len() * 2 + 3 + SAFETY_DECLARATION_BOARDS.len();
/// Boards whose BOARD_HEALTH word 6 bit 20 means the safety types were not
/// declared urgent (TELEMETRY_SERVICE_SAFETY 0x10 in GW, DAQ, AB, VB, PB, RF
/// and FC firmware; an FC before its SEDSnet 11.1 build never sets it). Every
/// board but GS (the station itself) has the key.
pub const SAFETY_DECLARATION_BOARDS: [BoardKey; 7] = [
    BoardKey::Rf,
    BoardKey::Fc,
    BoardKey::Pb,
    BoardKey::Gb,
    BoardKey::Ab,
    BoardKey::Vb,
    BoardKey::Daq,
];
const MAX_PENDING_JOURNAL: usize = 64;
const MAX_BOOTSTRAP_TRANSITIONS: usize = 64;
const MAX_BOOTSTRAP_DETAIL_BYTES: usize = 32 * 1024;
const MAX_ERROR_DETAIL_BYTES: usize = 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityKind {
    BootstrapHistoryIncomplete,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct IntegrityMarker {
    pub kind: IntegrityKind,
    pub reason: String,
}
impl IntegrityMarker {
    pub fn validate(&self) -> Result<(), String> {
        if self.reason.is_empty() || self.reason.len() > 1024 {
            Err("Invalid condition integrity marker".into())
        } else {
            Ok(())
        }
    }
}

/// A diagnostic history receipt, never board state/proof authority. Creation
/// scope fences a delayed restore result from another runtime/connection epoch.
#[derive(Clone, Debug)]
pub struct ReadyError {
    pub scope: String,
    pub key: Key,
    pub timestamp_ms: i64,
    pub message: String,
    pub condition: Option<ConditionLink>,
}
struct PendingError {
    timestamp_ms: i64,
    message: String,
}
struct StagedObservation {
    key: Key,
    state: ConditionState,
    message: String,
    at_ms: i64,
    error: Option<PendingError>,
    board_edge: Option<crate::board_abort::AlertEdge>,
}
struct BoardAbortBinding {
    episode: crate::board_abort::AlertEpisode,
    occurrence_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BoardKey {
    Gs,
    Rf,
    Fc,
    Pb,
    Gb,
    Ab,
    Vb,
    Daq,
}
impl BoardKey {
    pub const ALL: [BoardKey; 8] = [
        Self::Gs,
        Self::Rf,
        Self::Fc,
        Self::Pb,
        Self::Gb,
        Self::Ab,
        Self::Vb,
        Self::Daq,
    ];
    pub fn from_sender(sender: &str) -> Option<Self> {
        Some(match sender {
            "GS" => Self::Gs,
            "RF" => Self::Rf,
            "FC" => Self::Fc,
            "PB" => Self::Pb,
            "GB" => Self::Gb,
            "AB" => Self::Ab,
            "VB" => Self::Vb,
            "DAQ" => Self::Daq,
            _ => return None,
        })
    }
    pub fn sender(self) -> &'static str {
        match self {
            Self::Gs => "GS",
            Self::Rf => "RF",
            Self::Fc => "FC",
            Self::Pb => "PB",
            Self::Gb => "GB",
            Self::Ab => "AB",
            Self::Vb => "VB",
            Self::Daq => "DAQ",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Key {
    BoardOffline(BoardKey),
    BoardAbort(BoardKey),
    GatewayLowVoltage,
    StationHeartbeatEnqueue,
    /// The station does not trust the Valve Board tank pressure, so its
    /// overpressure protection only closes the supplies.
    TankOverpressureProtectionDegraded,
    /// The board reports BOARD_HEALTH service fault bit 4: its router refused
    /// to declare the safety types urgent and it retries. Information only.
    SafetyTypesNotUrgent(BoardKey),
}
impl Key {
    pub fn wire(self) -> String {
        match self {
            Self::BoardOffline(board) => format!("board_offline:{}", board.sender()),
            Self::BoardAbort(board) => format!("board_abort:{}", board.sender()),
            Self::SafetyTypesNotUrgent(board) => {
                format!("safety_types_not_urgent:{}", board.sender())
            }
            Self::GatewayLowVoltage => "gateway_low_voltage:GB".into(),
            Self::StationHeartbeatEnqueue => "station_heartbeat_enqueue".into(),
            Self::TankOverpressureProtectionDegraded => {
                "tank_overpressure_protection_degraded:VB".into()
            }
        }
    }
    pub fn from_wire(key: &str) -> Option<Self> {
        if let Some(source) = key.strip_prefix("board_offline:") {
            return BoardKey::from_sender(source).map(Self::BoardOffline);
        }
        if let Some(source) = key.strip_prefix("board_abort:") {
            return BoardKey::from_sender(source).map(Self::BoardAbort);
        }
        if let Some(source) = key.strip_prefix("safety_types_not_urgent:") {
            return BoardKey::from_sender(source)
                .filter(|board| SAFETY_DECLARATION_BOARDS.contains(board))
                .map(Self::SafetyTypesNotUrgent);
        }
        match key {
            "gateway_low_voltage:GB" => Some(Self::GatewayLowVoltage),
            "station_heartbeat_enqueue" => Some(Self::StationHeartbeatEnqueue),
            "tank_overpressure_protection_degraded:VB" => {
                Some(Self::TankOverpressureProtectionDegraded)
            }
            _ => None,
        }
    }
    /// Every key [`Key::from_wire`] accepts ([`MAX_KEYS`] of them).
    #[cfg(test)]
    pub fn all() -> Vec<Key> {
        let mut keys: Vec<Key> = BoardKey::ALL
            .iter()
            .flat_map(|b| [Self::BoardOffline(*b), Self::BoardAbort(*b)])
            .collect();
        keys.extend([
            Self::GatewayLowVoltage,
            Self::StationHeartbeatEnqueue,
            Self::TankOverpressureProtectionDegraded,
        ]);
        keys.extend(SAFETY_DECLARATION_BOARDS.map(Self::SafetyTypesNotUrgent));
        keys
    }
    fn severity(self) -> Severity {
        if matches!(
            self,
            Self::BoardAbort(_) | Self::TankOverpressureProtectionDegraded
        ) {
            Severity::Error
        } else {
            Severity::Warning
        }
    }
    fn source(self) -> &'static str {
        match self {
            Self::BoardOffline(board)
            | Self::BoardAbort(board)
            | Self::SafetyTypesNotUrgent(board) => board.sender(),
            Self::GatewayLowVoltage => "GB",
            Self::StationHeartbeatEnqueue => "station",
            Self::TankOverpressureProtectionDegraded => "VB",
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Error,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConditionState {
    Active,
    Resolved,
    Unknown,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Record {
    pub key: String,
    /// Identity of the underlying condition, scoped by the issuing authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause_id: Option<String>,
    pub occurrence_id: String,
    pub authority: String,
    pub severity: Severity,
    pub source: String,
    pub message: String,
    pub state: ConditionState,
    pub raised_at_ms: i64,
    pub updated_at_ms: i64,
    pub resolved_at_ms: Option<i64>,
    /// Version of this occurrence: counts each change of `state` or `message`
    /// (a repeat does not count). Journaled and served; an acknowledgement
    /// names the version it saw and covers only that one. Rows journaled
    /// before it existed load as 0.
    #[serde(default)]
    pub change: u64,
    /// Tank overpressure protection only: the row was active while the Valve
    /// Board was connected or needed (or for a reason other than the missing
    /// board), so it mattered. Journaled; restored after a restart such a row
    /// stays listed until the Valve Board has been heard (display only, see
    /// `presence.rs`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub while_needed: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct KnownCondition {
    pub key: String,
    pub source: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ConditionLink {
    pub condition_occurrence_id: String,
    pub condition_authority: String,
    pub condition_key: String,
    pub condition_source: String,
    pub condition_snapshot_authority: String,
    pub condition_revision: u64,
}
impl Record {
    pub fn link(&self, snapshot_authority: &str, revision: u64) -> ConditionLink {
        ConditionLink {
            condition_occurrence_id: self.occurrence_id.clone(),
            condition_authority: self.authority.clone(),
            condition_key: self.key.clone(),
            condition_source: self.source.clone(),
            condition_snapshot_authority: snapshot_authority.into(),
            condition_revision: revision,
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub version: u32,
    pub authority: String,
    pub revision: u64,
    pub complete: bool,
    pub evaluated: Vec<KnownCondition>,
    pub awaiting_evidence: Vec<String>,
    pub persistence_error: Option<String>,
    #[serde(default)]
    pub history_integrity: Option<IntegrityMarker>,
    pub records: Vec<Record>,
    /// Active rows for display, in the same order as records. The full journal
    /// retains all severities and all occurrence IDs for history and review.
    #[serde(default)]
    pub active_display_occurrence_ids: Vec<String>,
    /// An administrator may review the named outage while both observations are current.
    #[serde(default)]
    pub outage_ack_targets: Vec<OutageAckTarget>,
}
mod outages;
mod presence;
pub use outages::{OutageAckTarget, ReadoutSource};
pub use presence::Presence;
/// AV-bay boards: a test fire runs without them.
pub const AV_BAY: [BoardKey; 3] = [BoardKey::Rf, BoardKey::Fc, BoardKey::Pb];

impl Snapshot {
    /// Checkpoints keep each condition's underlying identity. Outage links
    /// describe the live view and must be re-established from current evidence.
    pub(crate) fn journal_records(&self) -> Vec<Record> {
        let mut records = self.records.clone();
        for row in &mut records {
            let borrowed = row
                .cause_id
                .as_deref()
                .is_some_and(|cause| cause.starts_with("board_offline:") && *cause != row.key);
            if borrowed {
                row.cause_id = Some(row.key.clone());
            }
        }
        records
    }
    /// The same snapshot without conditions about `boards`, for a mode in which
    /// those boards take no part (a test fire has no AV bay to report on).
    pub fn without_boards(mut self, boards: &[BoardKey]) -> Self {
        let excluded = |key: &str| {
            Key::from_wire(key).is_some_and(|key| match key {
                Key::BoardOffline(board)
                | Key::BoardAbort(board)
                | Key::SafetyTypesNotUrgent(board) => boards.contains(&board),
                _ => false,
            })
        };
        self.records.retain(|record| !excluded(&record.key));
        self.outage_ack_targets.retain(|target| {
            self.records.iter().any(|r| {
                r.authority == target.outage_authority
                    && r.occurrence_id == target.outage_occurrence_id
            }) && self.records.iter().any(|r| {
                r.authority == target.condition_authority
                    && r.occurrence_id == target.condition_occurrence_id
            })
        });
        self.active_display_occurrence_ids =
            outages::project(&mut self.records, &self.outage_ack_targets);
        self.evaluated.retain(|known| !excluded(&known.key));
        self.awaiting_evidence.retain(|key| !excluded(key));
        self
    }
}

fn active_display_occurrences(records: &[Record]) -> Vec<String> {
    let active = || {
        records
            .iter()
            .filter(|record| record.state == ConditionState::Active)
    };
    let cause = |record: &Record| {
        record
            .cause_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty() && id.len() <= 160)
    };
    let errors: BTreeSet<_> = active()
        .filter(|record| record.severity == Severity::Error && cause(record))
        .map(|record| (&record.authority, &record.cause_id))
        .collect();
    active()
        .filter(|record| {
            record.severity == Severity::Error
                || !errors.contains(&(&record.authority, &record.cause_id))
        })
        .map(|record| record.occurrence_id.clone())
        .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct JournalEntry {
    pub authority: String,
    pub revision: u64,
    pub record: Record,
}
#[derive(Default)]
pub struct Change {
    pub changed: bool,
    /// Queue outside the registry lock. The existing DB writer must report
    /// success/failure using this token, not by emitting another alert.
    pub journal: Option<JournalEntry>,
}

pub struct Registry {
    authority: String,
    /// Supplier-authored current display evidence; never restored from a previous station session.
    reported_stale_source: Option<ReadoutSource>,
    revision: u64,
    occurrence: u64,
    restored: bool,
    staged: VecDeque<StagedObservation>,
    staged_detail_bytes: usize,
    ready_errors: VecDeque<ReadyError>,
    bootstrap_incomplete: Option<IntegrityMarker>,
    integrity_persisted: bool,
    evaluated: BTreeSet<Key>,
    awaiting: BTreeSet<Key>,
    current: BTreeMap<Key, Record>,
    warnings: VecDeque<Record>,
    errors: VecDeque<Record>,
    pending: BTreeSet<u64>,
    persistence_error: Option<String>,
    board_edge_sequence: u64,
    board_abort_bindings: BTreeMap<BoardKey, BoardAbortBinding>,
    restored_board_occurrences: BTreeMap<BoardKey, String>,
    history_checkpoint_due: bool,
    /// Board presence for the display only ([`presence`]); never journaled.
    presence: Presence,
}
impl Registry {
    /// Expected keys must reflect the actually configured/running producers.
    /// Every key needs an affirmative first evaluation, including healthy ones.
    pub fn new(authority: String, expected: impl IntoIterator<Item = Key>) -> Self {
        let invalid = authority.is_empty() || authority.len() > 128;
        Self {
            authority,
            reported_stale_source: None,
            revision: 0,
            occurrence: 0,
            restored: false,
            staged: VecDeque::new(),
            staged_detail_bytes: 0,
            ready_errors: VecDeque::new(),
            bootstrap_incomplete: None,
            integrity_persisted: false,
            evaluated: BTreeSet::new(),
            awaiting: expected.into_iter().collect(),
            current: BTreeMap::new(),
            warnings: VecDeque::new(),
            errors: VecDeque::new(),
            pending: BTreeSet::new(),
            persistence_error: invalid.then(|| "Missing condition authority".into()),
            board_edge_sequence: 0,
            board_abort_bindings: BTreeMap::new(),
            restored_board_occurrences: BTreeMap::new(),
            history_checkpoint_due: false,
            presence: Presence::default(),
        }
    }
    fn advance(&mut self) {
        match self.revision.checked_add(1) {
            Some(next) => self.revision = next,
            None => self.persistence_error = Some("Condition revision exhausted".into()),
        }
    }
    fn retain_resolved(&mut self, record: Record) {
        let history = match record.severity {
            Severity::Warning => &mut self.warnings,
            Severity::Error => &mut self.errors,
        };
        history.push_back(record);
        while history.len() > HISTORY_PER_SEVERITY {
            history.pop_front();
        }
    }
    /// Called once with the journal's latest row for each occurrence, ordered
    /// by its durable insertion sequence. Active data from a previous process
    /// is unknown until a current producer confirms it; it never silently clears.
    pub fn restore(&mut self, rows: Vec<Record>) -> Result<Vec<JournalEntry>, String> {
        if self.restored {
            return Err("Condition journal already restored".into());
        }
        if rows.len() > HISTORY_PER_SEVERITY * 2 + MAX_KEYS {
            self.persistence_error = Some("Condition restore exceeds bounded history".into());
            self.advance();
            return Err("Condition restore exceeds bounded history".into());
        }
        let mut ids = BTreeSet::new();
        for record in &rows {
            if Key::from_wire(&record.key).is_none_or(|key| {
                record.source != key.source() || record.severity != key.severity()
            }) || record.authority.is_empty()
                || record.authority.len() > 128
                || !record
                    .occurrence_id
                    .starts_with(&format!("{}:", record.authority))
                || record.message.len() > 4096
                || record.occurrence_id.len() > 160
                || record.occurrence_id.is_empty()
                || !ids.insert(record.occurrence_id.clone())
                || (record.state == ConditionState::Resolved) != record.resolved_at_ms.is_some()
            {
                self.persistence_error = Some("Invalid condition journal".into());
                self.advance();
                return Err("Invalid condition journal".into());
            }
        }
        for mut record in rows {
            let key = Key::from_wire(&record.key).expect("validated key");
            if record.state == ConditionState::Resolved {
                self.retain_resolved(record);
            } else {
                if self.current.contains_key(&key) {
                    self.persistence_error =
                        Some("Conflicting unresolved condition occurrences".into());
                    self.advance();
                    return Err("Conflicting unresolved condition occurrences".into());
                }
                record.state = ConditionState::Unknown;
                record.resolved_at_ms = None;
                if let Key::BoardAbort(board) = key {
                    self.restored_board_occurrences
                        .insert(board, record.occurrence_id.clone());
                }
                self.awaiting.insert(key);
                self.current.insert(key, record);
            }
        }
        self.restored = true;
        self.advance();
        // Replay original typed order. A late clear must not erase a transient
        // Active occurrence or merge a recurrence into a restored older fault.
        let staged = std::mem::take(&mut self.staged);
        self.staged_detail_bytes = 0;
        let mut journal = Vec::new();
        for observation in staged {
            if let Some(edge) = observation.board_edge {
                if let Some(entry) = self.observe_board_abort_edge(edge).journal {
                    journal.push(entry);
                }
                continue;
            }
            let change = self.observe(
                observation.key,
                observation.state,
                observation.message,
                observation.at_ms,
            );
            if let Some(entry) = change.journal {
                journal.push(entry);
            }
            if let Some(error) = observation.error {
                let link = self.current_link(observation.key);
                self.ready_error(observation.key, error, link);
            }
        }
        Ok(journal)
    }
    pub fn restore_failed(&mut self, reason: String) {
        self.persistence_error = Some(reason);
        self.advance();
    }
    pub fn observe(
        &mut self,
        key: Key,
        state: ConditionState,
        message: String,
        at_ms: i64,
    ) -> Change {
        self.observe_with_readout_source(key, state, message, at_ms, None)
    }
    pub(crate) fn observe_with_readout_source(
        &mut self,
        key: Key,
        state: ConditionState,
        message: String,
        at_ms: i64,
        stale_source: Option<ReadoutSource>,
    ) -> Change {
        let source_changed = if self.restored && key == Key::TankOverpressureProtectionDegraded {
            let source = stale_source.filter(|_| state == ConditionState::Active);
            let changed = self.reported_stale_source != source;
            self.reported_stale_source = source;
            changed
        } else {
            false
        };
        let mut change = self.record_observation(key, state, message, at_ms);
        if source_changed && !change.changed {
            self.advance();
            change.changed = true;
        }
        change
    }
    /// The readout publisher's current source evidence without a new
    /// observation: an unconfirmed (restored) degraded row whose board has not
    /// delivered a reading this session. It never changes a condition's state.
    pub(crate) fn report_readout_source(&mut self, source: Option<ReadoutSource>) -> Change {
        let key = Key::TankOverpressureProtectionDegraded;
        let source = source.filter(|_| {
            self.restored
                && self
                    .current
                    .get(&key)
                    .is_some_and(|row| row.state == ConditionState::Unknown)
        });
        if self.reported_stale_source == source {
            return Change {
                changed: false,
                journal: None,
            };
        }
        self.reported_stale_source = source;
        self.advance();
        Change {
            changed: true,
            journal: None,
        }
    }
    fn record_observation(
        &mut self,
        key: Key,
        state: ConditionState,
        message: String,
        at_ms: i64,
    ) -> Change {
        if !self.restored {
            return self.stage(key, state, message, at_ms, None);
        }
        let evaluated_changed = state != ConditionState::Unknown && self.evaluated.insert(key);
        let evidence_changed = self.awaiting.remove(&key) || evaluated_changed;
        // Neither a clear nor an unconfirmable reading opens an occurrence: an
        // operator alert starts only from Active evidence. Unknown keeps an
        // existing occurrence on screen (its recovery is unproven) but never
        // raises one (a board's first packets before time sync are not a fault).
        if state != ConditionState::Active && !self.current.contains_key(&key) {
            if evidence_changed {
                self.advance();
            }
            return Change {
                changed: evidence_changed,
                journal: None,
            };
        }
        if self
            .current
            .get(&key)
            .is_some_and(|record| record.state == state && record.message == message)
        {
            if evidence_changed {
                self.advance();
            }
            return Change {
                changed: evidence_changed,
                journal: None,
            };
        }
        let mut record = if let Some(record) = self.current.remove(&key) {
            record
        } else {
            let Some(next) = self.occurrence.checked_add(1) else {
                self.persistence_error = Some("Condition occurrence identity exhausted".into());
                self.advance();
                return Change {
                    changed: true,
                    journal: None,
                };
            };
            self.occurrence = next;
            Record {
                key: key.wire(),
                cause_id: Some(key.wire()),
                occurrence_id: format!("{}:{next}", self.authority),
                authority: self.authority.clone(),
                severity: key.severity(),
                source: key.source().into(),
                message: String::new(),
                state,
                raised_at_ms: at_ms,
                updated_at_ms: at_ms,
                resolved_at_ms: None,
                change: 0,
                while_needed: false,
            }
        };
        record.change = record.change.saturating_add(1);
        record.state = state;
        record.message = message;
        if key == Key::TankOverpressureProtectionDegraded
            && state == ConditionState::Active
            && self.degraded_matters()
        {
            record.while_needed = true;
        }
        record.updated_at_ms = at_ms;
        record.resolved_at_ms = (state == ConditionState::Resolved).then_some(at_ms);
        if state == ConditionState::Resolved {
            self.retain_resolved(record.clone());
        } else {
            self.current.insert(key, record.clone());
        }
        self.advance();
        if self.pending.len() < MAX_PENDING_JOURNAL {
            self.pending.insert(self.revision);
        } else {
            self.persistence_error = Some(
                "Condition journal backlog exceeded bounded tracking; checkpoint required".into(),
            );
        }
        Change {
            changed: true,
            journal: Some(JournalEntry {
                authority: self.authority.clone(),
                revision: self.revision,
                record,
            }),
        }
    }
    /// The caller supplies an existing typed source and original observation
    /// time. Only legacy history publication is deferred; raw board state is not.
    pub fn observe_error(
        &mut self,
        key: Key,
        condition_message: String,
        raised_at_ms: i64,
        timestamp_ms: i64,
        message: String,
    ) -> Change {
        let error = PendingError {
            timestamp_ms,
            message,
        };
        if key.severity() != Severity::Error
            || error.message.len() > MAX_ERROR_DETAIL_BYTES
            || condition_message.len() > 4096
        {
            self.incomplete(
                "Condition history incomplete: invalid/oversized typed error receipt".into(),
            );
            self.ready_error(key, PendingError { timestamp_ms,
                message: "Condition history incomplete: typed error details exceed the bounded receipt contract".into() }, None);
            return Change {
                changed: true,
                journal: None,
            };
        }
        if !self.restored {
            return self.stage(
                key,
                ConditionState::Active,
                condition_message,
                raised_at_ms,
                Some(error),
            );
        }
        let change = self.observe(key, ConditionState::Active, condition_message, raised_at_ms);
        let link = self.current_link(key);
        self.ready_error(key, error, link);
        change
    }
    pub(crate) fn board_abort_reporting_gap(&mut self, reason: &str) -> Change {
        let before = self.revision;
        self.incomplete(format!(
            "Board Abort reporting history incomplete: {reason}"
        ));
        Change {
            changed: self.revision != before,
            journal: None,
        }
    }
    /// Exact process-local producer chronology, independent of current Launch
    /// readiness. Only the accepted BoardAbort observer creates these receipts.
    pub(crate) fn observe_board_abort_edge(
        &mut self,
        edge: crate::board_abort::AlertEdge,
    ) -> Change {
        use crate::board_abort::AlertEdgeKind;
        let staged_sequence = self
            .staged
            .iter()
            .rev()
            .find_map(|row| row.board_edge.map(|edge| edge.ordinal));
        let seen = staged_sequence.unwrap_or(self.board_edge_sequence);
        if edge.ordinal <= seen {
            return Change::default();
        }
        if edge.ordinal == u64::MAX
            || edge.ordinal != seen.saturating_add(1)
            || edge.at_ms == 0
            || i64::try_from(edge.at_ms).is_err()
            || !crate::board_abort::BOARDS
                .iter()
                .any(|board| board.sender_id() == edge.board.sender())
        {
            self.board_edge_sequence = self.board_edge_sequence.max(edge.ordinal);
            return self.board_abort_reporting_gap("invalid or missing ordered observer receipt");
        }
        if !self.restored {
            if self.staged.len() >= MAX_BOOTSTRAP_TRANSITIONS {
                return self
                    .board_abort_reporting_gap("ordered observer bootstrap budget exceeded");
            }
            self.staged.push_back(StagedObservation {
                key: Key::BoardAbort(edge.board),
                state: if edge.kind == AlertEdgeKind::Raised {
                    ConditionState::Active
                } else {
                    ConditionState::Resolved
                },
                message: String::new(),
                at_ms: edge.at_ms as i64,
                error: None,
                board_edge: Some(edge),
            });
            self.advance();
            return Change {
                changed: true,
                journal: None,
            };
        }
        self.board_edge_sequence = edge.ordinal;
        let key = Key::BoardAbort(edge.board);
        let label = crate::types::Board::from_sender_id(edge.board.sender())
            .map_or(edge.board.sender(), |board| board.as_str());
        match edge.kind {
            AlertEdgeKind::Raised => {
                let Some(episode) = edge.episode.filter(|episode| {
                    episode.ordinal == edge.ordinal
                        && episode.first_abort_ms != 0
                        && i64::try_from(episode.first_abort_ms).is_ok()
                }) else {
                    return self.board_abort_reporting_gap("invalid raised episode identity");
                };
                if self.board_abort_bindings.contains_key(&edge.board)
                    || self
                        .current
                        .get(&key)
                        .is_some_and(|record| record.raised_at_ms != episode.first_abort_ms as i64)
                {
                    return self.board_abort_reporting_gap(
                        "raised episode conflicts with unresolved occurrence",
                    );
                }
                let change = self.observe_error(key, format!("{label} reports Abort"), episode.first_abort_ms as i64,
                    edge.at_ms as i64, format!("{label} reports Abort; new launch is disabled until a fresh actual exit report."));
                if let Some(record) = self.current.get(&key) {
                    self.board_abort_bindings.insert(
                        edge.board,
                        BoardAbortBinding {
                            episode,
                            occurrence_id: record.occurrence_id.clone(),
                        },
                    );
                    self.restored_board_occurrences.remove(&edge.board);
                }
                change
            }
            AlertEdgeKind::AcceptedExit => {
                let expected = if let Some(episode) = edge.episode {
                    self.board_abort_bindings
                        .get(&edge.board)
                        .filter(|binding| binding.episode == episode)
                        .map(|binding| binding.occurrence_id.clone())
                } else if !self.board_abort_bindings.contains_key(&edge.board) {
                    self.restored_board_occurrences.get(&edge.board).cloned()
                } else {
                    None
                };
                if let Some(expected) = expected {
                    if !self
                        .current
                        .get(&key)
                        .is_some_and(|record| record.occurrence_id == expected)
                    {
                        return self.board_abort_reporting_gap(
                            "accepted exit no longer owns its exact occurrence",
                        );
                    }
                    let change = self.observe(
                        key,
                        ConditionState::Resolved,
                        format!("{label} confirmed outside Abort"),
                        edge.at_ms as i64,
                    );
                    self.board_abort_bindings.remove(&edge.board);
                    self.restored_board_occurrences.remove(&edge.board);
                    change
                } else if self.current.contains_key(&key) {
                    self.board_abort_reporting_gap(
                        "accepted exit does not identify current occurrence",
                    )
                } else {
                    // Affirmative validated evidence may evaluate an otherwise
                    // healthy key; absence/default masks never call this path.
                    self.observe(
                        key,
                        ConditionState::Resolved,
                        format!("{label} confirmed outside Abort"),
                        edge.at_ms as i64,
                    )
                }
            }
        }
    }
    fn stage(
        &mut self,
        key: Key,
        state: ConditionState,
        message: String,
        at_ms: i64,
        error: Option<PendingError>,
    ) -> Change {
        // Stable polling is not an occurrence and must not consume this queue.
        if error.is_none()
            && self
                .staged
                .iter()
                .rev()
                .find(|row| row.key == key)
                .is_some_and(|prior| prior.state == state && prior.message == message)
        {
            return Change {
                changed: false,
                journal: None,
            };
        }
        let bytes = message.len() + error.as_ref().map_or(0, |event| event.message.len());
        if message.len() > 4096
            || self.staged.len() >= MAX_BOOTSTRAP_TRANSITIONS
            || bytes > MAX_BOOTSTRAP_DETAIL_BYTES.saturating_sub(self.staged_detail_bytes)
        {
            self.incomplete(
                "Condition history incomplete: ordered startup receipt budget exceeded".into(),
            );
            // Retain the ordinary error history on a real resource failure. It
            // remains opaque/attention; the integrity flag prevents false Nominal.
            if let Some(error) = error {
                self.ready_error(key, error, None);
            }
            return Change {
                changed: true,
                journal: None,
            };
        }
        self.staged_detail_bytes += bytes;
        self.staged.push_back(StagedObservation {
            key,
            state,
            message,
            at_ms,
            error,
            board_edge: None,
        });
        self.advance();
        Change {
            changed: true,
            journal: None,
        }
    }
    fn incomplete(&mut self, reason: String) {
        if self.bootstrap_incomplete.is_none() {
            self.bootstrap_incomplete = Some(IntegrityMarker {
                kind: IntegrityKind::BootstrapHistoryIncomplete,
                reason,
            });
            self.integrity_persisted = false;
            self.advance();
        }
    }
    fn ready_error(&mut self, key: Key, error: PendingError, condition: Option<ConditionLink>) {
        if self.ready_errors.len() >= MAX_BOOTSTRAP_TRANSITIONS {
            self.incomplete("Condition history incomplete: ready receipt budget exceeded".into());
            return;
        }
        self.ready_errors.push_back(ReadyError {
            scope: self.authority.clone(),
            key,
            timestamp_ms: error.timestamp_ms,
            message: error.message,
            condition,
        });
    }
    pub(crate) fn authority(&self) -> &str {
        &self.authority
    }
    pub fn has_authority(&self, authority: &str) -> bool {
        self.authority == authority
    }
    pub fn restore_integrity(&mut self, marker: Option<IntegrityMarker>) -> Result<(), String> {
        if let Some(marker) = marker {
            marker.validate()?;
            self.bootstrap_incomplete = Some(marker);
            self.integrity_persisted = true;
            self.advance();
        }
        Ok(())
    }
    pub fn integrity_marker(&self) -> Option<IntegrityMarker> {
        self.bootstrap_incomplete.clone()
    }
    pub fn integrity_saved(&mut self, authority: &str) -> bool {
        if authority != self.authority || self.bootstrap_incomplete.is_none() {
            return false;
        }
        self.integrity_persisted = true;
        self.advance();
        true
    }
    pub fn integrity_failed(&mut self, authority: &str, reason: String) {
        if authority == self.authority {
            self.persistence_error = Some(reason);
            self.advance();
        }
    }
    pub fn take_ready_errors(&mut self) -> Vec<ReadyError> {
        self.ready_errors.drain(..).collect()
    }
    pub fn accepts_ready_error(&self, error: &ReadyError) -> bool {
        error.scope == self.authority
            && error.key.severity() == Severity::Error
            && error
                .condition
                .as_ref()
                .map_or(self.bootstrap_incomplete.is_some(), |link| {
                    link.condition_snapshot_authority == self.authority
                        && link.condition_revision <= self.revision
                        && link.condition_key == error.key.wire()
                        && link.condition_source == error.key.source()
                })
    }
    pub fn journal_succeeded(&mut self, authority: &str, revision: u64) -> bool {
        if authority != self.authority || !self.pending.remove(&revision) {
            return false;
        }
        self.advance();
        true
    }
    pub fn journal_failed(&mut self, authority: &str, revision: u64, reason: String) -> bool {
        if authority != self.authority || !self.pending.remove(&revision) {
            return false;
        }
        self.persistence_error = Some(reason);
        self.advance();
        true
    }
    /// Recovery requires a durable full snapshot at exactly the current revision.
    /// An old write completion cannot hide a later queue/write failure.
    pub fn checkpoint_succeeded(&mut self, authority: &str, revision: u64) -> bool {
        if authority != self.authority || revision != self.revision || !self.restored {
            return false;
        }
        self.pending.clear();
        self.persistence_error = None;
        self.history_checkpoint_due = false;
        if self.bootstrap_incomplete.is_some() {
            self.integrity_persisted = true;
        }
        self.advance();
        true
    }
    pub fn current_state(&self, key: Key) -> Option<ConditionState> {
        self.current.get(&key).map(|record| record.state)
    }
    pub fn current_link(&self, key: Key) -> Option<ConditionLink> {
        self.current
            .get(&key)
            .map(|record| record.link(&self.authority, self.revision))
    }
    pub fn needs_repair(&self) -> bool {
        self.persistence_error.is_some()
            || self.history_checkpoint_due
            || (self.bootstrap_incomplete.is_some() && !self.integrity_persisted)
    }
    /// Operator history clear. Only resolved occurrences leave; active and
    /// unknown conditions, abort bindings and integrity gaps are untouched.
    /// The journal keeps the old rows until the next checkpoint replaces them.
    pub fn clear_resolved_history(&mut self) -> Result<usize, String> {
        if !self.restored {
            return Err("Condition history is still loading; try again shortly".into());
        }
        let removed = self.warnings.len() + self.errors.len();
        if removed == 0 {
            return Ok(0);
        }
        self.warnings.clear();
        self.errors.clear();
        self.history_checkpoint_due = true;
        self.advance();
        Ok(removed)
    }
    pub fn resolved_history_len(&self) -> Option<usize> {
        self.restored
            .then(|| self.warnings.len() + self.errors.len())
    }
    /// Complete, counting as evaluated the awaited keys (wire form) in `ignored`.
    fn complete_awaiting_only(&self, ignored: &BTreeSet<String>) -> bool {
        self.restored
            && !self.authority.is_empty()
            && self.authority.len() <= 128
            && self
                .awaiting
                .iter()
                .all(|key| ignored.contains(&key.wire()))
            && self.pending.is_empty()
            && self.persistence_error.is_none()
            && self.bootstrap_incomplete.is_none()
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut records: Vec<_> = self
            .current
            .values()
            .chain(self.warnings.iter())
            .chain(self.errors.iter())
            .cloned()
            .collect();
        let outage_ack_targets = outages::targets(self);
        Snapshot {
            version: 1,
            authority: self.authority.clone(),
            revision: self.revision,
            complete: self.complete_awaiting_only(&BTreeSet::new()),
            evaluated: self
                .evaluated
                .iter()
                .map(|key| KnownCondition {
                    key: key.wire(),
                    source: key.source().into(),
                })
                .collect(),
            awaiting_evidence: self.awaiting.iter().map(|key| key.wire()).collect(),
            persistence_error: self.persistence_error.clone().or_else(|| {
                self.bootstrap_incomplete
                    .as_ref()
                    .map(|marker| marker.reason.clone())
            }),
            history_integrity: self.bootstrap_incomplete.clone(),
            active_display_occurrence_ids: outages::project(&mut records, &outage_ack_targets),
            outage_ack_targets,
            records,
        }
    }
}

#[cfg(test)]
mod tests;
