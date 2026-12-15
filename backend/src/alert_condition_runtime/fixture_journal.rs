//! Real SQLite journal for in-process readout and administrator-note fixtures.
use super::*;
use std::sync::Arc;
use tokio::sync::mpsc;

pub(crate) struct FixtureJournal {
    receiver: mpsc::Receiver<DbQueueItem>,
    store: Option<Store>,
}

impl FixtureJournal {
    pub(crate) async fn attach(state: &mut Arc<AppState>, directory: &std::path::Path) -> Self {
        let (sender, receiver) = mpsc::channel(16);
        let fixture = Arc::get_mut(state).unwrap();
        fixture.db_queue_tx = sender;
        fixture.placeholder_db_path = directory
            .join("fixture-placeholder.db")
            .to_string_lossy()
            .into_owned();
        let store = initialize(state).await;
        assert!(store.is_some(), "fixture journal failed to open");
        observe(
            state,
            Key::StationHeartbeatEnqueue,
            ConditionState::Resolved,
            "Bench receiver ready.".into(),
            1,
        );
        Self { receiver, store }
    }

    pub(crate) async fn flush(&mut self, state: &AppState) {
        while let Ok(item) = self.receiver.try_recv() {
            let DbQueueItem::Condition(work) = item else {
                panic!("unexpected work in notification-only fixture")
            };
            write(state, &mut self.store, work).await;
        }
        let snapshot = state.alert_conditions.snapshot();
        assert!(snapshot.persistence_error.is_none(), "journal write failed");
        assert!(
            snapshot.complete,
            "all expected observations must be confirmed"
        );
        let stored = self.store.as_ref().unwrap().restore().await.unwrap();
        for row in snapshot.journal_records() {
            assert!(
                stored.iter().any(|record| record == &row),
                "durable row differs from the original occurrence"
            );
        }
    }
}
