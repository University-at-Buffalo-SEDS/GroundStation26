use super::*;
fn notice(id: u64) -> PersistentNotification {
    PersistentNotification {
        id,
        timestamp_ms: id as i64,
        message: "T clock reset".into(),
        persistent: false,
        action_label: None,
        action_cmd: None,
    }
}
#[test]
fn connection_history_and_repeated_snapshots_do_not_replay_events() {
    let mut history = vec![notice(1), notice(2)];
    let mut connection_cutoff = history.last().unwrap().id;
    assert!(new_notification_events(&history, &mut connection_cutoff).is_empty());
    history.push(notice(3));
    let events = new_notification_events(&history, &mut connection_cutoff);
    assert_eq!(events.iter().map(|n| n.id).collect::<Vec<_>>(), vec![3]);
    assert!(new_notification_events(&history, &mut connection_cutoff).is_empty());
    let mut reconnect_cutoff = history.last().unwrap().id;
    assert!(new_notification_events(&history, &mut reconnect_cutoff).is_empty());
    let live = serde_json::to_value(WsOutMsg::Notification(notice(4))).unwrap();
    assert_eq!(live["ty"], "Notification");
    assert_eq!(
        serde_json::to_value(WsOutMsg::Notifications(history)).unwrap()["ty"],
        "Notifications"
    );
}
