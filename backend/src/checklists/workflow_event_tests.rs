use super::*;
#[test]
fn fire_clears_only_cold_flow_and_late_receipt_replay_cannot_resurrect_it() {
    let path = std::env::temp_dir().join(format!(
        "gse-fire-checklist-{}.json",
        rand::random::<u128>()
    ));
    let mut store = Store::open(path.clone()).unwrap();
    let event = CompletionEvent {
        id: "cold-flow-result".into(),
        sequence: Sequence::NitrogenTest,
        at_ms: 1,
        action: CompletionAction::Passed,
    };
    store.record_sequence(&event).unwrap();
    store
        .update(|d| {
            d.complete_sequence(Sequence::ValveSelfTest, 2);
            Ok(())
        })
        .unwrap();
    store
        .record_sequence(&CompletionEvent {
            id: "fire-consume".into(),
            at_ms: 3,
            action: CompletionAction::Clear,
            ..event.clone()
        })
        .unwrap();
    store = Store::open(path.clone()).unwrap();
    store.record_sequence(&event).unwrap();
    let list = store.document.checklists.last().unwrap();
    assert!(list.items[0].checked);
    assert!(!list.items[1].checked);
    store
        .record_sequence(&CompletionEvent {
            id: "reviewed-override".into(),
            at_ms: 4,
            action: CompletionAction::Override {
                operator: "alice".into(),
            },
            ..event
        })
        .unwrap();
    assert_eq!(
        store.document.checklists.last().unwrap().items[1].completion_source,
        Some(CompletionSource::ManualOverride)
    );
    std::fs::remove_file(path).unwrap();
}
fn completion(id: &str) -> CompletionEvent {
    CompletionEvent {
        id: id.into(),
        sequence: Sequence::NitrogenTest,
        at_ms: 1,
        action: CompletionAction::Passed,
    }
}
fn on_disk() -> Option<Document> {
    std::fs::read(store_path())
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}
/// Runs `work` on its own thread. Returning before the 30 s stall limit
/// while the disk is stalled proves it never waited for the stalled write;
/// no wall-clock budget a loaded host could overrun.
fn without_waiting<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    result
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("waited behind the stalled checklist write")
}
/// A checklist write whose disk has stopped answering holds no reader: the
/// Launch gate and the action-policy refresh return, and still show the
/// last durable document. The writer's caller hears back only once its
/// write is durable, and a second write queued behind it lands on top of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readers_never_wait_for_a_slow_checklist_write() {
    use crate::disk_stall::{Site, Stall};
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "readers_never_wait_for_a_slow_checklist_write",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let before = access(|store| Ok(store.document.clone())).unwrap();
    let stall = Stall::begin(Site::Checklists);
    let (first_done, first) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = first_done.send(sequence_completed(&completion("first-write")));
    });
    assert!(
        tokio::task::block_in_place(|| stall.entered()),
        "the write never reached the disk"
    );
    // Readers go on, and see only what is durable.
    let block = without_waiting(launch_block);
    assert_eq!(block, before.launch_block());
    let refreshed = state.clone();
    without_waiting(move || {
        let mut policy = refreshed.action_policy_snapshot();
        policy.key_enabled = !policy.key_enabled;
        refreshed.set_action_policy(policy);
    });
    assert_eq!(
        without_waiting(|| access(|store| Ok(store.document.clone()))).unwrap(),
        before
    );
    // The writer's caller is still waiting: nothing is durable yet.
    assert!(
        first.try_recv().is_err(),
        "the write reported before it was durable"
    );
    assert!(on_disk().is_none_or(|disk| !disk.completion_events.contains(&"first-write".into())));
    // A second write waits its turn behind the first.
    let (second_done, second) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = second_done.send(sequence_completed(&completion("second-write")));
    });
    drop(stall);
    let timeout = std::time::Duration::from_secs(20);
    assert_eq!(first.recv_timeout(timeout).unwrap(), Ok(()));
    assert!(
        on_disk()
            .unwrap()
            .completion_events
            .contains(&"first-write".into()),
        "reported before durable"
    );
    assert_eq!(second.recv_timeout(timeout).unwrap(), Ok(()));
    let disk = on_disk().unwrap();
    let tail = &disk.completion_events[disk.completion_events.len() - 2..];
    assert_eq!(
        tail,
        ["first-write".to_string(), "second-write".to_string()]
    );
    assert_eq!(
        disk.revision,
        before.revision + 2,
        "each write builds on the one before"
    );
    assert_eq!(access(|store| Ok(store.document.clone())).unwrap(), disk);
}
/// A checklist write that fails reports its error and leaves the in-memory
/// document as it was: nothing the file does not hold is ever shown.
#[tokio::test]
async fn a_failed_checklist_write_changes_nothing_and_reports() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "a_failed_checklist_write_changes_nothing_and_reports",
    ) {
        return;
    }
    let before = access(|store| Ok(store.document.clone())).unwrap();
    // The document cannot be renamed over a directory.
    let path = store_path();
    std::fs::create_dir_all(&path).unwrap();
    assert!(sequence_completed(&completion("refused-write")).is_err());
    assert_eq!(access(|store| Ok(store.document.clone())).unwrap(), before);
    std::fs::remove_dir(&path).unwrap();
    sequence_completed(&completion("refused-write")).unwrap();
    let after = access(|store| Ok(store.document.clone())).unwrap();
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(on_disk().unwrap(), after);
}
