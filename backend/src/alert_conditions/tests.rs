use super::*;
#[test]
fn only_verified_current_outages_offer_an_explicit_acknowledgement_target() {
    let board = Key::BoardOffline(BoardKey::Daq);
    let mut registry = Registry::new("bench".into(), [board]);
    registry.restore(Vec::new()).unwrap();
    registry.observe(
        board,
        ConditionState::Active,
        "Bench link offline".into(),
        10,
    );
    let view = serde_json::to_value(registry.snapshot()).unwrap();
    let target = &view["outage_ack_targets"][0];
    assert_eq!(
        target["source"], "DAQ",
        "missing confirmed board outage target"
    );
    assert_eq!(target["condition_authority"], "bench");
    assert_eq!(
        target["condition_occurrence_id"],
        view["records"][0]["occurrence_id"]
    );
    assert_eq!(
        target["outage_occurrence_id"],
        target["condition_occurrence_id"]
    );
    assert_eq!(target["outage_authority"], target["condition_authority"]);
    assert_eq!(view["records"][0]["severity"], "warning");
    registry.observe(board, ConditionState::Unknown, "Awaiting data".into(), 20);
    let view = serde_json::to_value(registry.snapshot()).unwrap();
    assert_eq!(view["outage_ack_targets"], serde_json::json!([]));
    assert_eq!(view["records"][0]["state"], "unknown");
}
#[test]
fn test_fire_view_drops_av_bay_conditions_and_keeps_the_rest() {
    let record = |key: Key| Record {
        cause_id: Some(key.wire()),
        key: key.wire(),
        occurrence_id: key.wire(),
        authority: "a".into(),
        severity: key.severity(),
        source: key.source().into(),
        message: String::new(),
        state: ConditionState::Active,
        raised_at_ms: 1,
        updated_at_ms: 1,
        resolved_at_ms: None,
        change: 0,
        while_needed: false,
    };
    let keys = [
        Key::BoardAbort(BoardKey::Rf),
        Key::BoardOffline(BoardKey::Fc),
        Key::BoardAbort(BoardKey::Pb),
        Key::BoardAbort(BoardKey::Vb),
        Key::BoardOffline(BoardKey::Gb),
        Key::GatewayLowVoltage,
        Key::SafetyTypesNotUrgent(BoardKey::Pb),
        Key::SafetyTypesNotUrgent(BoardKey::Rf),
        Key::SafetyTypesNotUrgent(BoardKey::Fc),
        Key::SafetyTypesNotUrgent(BoardKey::Daq),
    ];
    let snapshot = Snapshot {
        active_display_occurrence_ids: vec![],
        outage_ack_targets: vec![],
        version: 1,
        authority: "a".into(),
        revision: 1,
        complete: true,
        evaluated: keys
            .iter()
            .map(|k| KnownCondition {
                key: k.wire(),
                source: k.source().into(),
            })
            .collect(),
        awaiting_evidence: vec![Key::BoardOffline(BoardKey::Rf).wire()],
        persistence_error: None,
        history_integrity: None,
        records: keys.iter().map(|k| record(*k)).collect(),
    }
    .without_boards(&AV_BAY);
    let kept: Vec<_> = snapshot.records.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(
        kept,
        [
            "board_abort:VB",
            "board_offline:GB",
            "gateway_low_voltage:GB",
            "safety_types_not_urgent:DAQ"
        ]
    );
    assert_eq!(snapshot.evaluated.len(), 4);
    assert!(snapshot.awaiting_evidence.is_empty());
}
/// One warning per board, keyed and sourced by board; a clear resolves only
/// that board's row and never opens one.
#[test]
fn safety_declaration_rows_are_per_board_warnings() {
    let vb = Key::SafetyTypesNotUrgent(BoardKey::Vb);
    let ab = Key::SafetyTypesNotUrgent(BoardKey::Ab);
    assert_eq!(vb.wire(), "safety_types_not_urgent:VB");
    assert_eq!(
        Key::from_wire("safety_types_not_urgent:GB"),
        Some(Key::SafetyTypesNotUrgent(BoardKey::Gb))
    );
    assert_eq!(Key::from_wire("safety_types_not_urgent:XX"), None);
    assert_eq!((vb.severity(), vb.source()), (Severity::Warning, "VB"));
    let mut r = registry();
    r.observe(ab, ConditionState::Resolved, "AB clear".into(), 5);
    assert!(r.snapshot().records.is_empty(), "a clear opens no row");
    r.observe(vb, ConditionState::Active, "VB set".into(), 10);
    r.observe(ab, ConditionState::Active, "AB set".into(), 11);
    r.observe(vb, ConditionState::Resolved, "VB clear".into(), 20);
    let view = r.snapshot();
    let row = |key: Key| view.records.iter().find(|x| x.key == key.wire()).unwrap();
    assert_eq!(row(vb).state, ConditionState::Resolved);
    assert_eq!(row(ab).state, ConditionState::Active);
    assert_ne!(row(vb).occurrence_id, row(ab).occurrence_id);
    assert_eq!(
        view.active_display_occurrence_ids,
        [row(ab).occurrence_id.clone()]
    );
}
fn registry() -> Registry {
    let mut r = Registry::new("station-epoch".into(), [Key::GatewayLowVoltage]);
    r.restore(Vec::new()).unwrap();
    r
}
fn commit(r: &mut Registry, change: Change) {
    if let Some(entry) = change.journal {
        assert!(r.journal_succeeded(&entry.authority, entry.revision));
    }
}
#[test]
fn first_evidence_and_journal_completion_are_required_for_complete_snapshot() {
    let mut r = registry();
    assert!(!r.snapshot().complete);
    let change = r.observe(
        Key::GatewayLowVoltage,
        ConditionState::Active,
        "Low voltage".into(),
        100,
    );
    assert!(!r.snapshot().complete);
    commit(&mut r, change);
    assert!(r.snapshot().complete);
    let id = r.snapshot().records[0].occurrence_id.clone();
    let change = r.observe(
        Key::GatewayLowVoltage,
        ConditionState::Resolved,
        "Voltage recovered".into(),
        200,
    );
    assert_eq!(r.snapshot().records[0].state, ConditionState::Resolved);
    assert!(!r.snapshot().complete);
    commit(&mut r, change);
    assert!(r.snapshot().complete);
    let change = r.observe(
        Key::GatewayLowVoltage,
        ConditionState::Active,
        "Low voltage again".into(),
        300,
    );
    commit(&mut r, change);
    assert_eq!(r.snapshot().records.len(), 2);
    assert_ne!(r.snapshot().records[0].occurrence_id, id);
}
#[test]
fn restored_active_is_unknown_and_wrong_authority_cannot_confirm_persistence() {
    let mut old = registry();
    let c = old.observe(
        Key::GatewayLowVoltage,
        ConditionState::Active,
        "Low".into(),
        1,
    );
    commit(&mut old, c);
    let mut next = Registry::new("new-epoch".into(), []);
    next.restore(old.snapshot().records).unwrap();
    assert!(!next.snapshot().complete);
    assert_eq!(next.snapshot().records[0].state, ConditionState::Unknown);
    let c = next.observe(
        Key::GatewayLowVoltage,
        ConditionState::Resolved,
        "Recovered by current evidence".into(),
        2,
    );
    let entry = c.journal.unwrap();
    assert!(!next.journal_succeeded("old-epoch", entry.revision));
    assert!(!next.snapshot().complete);
    assert!(next.journal_succeeded("new-epoch", entry.revision));
    assert!(next.snapshot().complete);
}
#[test]
fn producer_keys_do_not_clear_each_other_and_repeated_evidence_does_not_write_again() {
    let mut r = Registry::new("epoch".into(), []);
    r.restore(Vec::new()).unwrap();
    for key in [
        Key::BoardOffline(BoardKey::Daq),
        Key::BoardOffline(BoardKey::Vb),
    ] {
        let c = r.observe(key, ConditionState::Active, "Offline".into(), 1);
        commit(&mut r, c);
    }
    let c = r.observe(
        Key::BoardOffline(BoardKey::Daq),
        ConditionState::Resolved,
        "Online".into(),
        2,
    );
    commit(&mut r, c);
    assert_eq!(
        r.snapshot()
            .records
            .iter()
            .filter(|record| record.state == ConditionState::Active)
            .count(),
        1
    );
    let revision = r.snapshot().revision;
    assert!(
        !r.observe(
            Key::BoardOffline(BoardKey::Vb),
            ConditionState::Active,
            "Offline".into(),
            3
        )
        .changed
    );
    assert_eq!(r.snapshot().revision, revision);
}
#[test]
fn clearing_history_drops_only_resolved_records_and_requires_a_durable_checkpoint() {
    let mut r = Registry::new("station-epoch".into(), [Key::GatewayLowVoltage]);
    assert!(
        r.clear_resolved_history().is_err(),
        "history still loading from the journal cannot be cleared"
    );
    r.restore(Vec::new()).unwrap();
    let abort = Key::BoardAbort(BoardKey::Fc);
    for (key, at) in [(abort, 10), (Key::GatewayLowVoltage, 20)] {
        let c = r.observe(key, ConditionState::Active, "Raised".into(), at);
        commit(&mut r, c);
        let c = r.observe(key, ConditionState::Resolved, "Cleared".into(), at + 1);
        commit(&mut r, c);
    }
    let c = r.observe(abort, ConditionState::Active, "Raised again".into(), 30);
    commit(&mut r, c);
    for (state, at) in [(ConditionState::Active, 31), (ConditionState::Unknown, 32)] {
        let c = r.observe(
            Key::StationHeartbeatEnqueue,
            state,
            "Unconfirmed".into(),
            at,
        );
        commit(&mut r, c);
    }
    assert!(!r.needs_repair());
    let before = r.snapshot().revision;

    assert_eq!(r.clear_resolved_history(), Ok(2));

    let snapshot = r.snapshot();
    assert!(
        snapshot.revision > before,
        "viewers must see a new revision"
    );
    assert_eq!(snapshot.records.len(), 2);
    assert!(
        snapshot
            .records
            .iter()
            .all(|record| record.state != ConditionState::Resolved)
    );
    assert_eq!(r.current_state(abort), Some(ConditionState::Active));
    assert_eq!(
        r.current_state(Key::StationHeartbeatEnqueue),
        Some(ConditionState::Unknown)
    );
    assert!(
        r.needs_repair(),
        "the cleared history must be checkpointed to the journal"
    );
    let stale = snapshot.revision;
    let c = r.observe(
        abort,
        ConditionState::Active,
        "Raised again, new detail".into(),
        32,
    );
    commit(&mut r, c);
    assert!(!r.checkpoint_succeeded("station-epoch", stale));
    assert!(r.needs_repair());
    let current = r.snapshot().revision;
    assert!(r.checkpoint_succeeded("station-epoch", current));
    assert!(!r.needs_repair());
    assert_eq!(r.clear_resolved_history(), Ok(0));
}
#[test]
fn resolved_history_is_bounded_without_evicting_active_or_hiding_journal_failure() {
    let mut r = registry();
    let c = r.observe(
        Key::GatewayLowVoltage,
        ConditionState::Active,
        "Low".into(),
        0,
    );
    commit(&mut r, c);
    for index in 0..550 {
        for state in [ConditionState::Active, ConditionState::Resolved] {
            let c = r.observe(
                Key::StationHeartbeatEnqueue,
                state,
                "Enqueue state".into(),
                index,
            );
            commit(&mut r, c);
        }
    }
    assert_eq!(r.snapshot().records.len(), HISTORY_PER_SEVERITY + 1);
    assert!(
        r.snapshot()
            .records
            .iter()
            .any(|record| record.key == Key::GatewayLowVoltage.wire()
                && record.state == ConditionState::Active)
    );
    let c = r.observe(
        Key::GatewayLowVoltage,
        ConditionState::Resolved,
        "Recovered".into(),
        600,
    );
    let e = c.journal.unwrap();
    r.journal_failed(&e.authority, e.revision, "Queue refused transition".into());
    assert!(!r.snapshot().complete);
    let stale = r.snapshot().revision;
    r.observe(
        Key::StationHeartbeatEnqueue,
        ConditionState::Active,
        "Failed".into(),
        601,
    );
    assert!(!r.checkpoint_succeeded("station-epoch", stale));
    assert!(!r.snapshot().complete);
}
#[test]
fn bounded_pending_and_failed_restore_never_appear_complete() {
    let mut r = registry();
    for index in 0..100 {
        r.observe(
            Key::GatewayLowVoltage,
            if index % 2 == 0 {
                ConditionState::Active
            } else {
                ConditionState::Resolved
            },
            "State".into(),
            index,
        );
    }
    assert!(r.pending.len() <= MAX_PENDING_JOURNAL);
    assert!(r.snapshot().persistence_error.is_some());
    assert!(!r.snapshot().complete);
    let mut bad = Registry::new("new".into(), []);
    bad.restore_failed("Read failed".into());
    assert!(!bad.snapshot().complete);
    assert_eq!(Key::from_wire("board_offline:unbounded-source"), None);
}
fn complete_entries(registry: &mut Registry, entries: Vec<JournalEntry>) {
    for entry in entries {
        assert!(registry.journal_succeeded(&entry.authority, entry.revision));
    }
}
#[test]
fn bootstrap_transient_and_recurrence_bind_exact_occurrences_in_original_order() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut prior = Registry::new("prior".into(), []);
    prior.restore(Vec::new()).unwrap();
    prior.observe(key, ConditionState::Active, "DAQ Abort".into(), 1234);
    let prior_id = prior.current_link(key).unwrap().condition_occurrence_id;
    let mut next = Registry::new("next".into(), []);
    next.observe_error(
        key,
        "DAQ Abort".into(),
        1234,
        2000,
        "Original Abort event".into(),
    );
    next.observe(key, ConditionState::Resolved, "DAQ clear".into(), 2100);
    next.observe_error(
        key,
        "DAQ Abort".into(),
        2200,
        2201,
        "Recurrence event".into(),
    );
    next.observe(key, ConditionState::Resolved, "DAQ clear".into(), 2300);
    let entries = next.restore(prior.snapshot().records).unwrap();
    let errors = next.take_ready_errors();
    assert_eq!(errors.len(), 2);
    assert_eq!(errors[0].timestamp_ms, 2000);
    assert_eq!(errors[1].timestamp_ms, 2201);
    assert_eq!(
        errors[0]
            .condition
            .as_ref()
            .unwrap()
            .condition_occurrence_id,
        prior_id
    );
    assert_ne!(
        errors[1]
            .condition
            .as_ref()
            .unwrap()
            .condition_occurrence_id,
        prior_id
    );
    assert!(errors.iter().all(|error| next.accepts_ready_error(error)));
    complete_entries(&mut next, entries);
    let snapshot = next.snapshot();
    assert!(snapshot.complete);
    assert_eq!(snapshot.records.len(), 2);
    assert_eq!(snapshot.records[0].raised_at_ms, 1234);
    assert_eq!(snapshot.records[1].raised_at_ms, 2200);
    assert!(
        snapshot
            .records
            .iter()
            .all(|record| record.state == ConditionState::Resolved)
    );
}
#[test]
fn first_ever_bootstrap_fault_cleared_before_restore_keeps_history_and_identity() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut r = Registry::new("new".into(), []);
    r.observe_error(key, "Abort".into(), 10, 11, "Error".into());
    r.observe(key, ConditionState::Resolved, "Clear".into(), 12);
    let entries = r.restore(Vec::new()).unwrap();
    let errors = r.take_ready_errors();
    complete_entries(&mut r, entries);
    assert!(r.snapshot().complete);
    assert_eq!(r.snapshot().records[0].raised_at_ms, 10);
    assert_eq!(r.snapshot().records[0].resolved_at_ms, Some(12));
    assert_eq!(
        errors[0]
            .condition
            .as_ref()
            .unwrap()
            .condition_occurrence_id,
        r.snapshot().records[0].occurrence_id
    );
}
#[test]
fn repeated_active_polls_do_not_exhaust_bootstrap_receipts_or_shift_first_time() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut r = Registry::new("new".into(), []);
    r.observe_error(key, "Abort".into(), 10, 11, "Error".into());
    for time in 20..10020 {
        r.observe(key, ConditionState::Active, "Abort".into(), time);
    }
    assert_eq!(r.staged.len(), 1);
    assert!(r.staged_detail_bytes <= MAX_BOOTSTRAP_DETAIL_BYTES);
    let entries = r.restore(Vec::new()).unwrap();
    complete_entries(&mut r, entries);
    assert_eq!(r.snapshot().records[0].raised_at_ms, 10);
    assert_eq!(r.take_ready_errors().len(), 1);
}
#[test]
fn overflow_latches_typed_integrity_and_checkpoint_or_restart_cannot_clear_gap() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut r = Registry::new("new".into(), []);
    for n in 0..32 {
        r.observe_error(key, "Abort".into(), n * 10, n * 10 + 1, "Error".into());
        r.observe(key, ConditionState::Resolved, "Clear".into(), n * 10 + 2);
    }
    r.observe_error(
        key,
        "Abort".into(),
        1000,
        1001,
        "Overflow retained as opaque error".into(),
    );
    assert_eq!(r.staged.len(), 64);
    let fallback = r.take_ready_errors();
    assert_eq!(fallback.len(), 1);
    assert!(fallback[0].condition.is_none());
    let entries = r.restore(Vec::new()).unwrap();
    complete_entries(&mut r, entries);
    assert!(!r.snapshot().complete);
    let marker = r.snapshot().history_integrity.unwrap();
    assert_eq!(marker.kind, IntegrityKind::BootstrapHistoryIncomplete);
    let before = r.snapshot();
    assert!(r.checkpoint_succeeded(&before.authority, before.revision));
    assert!(!r.snapshot().complete);
    let mut restart = Registry::new("restart".into(), []);
    restart.restore_integrity(Some(marker.clone())).unwrap();
    restart.restore(r.snapshot().records).unwrap();
    restart.observe(key, ConditionState::Resolved, "Fresh clear".into(), 2000);
    assert!(!restart.snapshot().complete);
    assert_eq!(restart.snapshot().history_integrity, Some(marker));
}
#[test]
fn bootstrap_detail_budget_is_independent_of_transition_count_and_utf8_content() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut r = Registry::new("new".into(), []);
    for n in 0..9 {
        r.observe(
            key,
            if n % 2 == 0 {
                ConditionState::Active
            } else {
                ConditionState::Resolved
            },
            "é".repeat(2000),
            n,
        );
    }
    assert_eq!(r.staged.len(), 8);
    assert_eq!(r.staged_detail_bytes, 32000);
    assert!(r.snapshot().history_integrity.is_some());
    assert!(!r.snapshot().complete);
}
#[test]
fn foreign_bootstrap_epoch_cannot_publish_a_correlated_error_in_new_runtime() {
    let key = Key::BoardAbort(BoardKey::Daq);
    let mut first = Registry::new("first".into(), []);
    first.restore(Vec::new()).unwrap();
    first.observe_error(key, "Abort".into(), 10, 11, "Error".into());
    let error = first.take_ready_errors().pop().unwrap();
    assert!(first.accepts_ready_error(&error));
    let mut other = Registry::new("other".into(), []);
    other.restore(first.snapshot().records).unwrap();
    assert!(!other.accepts_ready_error(&error));
    assert!(
        other
            .snapshot()
            .records
            .iter()
            .any(|record| record.state == ConditionState::Unknown)
    );
}
#[test]
fn unknown_evidence_never_opens_an_occurrence_but_keeps_an_active_one() {
    let mut r = Registry::new("station-epoch".into(), [Key::GatewayLowVoltage]);
    r.restore(Vec::new()).unwrap();
    let key = Key::GatewayLowVoltage;
    // A board's first packets before time sync: evidence, not an alert.
    let c = r.observe(key, ConditionState::Unknown, "Unconfirmed".into(), 10);
    assert!(c.journal.is_none());
    assert!(r.snapshot().records.is_empty());
    assert_eq!(r.current_state(key), None);
    assert!(r.snapshot().awaiting_evidence.is_empty());
    // A real low reading still raises, and Unknown keeps it on screen.
    let c = r.observe(key, ConditionState::Active, "Low".into(), 20);
    commit(&mut r, c);
    let c = r.observe(key, ConditionState::Unknown, "Unconfirmed".into(), 30);
    commit(&mut r, c);
    let record = &r.snapshot().records[0];
    assert_eq!(record.state, ConditionState::Unknown);
    assert_eq!((record.raised_at_ms, record.updated_at_ms), (20, 30));
    let c = r.observe(key, ConditionState::Resolved, "Recovered".into(), 40);
    commit(&mut r, c);
    assert_eq!(r.snapshot().records[0].resolved_at_ms, Some(40));
}

#[test]
fn display_priority_follows_the_remaining_active_cause() {
    fn record(id: &str, cause: Option<&str>, severity: Severity) -> Record {
        Record {
            key: id.into(),
            occurrence_id: id.into(),
            cause_id: cause.map(str::to_owned),
            authority: "desk".into(),
            source: "fixture".into(),
            severity,
            message: "Synthetic observation".into(),
            state: ConditionState::Active,
            raised_at_ms: 1000,
            updated_at_ms: 1000,
            resolved_at_ms: None,
            change: 0,
            while_needed: false,
        }
    }
    for pair in [
        "board_offline:VB",
        "pressure:desk:inlet",
        "mass:desk:left",
        "clock:desk:reference",
    ] {
        let mut rows = vec![
            record("warning", Some(pair), Severity::Warning),
            record("error", Some(pair), Severity::Error),
            record("other sensor", Some("other-input"), Severity::Warning),
            record("legacy", None, Severity::Warning),
            record("second error", Some(pair), Severity::Error),
            record("another authority", Some(pair), Severity::Warning),
        ];
        rows[5].authority = "other station".into();
        assert_eq!(
            active_display_occurrences(&rows),
            [
                "error",
                "other sensor",
                "legacy",
                "second error",
                "another authority"
            ]
        );
        rows[1].state = ConditionState::Resolved;
        assert!(
            !active_display_occurrences(&rows)
                .iter()
                .any(|id| id == "warning")
        );
        rows[4].state = ConditionState::Unknown;
        assert_eq!(
            active_display_occurrences(&rows),
            ["warning", "other sensor", "legacy", "another authority"]
        );
        assert_eq!(rows[4].state, ConditionState::Unknown);
        rows[0].state = ConditionState::Resolved;
        assert_eq!(
            active_display_occurrences(&rows),
            ["other sensor", "legacy", "another authority"]
        );
        assert_eq!(rows.len(), 6);
    }
}

/// Review msg361: rows journaled before the version counter existed load
/// with `change` 0 and restore as usual.
#[test]
fn journal_rows_without_a_version_load_as_change_zero() {
    let row: Record = serde_json::from_str(
        r#"{"key":"station_heartbeat_enqueue","cause_id":"station_heartbeat_enqueue","occurrence_id":"old:1","authority":"old","severity":"warning","source":"station","message":"queue","state":"active","raised_at_ms":1,"updated_at_ms":1,"resolved_at_ms":null}"#,
    )
    .unwrap();
    assert_eq!((row.change, row.while_needed), (0, false));
    let mut registry = Registry::new("now".into(), [Key::StationHeartbeatEnqueue]);
    registry.restore(vec![row]).unwrap();
    assert_eq!(registry.snapshot().records[0].change, 0);
    let json = serde_json::to_value(&registry.snapshot().records[0]).unwrap();
    assert_eq!(json["change"], 0, "served");
}
/// MAX_KEYS is exactly the key space `from_wire` accepts, so the served
/// `evaluated`/`awaiting_evidence` lists can never exceed it.
#[test]
fn max_keys_is_the_accepted_key_space() {
    let all = Key::all();
    assert_eq!(all.len(), MAX_KEYS);
    assert_eq!(MAX_KEYS, 26);
    let unique: BTreeSet<_> = all.iter().map(|k| k.wire()).collect();
    assert_eq!(unique.len(), MAX_KEYS);
    for key in &all {
        assert_eq!(Key::from_wire(&key.wire()), Some(*key));
    }
    let mut accepted = 0;
    for prefix in ["board_offline:", "board_abort:", "safety_types_not_urgent:"] {
        for board in BoardKey::ALL {
            if let Some(key) = Key::from_wire(&format!("{prefix}{}", board.sender())) {
                assert!(all.contains(&key));
                accepted += 1;
            }
        }
    }
    assert_eq!(accepted + 3, MAX_KEYS);
}
