use super::*;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OutageAckTarget {
    pub condition_authority: String,
    pub condition_occurrence_id: String,
    pub outage_authority: String,
    pub outage_occurrence_id: String,
    pub source: String,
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
    let mut targets = Vec::new();
    for &key in registry.current.keys() {
        if let Key::BoardOffline(board) = key
            && let Some(outage) = confirmed(key)
        {
            targets.push(OutageAckTarget::new(outage, outage));
            if registry.reported_stale_source == Some(board)
                && let Some(readout) = confirmed(Key::TankOverpressureProtectionDegraded)
                && readout.source == outage.source
            {
                targets.push(OutageAckTarget::new(readout, outage));
            }
        }
    }
    targets
}

pub(super) fn project(records: &mut [Record], targets: &[OutageAckTarget]) -> Vec<String> {
    let readout_key = Key::TankOverpressureProtectionDegraded.wire();
    for row in records
        .iter_mut()
        .filter(|row| row.key == readout_key && row.state == ConditionState::Active)
    {
        if let Some(link) = targets.iter().find(|link| {
            link.condition_occurrence_id == row.occurrence_id
                && link.condition_authority == row.authority
                && link.outage_occurrence_id != row.occurrence_id
        }) {
            row.cause_id = Some(format!("board_offline:{}", link.source));
        } else if row.cause_id.as_deref() == Some(Key::BoardOffline(BoardKey::Vb).wire().as_str()) {
            row.cause_id = Some(row.key.clone());
        }
    }
    active_display_occurrences(records)
}
