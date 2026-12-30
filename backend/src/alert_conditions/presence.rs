//! Display classification of conditions about boards that are not connected.
//!
//! A board the station has not heard since this start, or one that went away
//! while nothing needs it, is "not connected" (grey on the board views), not a
//! warning or an error. This module only decides what the operator's condition
//! view lists. The registry state, its journal, `current_state` and every
//! station refusal read the full registry and are not changed by it.
use super::*;

/// What the station knows about the boards right now, for the display only.
/// `heard`: heard at least once since this station start. `connected`: heard
/// now. `needed`: a running sequence, a non-idle flight state or a
/// pressurised tank (last valid tank pressure above `TRUST_ZERO_PSI`, 30 psi)
/// needs the board, so its loss is an error again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presence {
    pub heard: BTreeSet<BoardKey>,
    pub connected: BTreeSet<BoardKey>,
    pub needed: BTreeSet<BoardKey>,
}

impl Registry {
    /// Record the station's current board presence. A change advances the
    /// revision (no journal row), so every viewer gets the new display.
    pub(crate) fn set_presence(&mut self, presence: Presence) -> Change {
        if self.presence == presence {
            return Change::default();
        }
        self.presence = presence;
        self.advance();
        let key = Key::TankOverpressureProtectionDegraded;
        let marks = self.restored
            && self
                .current
                .get(&key)
                .is_some_and(|r| r.state == ConditionState::Active && !r.while_needed)
            && self.degraded_matters();
        if !marks {
            return Change {
                changed: true,
                journal: None,
            };
        }
        // The active row now matters (the Valve Board became connected or
        // needed): journal that, so a restart keeps it listed.
        let record = {
            let row = self.current.get_mut(&key).expect("checked above");
            row.while_needed = true;
            row.clone()
        };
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

    /// Whether this run's active tank protection row matters now: the Valve
    /// Board is connected or needed, or the reason is not the missing board.
    pub(super) fn degraded_matters(&self) -> bool {
        let vb = BoardKey::Vb;
        self.presence.connected.contains(&vb)
            || self.presence.needed.contains(&vb)
            || !self
                .reported_stale_source
                .is_some_and(|source| source.board == vb)
    }

    /// Whether `record` only says that a board is not connected while nothing
    /// needs it:
    /// - a `board_offline:<B>` row restored from an earlier run (state unknown)
    ///   while B has not been heard since this start;
    /// - the tank overpressure protection row while the Valve Board is not
    ///   connected, when it is a row restored from an earlier run (not
    ///   confirmed this run) or an active row whose only reason is the missing
    ///   fresh reading from that board. A restored row that mattered before the
    ///   restart (`while_needed`: active while the board was connected or
    ///   needed, e.g. a pressurised tank) stays listed until the Valve Board has
    ///   been heard this run;
    /// - a `safety_types_not_urgent:<B>` row restored from an earlier run (state
    ///   unknown) while B has not been heard since this start: only B's own
    ///   BOARD_HEALTH can confirm or clear it, and B's absence is the
    ///   board_offline row's to show.
    ///
    /// Never for a resolved row, a needed board, a connected Valve Board (its
    /// stale or untrusted data is the normal error) or any other condition.
    pub(super) fn not_connected(&self, record: &Record) -> bool {
        let Some(key) = Key::from_wire(&record.key) else {
            return false;
        };
        let presence = &self.presence;
        match (key, record.state) {
            (_, ConditionState::Resolved) => false,
            (Key::BoardOffline(board), ConditionState::Unknown) => {
                record.authority != self.authority
                    && !presence.heard.contains(&board)
                    && !presence.needed.contains(&board)
            }
            (Key::SafetyTypesNotUrgent(board), ConditionState::Unknown) => {
                record.authority != self.authority && !presence.heard.contains(&board)
            }
            (Key::TankOverpressureProtectionDegraded, state) => {
                let vb = BoardKey::Vb;
                if presence.connected.contains(&vb) || presence.needed.contains(&vb) {
                    return false;
                }
                match state {
                    ConditionState::Unknown => {
                        record.authority != self.authority
                            && !(record.while_needed && !presence.heard.contains(&vb))
                    }
                    ConditionState::Active => self
                        .reported_stale_source
                        .is_some_and(|source| source.board == vb),
                    ConditionState::Resolved => false,
                }
            }
            _ => false,
        }
    }

    /// The snapshot every viewer is served: [`Registry::snapshot`] without the
    /// rows [`Registry::not_connected`] names, without their outage links and
    /// without awaiting evidence that only those rows stood for. The registry,
    /// its checkpoints and its journal keep every row.
    pub fn display_snapshot(&self) -> Snapshot {
        let mut snapshot = self.snapshot();
        let hidden: Vec<(String, String)> = snapshot
            .records
            .iter()
            .filter(|record| self.not_connected(record))
            .map(|record| (record.authority.clone(), record.occurrence_id.clone()))
            .collect();
        if hidden.is_empty() {
            return snapshot;
        }
        let is_hidden = |authority: &str, occurrence: &str| {
            hidden
                .iter()
                .any(|(a, o)| a == authority && o == occurrence)
        };
        let hidden_keys: BTreeSet<String> = snapshot
            .records
            .iter()
            .filter(|r| is_hidden(&r.authority, &r.occurrence_id))
            .map(|r| r.key.clone())
            .collect();
        snapshot
            .records
            .retain(|r| !is_hidden(&r.authority, &r.occurrence_id));
        snapshot.outage_ack_targets.retain(|target| {
            !is_hidden(&target.condition_authority, &target.condition_occurrence_id)
                && !is_hidden(&target.outage_authority, &target.outage_occurrence_id)
        });
        snapshot.active_display_occurrence_ids =
            outages::project(&mut snapshot.records, &snapshot.outage_ack_targets);
        snapshot
            .awaiting_evidence
            .retain(|key| !hidden_keys.contains(key));
        snapshot.complete = self.complete_awaiting_only(&hidden_keys);
        snapshot
    }
}

#[cfg(test)]
#[path = "presence_tests.rs"]
mod tests;
