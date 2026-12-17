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

fn changes(worker: &str) -> Vec<bool> {
    LOGGED_CHANGES
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == worker)
        .map(|(_, connected)| *connected)
        .collect()
}

fn frame(n: usize) -> Vec<u8> {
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

struct Fixture {
    state: Arc<AppState>,
    activity: Arc<TransportTxActivity>,
    sender: mpsc::UnboundedSender<(u8, Vec<u8>)>,
    ready: Arc<AtomicU64>,
    attempts: Arc<AtomicUsize>,
    written: std::sync::mpsc::Receiver<(u64, Vec<u8>)>,
    workers: Vec<thread::JoinHandle<()>>,
}
impl Fixture {
    async fn start(name: &'static str, legacy: bool, prioritize_rx: bool) -> Self {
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
    fn collect(&self, count: usize, within: Duration) -> Result<Vec<Vec<u8>>, String> {
        let deadline = Instant::now() + within;
        let mut out = Vec::new();
        while out.len() < count {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.written.recv_timeout(left) {
                Ok((_, bytes)) => out.push(bytes[4..].to_vec()),
                Err(_) => return Err(format!("{} of {count} written in {within:?}", out.len())),
            }
        }
        Ok(out)
    }
    fn stop(self) {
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
    // operator command queued then is dropped, see DROPPED_WHILE_AWAY.)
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

// --- Commands queued while the peer is away are dropped, not sent late. ---

use super::peer_link::{AwayDrops, DROP_REPORTS, DROPPED_WHILE_AWAY, queued_command_kind};

/// A canonical station frame of `name`, as the router puts it on the side.
fn canonical(name: &str, stamp: u64, payload: &[u8]) -> Vec<u8> {
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            stamp,
            Arc::from(payload.to_vec()),
        )
        .unwrap(),
    )
    .to_vec()
}

fn enqueue_at(fx: &Fixture, priority: u8, bytes: Vec<u8>) {
    fx.activity
        .try_enqueue_owned(true, bytes, |owned| {
            fx.sender
                .send((priority, owned))
                .map_err(|_| sedsnet::TelemetryError::HandlerError("closed"))
        })
        .unwrap();
}

fn reports(worker: &str) -> Vec<String> {
    DROP_REPORTS
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| name == worker)
        .map(|(_, line)| line.clone())
        .collect()
}

/// The frames, with their router priorities, that the station queues around
/// an unplug: two valve presses (one with an end-to-end retry copy), an
/// actuator command, an ABORT, FLIGHT_STATE, a heartbeat and opaque frames.
fn mixed_queue() -> (Vec<(u8, Vec<u8>)>, Vec<(u8, Vec<u8>)>) {
    let valve_open = canonical("VALVE_COMMAND", 1_000, &[1]);
    let commands = vec![
        (200, valve_open.clone()),
        (200, canonical("VALVE_COMMAND", 2_000, &[2])),
        (200, valve_open),
        (200, canonical("ACTUATOR_COMMAND", 3_000, &[4])),
    ];
    let kept = vec![
        (16, frame(1)),
        (255, canonical("HEARTBEAT", 1_100, &[])),
        (0, canonical("ABORT", 4_000, b"operator")),
        (16, canonical("FLIGHT_STATE", 4_001, &[15])),
        (16, frame(2)),
    ];
    (commands, kept)
}

/// The order the worker writes `frames` in when nothing is dropped.
fn reference_order(frames: &[(u8, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut backlog = WireBacklog::new(true);
    for (priority, bytes) in frames {
        backlog.push(*priority, bytes.clone(), false);
    }
    std::iter::from_fn(|| backlog.pop().map(|(_, bytes)| bytes)).collect()
}

#[tokio::test]
async fn commands_queued_while_away_are_dropped_on_return_and_abort_is_delivered() {
    let name = "peer_fixture_drop_commands";
    let fx = Fixture::start(name, false, false).await;
    let (commands, kept) = mixed_queue();
    // Interleaved as they would arrive: commands among the other frames.
    let mut queued = Vec::new();
    let mut c = commands.clone().into_iter();
    for frame in kept.iter().cloned() {
        queued.push(frame);
        queued.extend(c.next());
    }
    queued.extend(c);
    for (priority, bytes) in queued {
        enqueue_at(&fx, priority, bytes);
    }
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fx.attempts.load(Ordering::Acquire), 0);
    assert!(
        reports(name).is_empty(),
        "reported while away, before the hold"
    );
    assert!(
        fx.activity.has_pending(),
        "the kept frames still hold owners"
    );

    fx.ready.store(1, Ordering::Release);
    let sent = fx.collect(kept.len(), Duration::from_millis(500)).unwrap();
    // Priority order of what remains is the order without the commands.
    assert_eq!(sent, reference_order(&kept));
    assert_eq!(
        sent.iter().filter(|bytes| is_abort_frame(bytes)).count(),
        1,
        "ABORT must still be delivered"
    );
    // No command follows later.
    assert!(fx.collect(1, Duration::from_millis(200)).is_err());
    assert_eq!(fx.attempts.load(Ordering::Acquire), kept.len());
    let deadline = Instant::now() + Duration::from_secs(2);
    while fx.activity.has_pending() {
        assert!(Instant::now() < deadline, "dropped owners not released");
        thread::sleep(Duration::from_millis(1));
    }
    let lines = reports(name);
    assert_eq!(
        lines,
        vec![format!(
            "{name} peer away: dropped 3 queued commands (ACTUATOR_COMMAND x1, \
             VALVE_COMMAND x2, 4 copies with retries), not sent on its return"
        )],
        "one report per drop event"
    );
    assert!(!lines[0].contains('\n'), "the report is a single line");
    assert_eq!(
        fx.state
            .notifications_snapshot()
            .iter()
            .filter(|n| n.message.starts_with(&lines[0]))
            .count(),
        1,
        "the operator is told once"
    );
    // A later command on the connected link goes out as before.
    let fresh = canonical("VALVE_COMMAND", 9_000, &[3]);
    enqueue_at(&fx, 200, fresh.clone());
    assert_eq!(
        fx.collect(1, Duration::from_millis(500)).unwrap(),
        vec![fresh]
    );
    assert_eq!(reports(name).len(), 1);
    fx.stop();
}

#[tokio::test]
async fn nothing_is_dropped_while_the_peer_is_connected() {
    let name = "peer_fixture_drop_connected";
    let fx = Fixture::start(name, false, false).await;
    fx.ready.store(1, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(2);
    // The worker may see the fixture's start (away) before the store.
    while changes(name).last() != Some(&true) {
        assert!(Instant::now() < deadline, "{:?}", changes(name));
        thread::sleep(Duration::from_millis(1));
    }
    let (commands, kept) = mixed_queue();
    let all: Vec<_> = commands.into_iter().chain(kept).collect();
    for (priority, bytes) in all.iter().cloned() {
        enqueue_at(&fx, priority, bytes);
    }
    let mut sent = fx.collect(all.len(), Duration::from_millis(500)).unwrap();
    let mut expected: Vec<_> = all.into_iter().map(|(_, bytes)| bytes).collect();
    sent.sort();
    expected.sort();
    assert_eq!(sent, expected, "every command written while connected");
    assert!(reports(name).is_empty());
    fx.stop();
}

#[test]
fn only_canonical_one_shot_commands_are_dropped() {
    for name in DROPPED_WHILE_AWAY {
        let len = match *name {
            "BOARD_RECOVERY_REQUEST" | "AB_FILL_DRIVE_SETTINGS" => 32,
            "DAQ_DAC_COMMAND" => 48,
            "DAQ_SD_RETRY" => 4,
            _ => 1,
        };
        let payload = vec![1u8; len];
        assert_eq!(
            queued_command_kind(&canonical(name, 1, &payload)),
            Some(*name),
            "{name}"
        );
    }
    for (name, payload) in [
        ("ABORT", b"operator".to_vec()),
        ("FLIGHT_STATE", vec![15]),
        ("HEARTBEAT", vec![]),
        ("AV_BAY_UNDERGLOW", vec![1]),
        ("FLIGHT_BUZZER", vec![1]),
        ("DAQ_KG1000_INPUT", vec![1]),
        ("UMBILICAL_STATUS", vec![0; 2]),
    ] {
        let bytes = canonical(name, 1, &payload);
        assert_eq!(queued_command_kind(&bytes), None, "{name} is kept");
    }
    // A command inside a side-transport frame is kept: removing a template
    // frame would desynchronize the peer's dictionary.
    let mut template = vec![9];
    template.extend(canonical("VALVE_COMMAND", 1, &[1]));
    let full = crate::side_frame_test_support::side_frame(1, &template);
    assert!(sedsnet::side_peek::is_side_transport_frame(&full));
    assert_eq!(queued_command_kind(&full), None);
    // A frame that fails its CRC is not identified, so it is kept.
    let mut corrupt = canonical("VALVE_COMMAND", 1, &[1]);
    *corrupt.last_mut().unwrap() ^= 0xff;
    assert_eq!(queued_command_kind(&corrupt), None);
    assert_eq!(queued_command_kind(&frame(7)), None);
}

#[test]
fn drop_line_names_counts_and_kinds_and_the_rest_keeps_its_order() {
    let state_free_line = |drops: &AwayDrops, returned| drops.line("umbilical_comms", returned);
    let mut backlog = WireBacklog::new(true);
    let activity = TransportTxActivity::default();
    let mut drops = AwayDrops::default();
    assert_eq!(state_free_line(&drops, true), None);
    // An ABORT's packed bytes differ between packings: keep this copy.
    let abort = canonical("ABORT", 6, b"auto");
    for (priority, bytes) in [
        (200u8, canonical("VALVE_COMMAND", 5, &[1])),
        (255, abort.clone()),
        (16, frame(3)),
    ] {
        activity
            .try_enqueue_owned(true, bytes, |owned| {
                backlog.push(priority, owned, false);
                Ok(())
            })
            .unwrap();
    }
    backlog.drop_queued_commands(None, Some(&activity), &mut drops);
    assert_eq!(
        state_free_line(&drops, false).unwrap(),
        "umbilical_comms peer away: dropped 1 queued command (VALVE_COMMAND x1), \
         not sent; the peer is still away"
    );
    // ABORT and the opaque frame stay, in their order; the owner of the
    // dropped command is released.
    assert_eq!(activity.pending.load(Ordering::Acquire), 2);
    let left: Vec<_> = std::iter::from_fn(|| backlog.pop().map(|(_, b)| b)).collect();
    assert_eq!(left, vec![abort, frame(3)]);
}
