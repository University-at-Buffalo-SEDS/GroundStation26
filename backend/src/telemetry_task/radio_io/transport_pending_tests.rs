use super::*;
use std::error::Error;
struct BlockThenRetry {
    expected_priority: u8,
    attempts: Arc<AtomicUsize>,
    release: Arc<AtomicUsize>,
    entered: std::sync::mpsc::Sender<usize>,
}
impl CommsDevice for BlockThenRetry {
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, _: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        let attempt = self.attempts.fetch_add(1, Ordering::AcqRel);
        self.entered.send(attempt).unwrap();
        while self.release.load(Ordering::Acquire) <= attempt {
            thread::sleep(Duration::from_millis(1));
        }
        if attempt == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        Ok(())
    }
    fn send_data_with_priority(
        &mut self,
        bytes: &[u8],
        priority: u8,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        assert_eq!(
            priority, self.expected_priority,
            "worker lost the selected priority across retry"
        );
        self.send_data(bytes)
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}
#[test]
fn rejected_enqueue_does_not_leave_phantom_transport_ownership() {
    let activity = TransportTxActivity::default();
    assert!(
        activity
            .try_enqueue(|| Err(sedsnet::TelemetryError::Io("side tx busy")))
            .is_err()
    );
    assert!(!activity.has_pending());
    activity
        .try_enqueue(|| {
            assert!(activity.has_pending(), "ownership must precede handoff");
            Ok(())
        })
        .unwrap();
    assert!(activity.has_pending());
    activity.complete();
    assert!(!activity.has_pending());
}
#[tokio::test]
async fn software_owner_survives_queue_pop_active_write_and_retry_in_all_workers() {
    for (legacy, prioritize_rx) in [(false, false), (true, false), (false, true)] {
        let state = crate::state::tests::test_app_state().await;
        let activity = state.transport_tx_activity.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicUsize::new(0));
        let (entered, observed) = std::sync::mpsc::channel();
        let (sender, receiver) = mpsc::unbounded_channel();
        activity
            .try_enqueue(|| {
                sender
                    .send((16, vec![1, 2, 3]))
                    .map_err(|_| sedsnet::TelemetryError::Io("test queue closed"))
            })
            .unwrap();
        assert!(
            state.has_pending_transport_tx() && activity.has_pending_control(),
            "queued work must block clear"
        );
        let workers = spawn_comms_worker_threads(
            Arc::new(Router::new(Default::default())),
            state.clone(),
            CommsWorkerHandle {
                transport_activity: Some(activity.clone()),
                name: "pending_fixture",
                tx_budget: None,
                comms: Arc::new(Mutex::new(Box::new(BlockThenRetry {
                    expected_priority: 16,
                    attempts: attempts.clone(),
                    release: release.clone(),
                    entered,
                }))),
                tx_comms: None,
                side_id: 0,
                tx_rx: receiver,
                legacy_single_worker: legacy,
                prioritize_rx,
                dedicated_radio_io: false,
            },
        )
        .unwrap();
        let result = (|| -> Result<(), &'static str> {
            if observed.recv_timeout(Duration::from_secs(2)) != Ok(0) {
                return Err("first write not reached");
            }
            if !state.has_pending_transport_tx() || !activity.has_pending_control() {
                return Err("ownership disappeared during active write");
            }
            release.store(1, Ordering::Release);
            if observed.recv_timeout(Duration::from_secs(2)) != Ok(1) {
                return Err("failed write dropped instead of retried");
            }
            if !state.has_pending_transport_tx() || !activity.has_pending_control() {
                return Err("ownership disappeared across retry");
            }
            release.store(2, Ordering::Release);
            for _ in 0..2000 {
                if !activity.has_pending() && !activity.has_pending_control() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err("successful write did not release ownership")
        })();
        release.store(usize::MAX, Ordering::Release);
        state.request_shutdown();
        drop(sender);
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(
            result.is_ok(),
            "legacy={legacy} rx_priority={prioritize_rx}: {result:?}"
        );
        assert!(!activity.has_pending() && !activity.has_pending_control());
    }
}
#[test]
fn dedicated_retry_retains_software_owner_and_exact_capacity_priority() {
    let activity = TransportTxActivity::default();
    let budget = TxQueueBudget::new(2048);
    let (sender, mut receiver) = mpsc::unbounded_channel();
    activity
        .try_enqueue(|| budget.try_send(&sender, 0, &[1, 2, 3]))
        .unwrap();
    let mut commands = VecDeque::new();
    let mut telemetry = VecDeque::new();
    assert!(drain_radio_tx_queue(
        &mut receiver,
        "fixture",
        &mut commands,
        &mut telemetry,
        8,
        Some(&activity),
        Some(&budget)
    ));
    let (entered, _observed) = std::sync::mpsc::channel();
    let mut device = BlockThenRetry {
        expected_priority: 0,
        attempts: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(AtomicUsize::new(usize::MAX)),
        entered,
    };
    let now = std::time::Instant::now();
    let mut until = Some(now + Duration::from_secs(4));
    let mut uplink = true;
    let mut sent = 0;
    let mut last = None;
    let mut next = None;
    let mut error_time = 0;
    let mut suppressed = 0;
    for round in 0..2 {
        let wrote = send_while_uplink_window_open(
            &mut device,
            "fixture",
            &mut commands,
            &mut telemetry,
            8,
            Duration::from_secs(5),
            true,
            Some(now),
            Some(now),
            Duration::ZERO,
            Duration::ZERO,
            &mut until,
            &mut uplink,
            &mut sent,
            &mut last,
            &mut next,
            &mut error_time,
            &mut suppressed,
            Some(&activity),
            Some(&budget),
        );
        assert_eq!(wrote, round == 1);
        assert_eq!(activity.has_pending(), round == 0);
        assert_eq!(
            budget.pending.load(Ordering::Acquire),
            if round == 0 { 3 } else { 0 }
        );
        assert_eq!(telemetry.len(), if round == 0 { 1 } else { 0 });
    }
}
#[test]
fn dedicated_backlog_eviction_releases_only_discarded_telemetry() {
    let activity = TransportTxActivity::default();
    let (sender, mut receiver) = mpsc::unbounded_channel();
    for byte in 1..=3 {
        activity
            .try_enqueue(|| {
                sender
                    .send((0, vec![byte]))
                    .map_err(|_| sedsnet::TelemetryError::Io("closed"))
            })
            .unwrap();
    }
    let mut commands = VecDeque::new();
    let mut telemetry = VecDeque::new();
    assert!(drain_radio_tx_queue(
        &mut receiver,
        "fixture",
        &mut commands,
        &mut telemetry,
        1,
        Some(&activity),
        None
    ));
    assert_eq!(telemetry.len(), 1);
    assert!(activity.has_pending());
    activity.complete();
    assert!(!activity.has_pending());
}
