//! An absent Pico-Fi peer (umbilical unplugged): no write attempts, one log
//! line per change of presence, writes resume at once on its return, and what
//! a producer enqueues is accepted or refused exactly as before.
use super::peer_link::LOGGED_CHANGES;
use super::*;
use crate::comms::PicoFiTcp;
use std::error::Error;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// The real Pico-Fi device, counting every write the worker attempts.
struct Counted {
    inner: PicoFiTcp,
    attempts: Arc<AtomicUsize>,
}
impl CommsDevice for Counted {
    fn peer_connected(&self) -> Option<bool> {
        self.inner.peer_connected()
    }
    fn connection_generation(&self) -> Option<Arc<AtomicU64>> {
        self.inner.connection_generation()
    }
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        self.inner.send_data(bytes)
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}

pub(super) fn changes(worker: &str) -> Vec<bool> {
    LOGGED_CHANGES
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == worker)
        .map(|(_, connected)| *connected)
        .collect()
}

pub(super) fn frame(n: usize) -> Vec<u8> {
    vec![0xA5, n as u8, (n >> 8) as u8]
}

/// The umbilical side handler's own enqueue (main.rs add_side_packed...).
fn enqueue(
    activity: &TransportTxActivity,
    sender: &mpsc::UnboundedSender<(u8, Vec<u8>)>,
    n: usize,
) -> sedsnet::TelemetryResult<()> {
    activity.try_enqueue_owned(true, frame(n), |owned| {
        sender
            .send((16, owned))
            .map_err(|_| sedsnet::TelemetryError::HandlerError("umbilical_comms tx queue closed"))
    })
}

pub(super) struct Fixture {
    pub(super) state: Arc<AppState>,
    pub(super) activity: Arc<TransportTxActivity>,
    pub(super) sender: mpsc::UnboundedSender<(u8, Vec<u8>)>,
    pub(super) ready: Arc<AtomicU64>,
    pub(super) attempts: Arc<AtomicUsize>,
    written: std::sync::mpsc::Receiver<(u64, Vec<u8>)>,
    workers: Vec<thread::JoinHandle<()>>,
}
impl Fixture {
    pub(super) async fn start(name: &'static str, legacy: bool, prioritize_rx: bool) -> Self {
        let state = crate::state::tests::test_app_state().await;
        let activity = Arc::new(TransportTxActivity::default());
        let ready = Arc::new(AtomicU64::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (inner, written) = PicoFiTcp::detached_for_test(ready.clone());
        let (sender, receiver) = mpsc::unbounded_channel();
        let workers = spawn_comms_worker_threads(
            Arc::new(Router::new(Default::default())),
            state.clone(),
            CommsWorkerHandle {
                transport_activity: Some(activity.clone()),
                name,
                tx_budget: None,
                comms: Arc::new(Mutex::new(Box::new(Counted {
                    inner,
                    attempts: attempts.clone(),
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
        Self {
            state,
            activity,
            sender,
            ready,
            attempts,
            written,
            workers,
        }
    }
    /// Collect `count` written payloads (without the 4-byte Pico-Fi header).
    /// The next `count` frames written. Fails when the writer stalls for
    /// `within` with no frame (not when a loaded host makes the whole drain
    /// slower than that: row 861).
    pub(super) fn collect(&self, count: usize, within: Duration) -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::new();
        while out.len() < count {
            match self.written.recv_timeout(within) {
                Ok((_, bytes)) => out.push(bytes[4..].to_vec()),
                Err(_) => {
                    return Err(format!(
                        "{} of {count} written, then none for {within:?}",
                        out.len()
                    ));
                }
            }
        }
        Ok(out)
    }
    pub(super) fn stop(self) {
        self.state.request_shutdown();
        drop(self.sender);
        for worker in self.workers {
            worker.join().unwrap();
        }
    }
}

#[tokio::test]
async fn absent_peer_gets_no_writes_one_line_per_change_and_resumes_at_once() {
    for (name, legacy, prioritize_rx) in [
        ("peer_fixture_general", false, false),
        ("peer_fixture_legacy", true, false),
        ("peer_fixture_rx_priority", false, true),
    ] {
        let fx = Fixture::start(name, legacy, prioritize_rx).await;
        // Unplugged: the producer's enqueue is accepted as before, and held.
        for n in 0..5 {
            enqueue(&fx.activity, &fx.sender, n).expect("enqueue result unchanged while away");
        }
        // Before: a failed write every ~12 ms (2,550 per 30 s on the station),
        // i.e. about 40 in this half second. Now: none.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            fx.attempts.load(Ordering::Acquire),
            0,
            "{name}: write attempted while away"
        );
        assert!(
            fx.activity.has_pending_control(),
            "{name}: held frames keep their owners"
        );
        assert_eq!(
            changes(name),
            vec![false],
            "{name}: one line for the absent peer"
        );

        // Plugged in: everything held goes out at once, in order.
        let back = Instant::now();
        fx.ready.store(1, Ordering::Release);
        let sent = fx
            .collect(5, Duration::from_millis(500))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            back.elapsed() < Duration::from_millis(250),
            "{name}: resume took {:?}",
            back.elapsed()
        );
        assert_eq!(
            sent,
            (0..5).map(frame).collect::<Vec<_>>(),
            "{name}: order kept"
        );
        assert_eq!(
            fx.attempts.load(Ordering::Acquire),
            5,
            "{name}: one write per frame"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while fx.activity.has_pending() {
            assert!(
                Instant::now() < deadline,
                "{name}: owners not released after the writes"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(changes(name), vec![false, true]);

        // Unplugged again: one more line, and still no attempts.
        fx.ready.store(0, Ordering::Release);
        thread::sleep(Duration::from_millis(50));
        enqueue(&fx.activity, &fx.sender, 9).unwrap();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            fx.attempts.load(Ordering::Acquire),
            5,
            "{name}: attempt after the second unplug"
        );
        assert_eq!(changes(name), vec![false, true, false]);
        fx.ready.store(2, Ordering::Release);
        assert_eq!(
            fx.collect(1, Duration::from_millis(500)).unwrap(),
            vec![frame(9)]
        );
        assert_eq!(changes(name), vec![false, true, false, true]);
        fx.stop();
    }
}

#[tokio::test]
async fn absent_peer_owner_cap_still_refuses_at_once_and_drains_on_return() {
    let name = "peer_fixture_owner_cap";
    let fx = Fixture::start(name, false, false).await;
    for n in 0..4096 {
        enqueue(&fx.activity, &fx.sender, n).expect("below the cap: accepted as before");
    }
    // The producer at the cap still gets its refusal, immediately.
    let asked = Instant::now();
    let refused = enqueue(&fx.activity, &fx.sender, 4096);
    assert!(
        matches!(
            refused,
            Err(sedsnet::TelemetryError::Io("side owner tracking busy"))
        ),
        "{refused:?}"
    );
    assert!(asked.elapsed() < Duration::from_millis(50));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fx.attempts.load(Ordering::Acquire), 0);
    assert_eq!(changes(name), vec![false]);

    fx.ready.store(1, Ordering::Release);
    let sent = fx.collect(4096, Duration::from_secs(10)).unwrap();
    assert_eq!(sent, (0..4096).map(frame).collect::<Vec<_>>());
    let deadline = Instant::now() + Duration::from_secs(2);
    while fx.activity.has_pending() {
        assert!(
            Instant::now() < deadline,
            "owners not released after the drain"
        );
        thread::sleep(Duration::from_millis(1));
    }
    enqueue(&fx.activity, &fx.sender, 4097).expect("accepted again once drained");
    assert_eq!(
        fx.collect(1, Duration::from_millis(500)).unwrap(),
        vec![frame(4097)]
    );
    assert_eq!(changes(name), vec![false, true]);
    fx.stop();
}

#[test]
fn not_connected_write_is_one_change_while_other_failures_keep_the_old_log() {
    let ready = Arc::new(AtomicU64::new(1));
    let (device, _written) = PicoFiTcp::detached_for_test(ready.clone());
    let mut watch = PeerLinkWatch::default();
    let not_connected: Box<dyn Error + Send + Sync> =
        Box::new(std::io::Error::from(std::io::ErrorKind::NotConnected));
    let would_block: Box<dyn Error + Send + Sync> =
        Box::new(std::io::Error::from(std::io::ErrorKind::WouldBlock));
    let name = "peer_fixture_race";
    watch.observe(name, true);
    // Transport still reports the peer present: not a change, old log path.
    assert!(!watch.absorbs_send_error(name, &device, not_connected.as_ref()));
    ready.store(0, Ordering::Release);
    assert!(!watch.absorbs_send_error(name, &device, would_block.as_ref()));
    for _ in 0..100 {
        assert!(watch.absorbs_send_error(name, &device, not_connected.as_ref()));
    }
    assert_eq!(changes(name), vec![true, false]);
}

#[tokio::test]
async fn a_command_queued_at_the_return_is_written_ahead_of_older_held_frames() {
    let name = "peer_fixture_reconnect_priority";
    let fx = Fixture::start(name, false, false).await;
    for n in 0..3000 {
        enqueue(&fx.activity, &fx.sender, n).unwrap();
    }
    thread::sleep(Duration::from_millis(100));
    // A higher-priority frame arrives as the cable goes back in. The old
    // retry loop had every held frame in the backlog already, so it chose by
    // priority among all of them: this frame first. (An opaque frame: a real
    // operator command queued then is dropped, see away_drops.)
    let command = vec![0xC3, 0x01, 0x02];
    fx.activity
        .try_enqueue_owned(true, command.clone(), |owned| {
            fx.sender
                .send((200, owned))
                .map_err(|_| sedsnet::TelemetryError::HandlerError("closed"))
        })
        .unwrap();
    fx.ready.store(1, Ordering::Release);
    let sent = fx.collect(3001, Duration::from_secs(10)).unwrap();
    assert_eq!(
        sent[0], command,
        "priority order on return differs from before"
    );
    assert_eq!(sent[1..].to_vec(), (0..3000).map(frame).collect::<Vec<_>>());
    fx.stop();
}

#[tokio::test]
async fn closed_queue_still_ends_the_worker_while_the_peer_is_away() {
    for (name, legacy) in [
        ("peer_fixture_closed_general", false),
        ("peer_fixture_closed_legacy", true),
    ] {
        let fx = Fixture::start(name, legacy, false).await;
        thread::sleep(Duration::from_millis(50));
        assert_eq!(changes(name), vec![false]);
        let Fixture {
            state,
            sender,
            workers,
            ..
        } = fx;
        drop(sender);
        let deadline = Instant::now() + Duration::from_secs(2);
        // The TX thread (the general worker's receive thread ends at shutdown).
        while !workers[0].is_finished() {
            assert!(
                Instant::now() < deadline,
                "{name}: worker kept running on a closed queue"
            );
            thread::sleep(Duration::from_millis(1));
        }
        state.request_shutdown();
        for worker in workers {
            worker.join().unwrap();
        }
    }
}
