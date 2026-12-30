//! Display classification of not-connected boards (Rylan msg358/359, B7, B10).
use super::*;

const READOUT: Key = Key::TankOverpressureProtectionDegraded;
const VB_OFFLINE: Key = Key::BoardOffline(BoardKey::Vb);

fn earlier_row(key: Key, n: u64) -> Record {
    Record {
        key: key.wire(),
        cause_id: Some(key.wire()),
        occurrence_id: format!("earlier:{n}"),
        authority: "earlier".into(),
        severity: key.severity(),
        source: key.source().into(),
        message: "from the earlier run".into(),
        state: ConditionState::Active,
        raised_at_ms: 10,
        updated_at_ms: 10,
        resolved_at_ms: None,
        change: 0,
        while_needed: false,
    }
}

/// A station run after a restart with the earlier run's degraded-protection
/// error (and its VB outage warning) restored, every board absent.
fn restarted() -> Registry {
    let mut registry = Registry::new("now".into(), [READOUT, VB_OFFLINE]);
    registry
        .restore(vec![earlier_row(VB_OFFLINE, 1), earlier_row(READOUT, 2)])
        .unwrap();
    registry
}

fn keys(snapshot: &Snapshot) -> Vec<&str> {
    snapshot.records.iter().map(|r| r.key.as_str()).collect()
}

#[test]
fn restored_rows_about_a_board_not_heard_since_the_start_are_not_listed() {
    let registry = restarted();
    let full = registry.snapshot();
    assert_eq!(keys(&full).len(), 2);
    assert!(!full.complete, "the registry still awaits evidence");
    let shown = registry.display_snapshot();
    assert!(shown.records.is_empty(), "{:?}", keys(&shown));
    assert!(shown.awaiting_evidence.is_empty());
    assert!(shown.outage_ack_targets.is_empty());
    assert!(shown.active_display_occurrence_ids.is_empty());
    assert!(
        shown.complete,
        "nothing else is awaited: the view is complete"
    );
    assert_eq!(shown.revision, full.revision);
    // The registry and everything a safety check reads are unchanged.
    assert_eq!(
        registry.current_state(READOUT),
        Some(ConditionState::Unknown)
    );
    assert_eq!(
        registry.current_state(VB_OFFLINE),
        Some(ConditionState::Unknown)
    );
    assert_eq!(registry.snapshot(), full);
}

#[test]
fn the_restored_error_shows_again_when_the_valve_board_is_connected_or_needed() {
    for presence in [
        Presence {
            heard: [BoardKey::Vb].into(),
            connected: [BoardKey::Vb].into(),
            ..Default::default()
        },
        Presence {
            needed: [BoardKey::Vb].into(),
            ..Default::default()
        },
    ] {
        let mut registry = restarted();
        let before = registry.snapshot().revision;
        assert!(registry.set_presence(presence.clone()).changed);
        let shown = registry.display_snapshot();
        assert!(
            shown.revision > before,
            "a presence change is a new revision"
        );
        let readout = shown
            .records
            .iter()
            .find(|r| r.key == READOUT.wire())
            .expect("the error is listed again");
        assert_eq!(readout.severity, Severity::Error);
        assert_eq!(readout.state, ConditionState::Unknown);
        assert!(!shown.complete);
        assert!(shown.awaiting_evidence.contains(&READOUT.wire()));
        assert!(
            !registry.set_presence(presence).changed,
            "no change, no revision"
        );
    }
}

#[test]
fn a_restored_outage_row_shows_once_its_board_was_heard_this_run() {
    let mut registry = restarted();
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        ..Default::default()
    });
    let shown = registry.display_snapshot();
    assert_eq!(keys(&shown), [VB_OFFLINE.wire()], "the VB went away again");
}

/// Same run: the VB was heard, then lost while idle and unpressurised. Its
/// outage warning is the one item; the degraded error is not stacked on it.
#[test]
fn a_valve_board_lost_while_nothing_needs_it_is_one_outage_warning() {
    let mut registry = Registry::new("now".into(), [READOUT, VB_OFFLINE]);
    registry.restore(Vec::new()).unwrap();
    registry.observe(VB_OFFLINE, ConditionState::Active, "VB offline".into(), 20);
    registry.observe_with_readout_source(
        READOUT,
        ConditionState::Active,
        "Tank overpressure protection degraded: no fresh tank pressure reading.".into(),
        21,
        Some(ReadoutSource {
            board: BoardKey::Vb,
            absent: true,
        }),
    );
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        ..Default::default()
    });
    let full = registry.snapshot();
    let error = full
        .records
        .iter()
        .find(|r| r.key == READOUT.wire())
        .unwrap()
        .occurrence_id
        .clone();
    assert!(full.active_display_occurrence_ids.contains(&error));
    let shown = registry.display_snapshot();
    assert_eq!(keys(&shown), [VB_OFFLINE.wire()]);
    assert_eq!(shown.active_display_occurrence_ids.len(), 1);
    assert_eq!(
        registry.current_state(READOUT),
        Some(ConditionState::Active),
        "the protection state is unchanged"
    );

    // During a fill or with a pressurised tank the VB is needed: error again.
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        needed: [BoardKey::Vb].into(),
        ..Default::default()
    });
    let shown = registry.display_snapshot();
    assert!(shown.active_display_occurrence_ids.contains(&error));
    assert_eq!(shown.records.len(), 2);
}

/// Stale or untrusted data from a connected VB is the normal error.
#[test]
fn a_connected_valve_board_with_untrusted_pressure_is_an_error() {
    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(Vec::new()).unwrap();
    registry.observe_with_readout_source(
        READOUT,
        ConditionState::Active,
        "Tank overpressure protection degraded: no fresh tank pressure reading.".into(),
        21,
        Some(ReadoutSource {
            board: BoardKey::Vb,
            absent: false,
        }),
    );
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        connected: [BoardKey::Vb].into(),
        ..Default::default()
    });
    assert_eq!(keys(&registry.display_snapshot()), [READOUT.wire()]);
    // A sensor fault (no missing-reading source) is never "not connected".
    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(Vec::new()).unwrap();
    registry.observe(
        READOUT,
        ConditionState::Active,
        "Tank overpressure protection degraded: implausible step.".into(),
        21,
    );
    assert_eq!(keys(&registry.display_snapshot()), [READOUT.wire()]);
}

/// A recurrence after the cause cleared is a new occurrence, listed again.
#[test]
fn a_recurrence_is_a_new_occurrence_and_is_listed() {
    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(Vec::new()).unwrap();
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        connected: [BoardKey::Vb].into(),
        ..Default::default()
    });
    let raise = |registry: &mut Registry, at| {
        registry.observe(READOUT, ConditionState::Active, "degraded".into(), at);
        registry
            .current_link(READOUT)
            .unwrap()
            .condition_occurrence_id
    };
    let first = raise(&mut registry, 10);
    registry.observe(READOUT, ConditionState::Resolved, "trusted".into(), 11);
    let second = raise(&mut registry, 12);
    assert_ne!(first, second);
    let shown = registry.display_snapshot();
    assert!(shown.active_display_occurrence_ids.contains(&second));
}

#[test]
fn resolved_and_other_conditions_are_never_hidden() {
    let mut registry = Registry::new("now".into(), [Key::GatewayLowVoltage]);
    let mut resolved = earlier_row(READOUT, 3);
    resolved.state = ConditionState::Resolved;
    resolved.resolved_at_ms = Some(11);
    registry
        .restore(vec![
            resolved,
            earlier_row(Key::BoardAbort(BoardKey::Vb), 4),
            earlier_row(Key::GatewayLowVoltage, 5),
        ])
        .unwrap();
    assert_eq!(registry.display_snapshot().records.len(), 3);
}

/// Review msg360 item 3: a degraded row that was active while it mattered
/// before the restart (pressurised tank: VB needed) stays listed, with flight
/// state Idle and VB absent, until the VB has been heard this run.
#[test]
fn a_restored_row_that_mattered_stays_listed_until_the_valve_board_is_heard() {
    let mut mattered = earlier_row(READOUT, 2);
    mattered.while_needed = true;
    let mut registry = Registry::new("now".into(), [READOUT, VB_OFFLINE]);
    registry
        .restore(vec![earlier_row(VB_OFFLINE, 1), mattered])
        .unwrap();
    let shown = registry.display_snapshot();
    assert_eq!(keys(&shown), [READOUT.wire()]);
    assert!(shown.awaiting_evidence.contains(&READOUT.wire()));
    assert!(!shown.complete);
    // Heard once this run, then gone again while nothing needs it: back to
    // the ordinary rule. The degraded row is not connected; the restored
    // outage row now stands for the board as the one item.
    registry.set_presence(Presence {
        heard: [BoardKey::Vb].into(),
        ..Default::default()
    });
    assert_eq!(keys(&registry.display_snapshot()), [VB_OFFLINE.wire()]);
    assert_eq!(
        registry.current_state(READOUT),
        Some(ConditionState::Unknown)
    );
}

/// The mark is journaled when the row is raised while VB is needed, or when VB
/// becomes needed while the row is active; never for a row raised while
/// nothing needed the absent VB.
#[test]
fn whether_the_row_mattered_is_journaled() {
    let absent = Some(ReadoutSource {
        board: BoardKey::Vb,
        absent: true,
    });
    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(Vec::new()).unwrap();
    let raised = registry.observe_with_readout_source(
        READOUT,
        ConditionState::Active,
        "no fresh reading".into(),
        100,
        absent,
    );
    assert!(
        !raised.journal.unwrap().record.while_needed,
        "only not connected"
    );
    let needed = registry.set_presence(Presence {
        needed: [BoardKey::Vb].into(),
        ..Default::default()
    });
    assert!(
        needed.journal.unwrap().record.while_needed,
        "pressurised now"
    );
    // Already marked: a later presence change journals nothing.
    assert!(registry.set_presence(Presence::default()).journal.is_none());

    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(Vec::new()).unwrap();
    registry.set_presence(Presence {
        needed: [BoardKey::Vb].into(),
        ..Default::default()
    });
    let raised = registry.observe_with_readout_source(
        READOUT,
        ConditionState::Active,
        "no fresh reading".into(),
        100,
        absent,
    );
    assert!(raised.journal.unwrap().record.while_needed);
}

/// Review msg360/361: `change` (and `updated_at_ms`) move on a state or message change
/// (an acknowledgement older than that no longer covers the row) and not on a
/// repeat of the same message (debounce unchanged).
#[test]
fn a_state_or_message_change_moves_updated_at_and_a_repeat_does_not() {
    let mut registry = Registry::new("now".into(), [READOUT]);
    registry.restore(vec![earlier_row(READOUT, 2)]).unwrap();
    let restored = &registry.snapshot().records[0];
    assert_eq!(
        (restored.updated_at_ms, restored.change),
        (10, 0),
        "restoring is no change"
    );
    let observe = |registry: &mut Registry, message: &str, at: i64| {
        registry.observe(READOUT, ConditionState::Active, message.into(), at)
    };
    let active = observe(&mut registry, "from the earlier run", 200)
        .journal
        .unwrap()
        .record;
    assert_eq!(
        (active.updated_at_ms, active.change),
        (200, 1),
        "Unknown to Active"
    );
    assert!(
        observe(&mut registry, "from the earlier run", 300)
            .journal
            .is_none()
    );
    let current = &registry.snapshot().records[0];
    assert_eq!(
        (current.updated_at_ms, current.change),
        (200, 1),
        "a repeat is no change"
    );
    let record = observe(&mut registry, "stale during fill", 400)
        .journal
        .unwrap()
        .record;
    assert_eq!(
        (
            record.occurrence_id.as_str(),
            record.updated_at_ms,
            record.change
        ),
        ("earlier:2", 400, 2)
    );
}

/// A restored safety-declaration warning (to-do 996): while its board has not
/// been heard since the restart it is neither listed nor awaited (the view is
/// complete); once the board is heard its own BOARD_HEALTH decides it.
#[test]
fn restored_safety_declaration_row_waits_for_its_board_without_blocking_the_view() {
    let key = Key::SafetyTypesNotUrgent(BoardKey::Daq);
    let mut registry = Registry::new("now".into(), []);
    registry.restore(vec![earlier_row(key, 1)]).unwrap();
    let full = registry.snapshot();
    assert_eq!(full.awaiting_evidence, [key.wire()]);
    assert!(!full.complete);
    let shown = registry.display_snapshot();
    assert!(shown.records.is_empty(), "{:?}", keys(&shown));
    assert!(shown.awaiting_evidence.is_empty());
    assert!(shown.complete);
    assert_eq!(registry.current_state(key), Some(ConditionState::Unknown));

    // Another board heard does not unhide it.
    let mut presence = Presence::default();
    presence.heard.insert(BoardKey::Vb);
    registry.set_presence(presence.clone());
    assert!(registry.display_snapshot().records.is_empty());

    // Its board heard: listed (still unknown) until its report decides.
    presence.heard.insert(BoardKey::Daq);
    presence.connected.insert(BoardKey::Daq);
    registry.set_presence(presence);
    let shown = registry.display_snapshot();
    assert_eq!(keys(&shown), [key.wire().as_str()]);
    assert!(!shown.complete);
    registry.observe(key, ConditionState::Resolved, "DAQ clear".into(), 50);
    let shown = registry.display_snapshot();
    // (`complete` also waits for the journal write, not done in this test.)
    assert!(shown.awaiting_evidence.is_empty());
    assert!(
        shown
            .records
            .iter()
            .all(|r| r.key == key.wire() && r.state == ConditionState::Resolved)
    );
}
