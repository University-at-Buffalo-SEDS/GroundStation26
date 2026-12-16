use super::*;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OutageAckTarget {
    pub condition_authority: String,
    pub condition_occurrence_id: String,
    pub outage_authority: String,
    pub outage_occurrence_id: String,
    pub source: String,
}

/// What the tank pressure readout publisher reports about its missing reading:
/// the board that delivers it, and whether the station sees that board as not
/// connected right now (its own link view, also before a board_offline row
/// exists, e.g. in Startup or when the board was never heard this session).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadoutSource {
    pub board: BoardKey,
    pub absent: bool,
}

impl OutageAckTarget {
    fn new(condition: &Record, outage: &Record) -> Self {
        Self {
            condition_authority: condition.authority.clone(),
            condition_occurrence_id: condition.occurrence_id.clone(),
            outage_authority: outage.authority.clone(),
            outage_occurrence_id: outage.occurrence_id.clone(),
            source: outage.source.clone(),
        }
    }
}

pub(super) fn targets(registry: &Registry) -> Vec<OutageAckTarget> {
    let confirmed = |key: Key| {
        registry.current.get(&key).filter(|row| {
            registry.restored
                && registry.evaluated.contains(&key)
                && !registry.awaiting.contains(&key)
                && row.state == ConditionState::Active
                && row.authority == registry.authority
                && row.source == key.source()
        })
    };
    // The degraded readout row: observed active this session, or restored
    // from an earlier session and not confirmed either way yet (Unknown).
    let readout_key = Key::TankOverpressureProtectionDegraded;
    let readout = registry.current.get(&readout_key).filter(|row| {
        registry.restored
            && row.source == readout_key.source()
            && match row.state {
                ConditionState::Active => {
                    registry.evaluated.contains(&readout_key)
                        && !registry.awaiting.contains(&readout_key)
                }
                ConditionState::Unknown => true,
                ConditionState::Resolved => false,
            }
    });
    let stale = registry.reported_stale_source;
    let mut targets = Vec::new();
    for &key in registry.current.keys() {
        if let Key::BoardOffline(board) = key
            && let Some(outage) = confirmed(key)
        {
            targets.push(OutageAckTarget::new(outage, outage));
            if stale.is_some_and(|s| s.board == board)
                && let Some(readout) = readout
                && readout.source == outage.source
            {
                targets.push(OutageAckTarget::new(readout, outage));
            }
        }
    }
    // No board_offline row (Startup raises none, and a board never heard this
    // session has no outage edge), but the station sees the board absent: the
    // readout error itself is the outage to review.
    if let Some(source) = stale.filter(|s| s.absent)
        && confirmed(Key::BoardOffline(source.board)).is_none()
        && let Some(readout) = readout
        && readout.source == source.board.sender()
    {
        targets.push(OutageAckTarget::new(readout, readout));
    }
    targets
}

pub(super) fn project(records: &mut [Record], targets: &[OutageAckTarget]) -> Vec<String> {
    let readout_key = Key::TankOverpressureProtectionDegraded.wire();
    for row in records.iter_mut().filter(|row| {
        row.key == readout_key
            && matches!(row.state, ConditionState::Active | ConditionState::Unknown)
    }) {
        if let Some(link) = targets.iter().find(|link| {
            link.condition_occurrence_id == row.occurrence_id
                && link.condition_authority == row.authority
        }) {
            row.cause_id = Some(format!("board_offline:{}", link.source));
        } else if row
            .cause_id
            .as_deref()
            .is_some_and(|cause| cause.starts_with("board_offline:"))
        {
            row.cause_id = Some(row.key.clone());
        }
    }
    active_display_occurrences(records)
}
