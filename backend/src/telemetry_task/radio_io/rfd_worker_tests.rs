use super::*;
use std::error::Error;

/// A primary whose receipt lane never empties (the faithful sim: about
/// 6.5 owner ACKs/s plus 7.6 forwarded requests/s on the radio) never
/// passed background admission, so its station-mode reply and settings
/// framing offer never reached the air and the RRLS command proxy stayed
/// unavailable (409). A bounded owed turn lets one settings frame through
/// about once a second without preempting control.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn primary_mode_reply_gets_a_bounded_turn_under_a_continuous_receipt_stream() {
    use std::io::Read;
    crate::telemetry_schema::initialize().unwrap();
    let shared = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Primary,
        42,
    )));
    let mut reply = b"OM\x02\x01".to_vec();
    reply.extend(42u32.to_le_bytes());
    reply.extend(123u128.to_le_bytes());
    reply.push(0);
    {
        let mut mesh = shared.lock().unwrap();
        let now = mesh.now();
        assert!(mesh.queue_operating_mode_reply(&reply, now));
    }
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    serialport::SerialPort::set_timeout(&mut peer, Duration::from_millis(10)).unwrap();
    let mut uart = crate::comms::UartComms::test_mesh_pty(port, shared.clone());
    uart.set_side_id(0);
    let tx = uart.try_clone_tx().unwrap().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let (sender, receiver) = mpsc::unbounded_channel();
    let budget = Arc::new(TxQueueBudget::new(1 << 20));
    let workers = spawn_comms_worker_threads(
        Arc::new(Router::new(Default::default())),
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(Box::new(uart))),
            tx_comms: Some(Arc::new(Mutex::new(tx))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    // Receipts arrive faster than 115200 baud drains them, for 3 s, and a
    // station heartbeat (compact, LIVENESS priority) is queued every 200 ms.
    let feeder_budget = budget.clone();
    let heartbeat = b"\x60owed-turn-heartbeat-marker".to_vec();
    let feeder_heartbeat = heartbeat.clone();
    let feeder = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        let mut n = 0u64;
        let mut last_heartbeat = start;
        let _ = feeder_budget.try_send(&sender, LIVENESS_PRIORITY, &feeder_heartbeat);
        while start.elapsed() < Duration::from_secs(3) {
            if last_heartbeat.elapsed() >= Duration::from_millis(200) {
                last_heartbeat = std::time::Instant::now();
                let _ = feeder_budget.try_send(&sender, LIVENESS_PRIORITY, &feeder_heartbeat);
            }
            for _ in 0..8 {
                n += 1;
                let ack = serialize::pack_packet(
                    &Packet::new(
                        sedsnet::config::DataType::ReliableAck,
                        &[sedsnet::config::DataEndpoint::TelemetryError],
                        "GS",
                        n,
                        Arc::from(n.to_le_bytes()),
                    )
                    .unwrap(),
                )
                .to_vec();
                let _ = feeder_budget.try_send(&sender, 255, &ack);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(sender);
    });
    let needle = reply.clone();
    let marker = heartbeat.clone();
    let (seen, heartbeats, _peer) = tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut seen = None;
        let mut heartbeats = Vec::new();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(n) = peer.read(&mut chunk) {
                let before = bytes.len().saturating_sub(marker.len());
                bytes.extend_from_slice(&chunk[..n]);
                let fresh = bytes[before..]
                    .windows(marker.len())
                    .filter(|w| *w == marker)
                    .count();
                heartbeats.extend(std::iter::repeat_n(start.elapsed(), fresh));
                if seen.is_none() && bytes.windows(needle.len()).any(|w| w == needle) {
                    seen = Some(start.elapsed());
                }
            }
        }
        (seen, heartbeats, peer)
    })
    .await
    .unwrap();
    feeder.join().unwrap();
    state.request_shutdown();
    for worker in workers {
        worker.join().unwrap();
    }
    let at = seen.expect("the mode reply never reached the air under a continuous receipt stream");
    assert!(at <= Duration::from_millis(2_000), "mode reply took {at:?}");
    // The heartbeat's own 1 Hz overtake still holds alongside the owed turn
    // (FC GND_TIMEOUT 3 s): no gap over 1.5 s, first one within 1.5 s.
    let gap = longest_gap(&heartbeats, Duration::from_millis(2_900));
    assert!(
        gap <= Duration::from_millis(1_500),
        "heartbeat gap {gap:?}: {heartbeats:?}"
    );
}

/// The longest silence up to `end` between increasing arrival times (from
/// zero). The read loop runs past `end`, so arrivals may be later than it.
fn longest_gap(arrivals: &[Duration], end: Duration) -> Duration {
    let mut previous = Duration::ZERO;
    arrivals
        .iter()
        .chain(std::iter::once(&end))
        .map(|at| at.saturating_sub(std::mem::replace(&mut previous, *at)))
        .max()
        .unwrap()
}

#[test]
fn the_longest_gap_counts_an_arrival_after_the_end() {
    let ms = Duration::from_millis;
    assert_eq!(longest_gap(&[], ms(2_900)), ms(2_900));
    assert_eq!(longest_gap(&[ms(100), ms(1_200)], ms(2_900)), ms(1_700));
    assert_eq!(
        longest_gap(&[ms(1_000), ms(2_000), ms(2_950)], ms(2_900)),
        ms(1_000)
    );
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn primary_actual_uart_worker_mode_reply_progresses_under_sdt_and_defers_to_command() {
    use serialport::SerialPort;
    use std::io::Read;
    crate::telemetry_schema::initialize().unwrap();
    let command = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
            "GS",
            1,
            Arc::from([1u8]),
        )
        .unwrap(),
    )
    .to_vec();
    let bulk = include_bytes!("../../test-fixtures/mode-background-captured-sdt.bin").to_vec();
    let shared = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Primary,
        42,
    )));
    let mut reply = b"OM\x02\x01".to_vec();
    reply.extend(42u32.to_le_bytes());
    reply.extend(123u128.to_le_bytes());
    reply.push(0);
    assert!(shared.lock().unwrap().queue_operating_mode_reply(&reply, 0));
    let wrapped = {
        let mut mesh = shared.lock().unwrap();
        let owner = mesh.begin_mode_reply_transmission(0).unwrap();
        let bytes = owner.frame().bytes.clone();
        mesh.finish_transmission(owner, false);
        bytes
    };
    let mut expected_wire = vec![0xA6, 0x5B];
    expected_wire.extend((wrapped.len() as u16).to_le_bytes());
    expected_wire.extend(wrapped);

    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(10)).unwrap();
    let mut uart = crate::comms::UartComms::test_mesh_pty(port, shared.clone());
    uart.set_side_id(0);
    let tx = uart.try_clone_tx().unwrap().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let (sender, receiver) = mpsc::unbounded_channel();
    let budget = Arc::new(TxQueueBudget::new(32768));
    budget.try_send(&sender, 255, &command).unwrap();
    for _ in 0..64 {
        budget.try_send(&sender, 0, &bulk).unwrap();
    }
    let workers = spawn_comms_worker_threads(
        Arc::new(Router::new(Default::default())),
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(Box::new(uart))),
            tx_comms: Some(Arc::new(Mutex::new(tx))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let expected_frame = expected_wire.clone();
    let (captured, _peer_guard) = tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 2048];
        while start.elapsed() < Duration::from_secs(2) {
            if let Ok(n) = peer.read(&mut chunk) {
                bytes.extend_from_slice(&chunk[..n]);
                if bytes
                    .windows(expected_frame.len())
                    .any(|w| w == expected_frame)
                {
                    break;
                }
            }
        }
        (bytes, peer)
    })
    .await
    .unwrap();
    let pending = budget.pending.load(Ordering::Acquire);
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    let mode = captured
        .windows(reply.len())
        .position(|w| w == reply)
        .expect("mode reply starved behind sustained SDK SDT backlog");
    let control = captured
        .windows(command.len())
        .position(|w| w == command)
        .expect("canonical command missing");
    let frame_start = captured
        .windows(expected_wire.len())
        .position(|w| w == expected_wire)
        .expect("exact production Mesh envelope and CRC inside raw UART frame");
    assert_eq!(mode, frame_start + 5);
    assert_eq!(&captured[frame_start..frame_start + 2], &[0xA6, 0x5B]);
    let framed_length = 4 + usize::from(u16::from_le_bytes(
        captured[frame_start + 2..frame_start + 4]
            .try_into()
            .unwrap(),
    ));
    assert_eq!(
        framed_length,
        reply.len() + 9,
        "charged wire includes raw4+Mesh5 overhead"
    );
    assert_eq!(framed_length, 34);
    assert!(
        captured.len() >= frame_start + framed_length,
        "full owned frame including MeshCRC accepted"
    );
    println!(
        "MODE_BACKGROUND_ACTUAL_UART wire_bytes={framed_length} payload_bytes={} sdk_pending_bytes={pending}",
        reply.len()
    );
    assert!(
        control < mode,
        "eligible SDK critical command precedes background mode"
    );
    assert!(
        pending > 0,
        "mode progresses while ordinary SDK work remains pending"
    );
}
struct CaptureDevice {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
    done: std::sync::mpsc::Sender<()>,
    fail_first: Arc<std::sync::atomic::AtomicBool>,
}
impl CommsDevice for CaptureDevice {
    fn take_radio_window_update(&mut self) -> Option<crate::comms::RadioWindowUpdate> {
        panic!("the RFD worker must not consult legacy LoRa turn grants");
    }
    fn send_radio_scheduler_status(
        &mut self,
        _: u8,
        _: bool,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        panic!("the RFD worker must not emit legacy LoRa scheduler handshakes");
    }
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if self.fail_first.swap(false, Ordering::SeqCst) {
            return Err(std::io::Error::from(std::io::ErrorKind::WouldBlock).into());
        }
        let mut sent = self.sent.lock().unwrap();
        sent.push(bytes.to_vec());
        if sent.len() == 32 {
            let _ = self.done.send(());
        }
        Ok(())
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}

async fn run_rfd_worker(fail: bool) {
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(Default::default()));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (done, complete) = std::sync::mpsc::channel();
    let fail_first = Arc::new(std::sync::atomic::AtomicBool::new(fail));
    let device = || {
        Box::new(CaptureDevice {
            sent: sent.clone(),
            done: done.clone(),
            fail_first: fail_first.clone(),
        }) as Box<dyn CommsDevice>
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    crate::telemetry_schema::initialize().unwrap();
    let mut expected = Vec::new();
    for marker in 0..32u8 {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
            "GS",
            u64::from(marker),
            Arc::from([marker]),
        )
        .unwrap();
        let bytes = serialize::pack_packet(&packet).to_vec();
        sender.send((16, bytes.clone())).unwrap();
        expected.push(bytes);
    }
    let workers = spawn_comms_worker_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: None,
            comms: Arc::new(Mutex::new(device())),
            tx_comms: Some(Arc::new(Mutex::new(device()))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    // A frozen simulator clock cannot satisfy an artificial air deadline.
    // A real UART would supply its own DMA/driver readiness instead.
    let received =
        tokio::task::spawn_blocking(move || complete.recv_timeout(Duration::from_secs(2)))
            .await
            .unwrap();
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    received.expect("RFD TX worker did not drain after device capacity became ready");
    let captured = sent.lock().unwrap();
    assert_eq!(*captured, expected);
}
#[tokio::test]
async fn rfd_worker_respects_device_capacity_without_lora_turn_windows() {
    run_rfd_worker(false).await;
}
#[tokio::test]
async fn rfd_worker_preserves_order_after_transient_write_failure() {
    run_rfd_worker(true).await;
}

struct MeshPriorityDevice {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
    credit: Arc<AtomicUsize>,
    pending_health: Arc<std::sync::atomic::AtomicBool>,
}
impl CommsDevice for MeshPriorityDevice {
    fn service_transmit(&mut self) -> sedsnet::TelemetryResult<()> {
        if self.credit.load(Ordering::Acquire) > 0
            && self.pending_health.swap(false, Ordering::AcqRel)
        {
            self.credit.fetch_sub(1, Ordering::AcqRel);
            self.sent.lock().unwrap().push(b"HEALTH".to_vec());
        }
        Ok(())
    }
    fn transmit_ready(&self) -> bool {
        self.credit.load(Ordering::Acquire) > 0
    }
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        assert!(self.credit.fetch_sub(1, Ordering::AcqRel) > 0);
        self.sent.lock().unwrap().push(bytes.to_vec());
        Ok(())
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}
#[tokio::test]
async fn queued_mesh_health_gets_capacity_before_sdk_and_keeps_its_reservation() {
    let state = crate::state::tests::test_app_state().await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let credit = Arc::new(AtomicUsize::new(1));
    let pending_health = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let device = || {
        Box::new(MeshPriorityDevice {
            sent: sent.clone(),
            credit: credit.clone(),
            pending_health: pending_health.clone(),
        }) as Box<dyn CommsDevice>
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let frame = vec![0xa1, 0xb2];
    let budget = Arc::new(TxQueueBudget::new(4096));
    budget.try_send(&sender, 16, &frame).unwrap();
    let workers = spawn_comms_worker_threads(
        Arc::new(Router::new(Default::default())),
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(device())),
            tx_comms: Some(Arc::new(Mutex::new(device()))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let result = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while sent.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .map_err(|_| "worker stalled")?;
        if sent.lock().unwrap()[0] != b"HEALTH" {
            return Err("SDK bulk took capacity before queued mesh health");
        }
        if budget.pending.load(Ordering::Acquire) != frame.len() {
            return Err("SDK reservation released before UART offload");
        }
        credit.store(1, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), async {
            while sent.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .map_err(|_| "SDK data never resumed")?;
        Ok(())
    }
    .await;
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    result.unwrap();
    assert_eq!(*sent.lock().unwrap(), vec![b"HEALTH".to_vec(), frame]);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}

struct ReadinessDevice {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
    credit: Arc<AtomicUsize>,
}
#[tokio::test]
async fn critical_head_is_inspected_before_ordinary_capacity_refusal() {
    struct LoanDevice {
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        unused: Arc<std::sync::atomic::AtomicBool>,
    }
    impl CommsDevice for LoanDevice {
        fn transmit_ready(&self) -> bool {
            false
        }
        fn transmit_ready_for(&self, priority: u8, payload: &[u8]) -> bool {
            self.unused.load(Ordering::Acquire)
                && crate::comms::closes_radio_packet_batch(priority, payload)
        }
        fn recv_packet(
            &mut self,
            _: &Router,
            _: &mut dyn FnMut(&Packet),
        ) -> sedsnet::TelemetryResult<()> {
            Ok(())
        }
        fn set_side_id(&mut self, _: RouterSideId) {}
        fn send_data(&mut self, _: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
            panic!("trusted priority lost")
        }
        fn send_data_with_priority(
            &mut self,
            bytes: &[u8],
            priority: u8,
        ) -> Result<(), Box<dyn Error + Send + Sync>> {
            assert!(crate::comms::closes_radio_packet_batch(priority, bytes));
            assert!(self.unused.swap(false, Ordering::AcqRel));
            self.sent.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }
    }
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        1,
        Arc::from([1]),
    )
    .unwrap();
    let command = serialize::pack_packet(&packet).to_vec();
    let bulk = b"\x61 opaque schema retains FIFO ownership".to_vec();
    let state = crate::state::tests::test_app_state().await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let unused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let budget = Arc::new(TxQueueBudget::new(4096));
    let (sender, receiver) = mpsc::unbounded_channel();
    let heartbeat = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        1,
        Arc::from([]),
    )
    .unwrap();
    let heartbeat = serialize::pack_packet(&heartbeat).to_vec();
    budget.try_send(&sender, 253, &heartbeat).unwrap();
    budget.try_send(&sender, 0, &bulk).unwrap();
    budget.try_send(&sender, 200, &command).unwrap();
    let device = || {
        Box::new(LoanDevice {
            sent: sent.clone(),
            unused: unused.clone(),
        }) as Box<dyn CommsDevice>
    };
    let workers = spawn_comms_worker_threads(
        Arc::new(Router::new(Default::default())),
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(device())),
            tx_comms: Some(Arc::new(Mutex::new(device()))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), async {
        while sent.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    result.expect("ordinary readiness hid the eligible critical head");
    assert_eq!(*sent.lock().unwrap(), vec![command]);
    assert_eq!(
        budget.pending.load(Ordering::Acquire),
        bulk.len() + heartbeat.len(),
        "refused bulk keeps its exact reservation"
    );
}
impl CommsDevice for ReadinessDevice {
    fn transmit_ready(&self) -> bool {
        self.credit.load(Ordering::Acquire) > 0
    }
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        assert!(self.credit.fetch_sub(1, Ordering::AcqRel) > 0);
        self.sent.lock().unwrap().push(bytes.to_vec());
        Ok(())
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}

#[tokio::test]
async fn uart_backpressure_retains_budget_and_selects_new_controls_before_bulk() {
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(Default::default()));
    crate::telemetry_schema::initialize().unwrap();
    let frames = (0..3u8)
        .map(|marker| {
            let packet = Packet::new(
                crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
                &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
                "GS",
                u64::from(marker),
                Arc::from([marker]),
            )
            .unwrap();
            serialize::pack_packet(&packet).to_vec()
        })
        .collect::<Vec<_>>();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let credit = Arc::new(AtomicUsize::new(1));
    let device = || {
        Box::new(ReadinessDevice {
            sent: sent.clone(),
            credit: credit.clone(),
        }) as Box<dyn CommsDevice>
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let budget = Arc::new(TxQueueBudget::new(4096));
    budget.try_send(&sender, 16, &frames[0]).unwrap();
    budget.try_send(&sender, 16, &frames[1]).unwrap();
    let workers = spawn_comms_worker_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(device())),
            tx_comms: Some(Arc::new(Mutex::new(device()))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let observations = async {
        for count in 1..=3 {
            tokio::time::timeout(Duration::from_secs(2), async {
                while sent.lock().unwrap().len() < count
                    || (count == 1 && budget.pending.load(Ordering::Acquire) != frames[1].len())
                {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .map_err(|_| "UART worker failed to advance or retain transport ownership")?;
            if count == 1 {
                if budget.pending.load(Ordering::Acquire) != frames[1].len() {
                    return Err("transport budget was released before the write");
                }
                budget.try_send(&sender, 255, &frames[2]).unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                if sent.lock().unwrap().len() != 1 {
                    return Err("worker wrote while UART readiness was false");
                }
            }
            if count < 3 {
                credit.store(1, Ordering::Release);
            }
        }
        Ok(())
    }
    .await;
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    observations.unwrap();
    assert_eq!(
        *sent.lock().unwrap(),
        vec![frames[0].clone(), frames[2].clone(), frames[1].clone()]
    );
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
}

/// Answers one frame (`refuse`) as the v2 writer answers a write no window
/// carries (SizeRefused) and records everything else.
struct SizeRefusingDevice {
    sent: Arc<Mutex<Vec<Vec<u8>>>>,
    refused: Arc<AtomicUsize>,
    refuse: Vec<u8>,
}
impl CommsDevice for SizeRefusingDevice {
    fn recv_packet(
        &mut self,
        _: &Router,
        _: &mut dyn FnMut(&Packet),
    ) -> sedsnet::TelemetryResult<()> {
        Ok(())
    }
    fn send_data(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if bytes == self.refuse {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return Err(Box::new(crate::comms::slot_grid::SizeRefused {
                bytes: bytes.len() as u64,
                largest: 297,
            }));
        }
        self.sent.lock().unwrap().push(bytes.to_vec());
        Ok(())
    }
    fn set_side_id(&mut self, _: RouterSideId) {}
}

/// Reviewer M2 (row A4): a write the radio refuses for size is dropped once,
/// its owner released, and the queue moves on. Before, it was held as a
/// retry and offered again for ever, starving what queued behind it
/// (station heartbeats past the FC's 3 s timeout) and counting every time.
#[tokio::test]
async fn a_size_refused_write_is_dropped_once_and_the_queue_moves_on() {
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(Default::default()));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let refused = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::unbounded_channel();
    let budget = Arc::new(TxQueueBudget::new(1 << 20));
    crate::telemetry_schema::initialize().unwrap();
    let frame = |marker: u8| {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
            "GS",
            u64::from(marker),
            Arc::from([marker]),
        )
        .unwrap();
        serialize::pack_packet(&packet).to_vec()
    };
    let big = frame(0);
    let device = || {
        Box::new(SizeRefusingDevice {
            sent: sent.clone(),
            refused: refused.clone(),
            refuse: big.clone(),
        }) as Box<dyn CommsDevice>
    };
    assert!(budget.try_send(&sender, 16, &big).is_ok());
    let mut expected = Vec::new();
    for marker in 1..=8u8 {
        let bytes = frame(marker);
        assert!(budget.try_send(&sender, 16, &bytes).is_ok());
        expected.push(bytes);
    }
    let workers = spawn_comms_worker_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(device())),
            tx_comms: Some(Arc::new(Mutex::new(device()))),
            side_id: 0,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let watch = sent.clone();
    let delivered = tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if watch.lock().unwrap().len() >= 8 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    })
    .await
    .unwrap();
    // A little longer: the refused write must not come back.
    tokio::time::sleep(Duration::from_millis(200)).await;
    state.request_shutdown();
    drop(sender);
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(
        delivered,
        "the frames behind the refused write were not sent"
    );
    assert_eq!(*sent.lock().unwrap(), expected);
    assert_eq!(
        refused.load(Ordering::SeqCst),
        1,
        "the refused write was offered once"
    );
    assert_eq!(
        budget.pending.load(Ordering::SeqCst),
        0,
        "every owner released"
    );
}

/// The station HEARTBEAT timestamps in what the radio writer put on the
/// wire: v1 frames, each an RR envelope around a SEDSnet frame or a compact
/// bundle of them.
#[cfg(target_os = "linux")]
fn heartbeats_on_wire(mut wire: &[u8]) -> Vec<u64> {
    let heartbeat = crate::telemetry_schema::data_type("HEARTBEAT");
    let mut out = Vec::new();
    while wire.len() >= 4 {
        let len = u16::from_le_bytes([wire[2], wire[3]]) as usize;
        if !matches!((wire[0], wire[1]), (0xA5, 0x5A) | (0xA6, 0x5B)) || wire.len() < 4 + len {
            wire = &wire[1..];
            continue;
        }
        let body = &wire[4..4 + len];
        wire = &wire[4 + len..];
        let inner = crate::rrls::decode(body).map_or(body, |(_, inner)| inner);
        let frames = if sedsnet::wire_bundle::is_bundle(inner) {
            sedsnet::wire_bundle::unpack_bundle_frames(inner).unwrap_or_default()
        } else {
            vec![inner.to_vec()]
        };
        for frame in frames {
            if let Ok(packet) = serialize::unpack_packet(&frame)
                && packet.data_type() == heartbeat
            {
                out.push(packet.timestamp());
            }
        }
    }
    out
}

/// Answer 7 (commit "send every station HEARTBEAT"), on the real radio
/// writer: a station HEARTBEAT every 500 ms that shares its write with other
/// station traffic on a compact-bundle link reaches the wire every time.
/// Before, the writer dropped it while the last one was under 1 s old.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn every_station_heartbeat_reaches_the_radio_wire() {
    use std::io::Read;
    crate::telemetry_schema::initialize().unwrap();
    let shared = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Primary,
        42,
    )));
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    serialport::SerialPort::set_timeout(&mut peer, Duration::from_millis(10)).unwrap();
    let mut uart = crate::comms::UartComms::test_mesh_pty(port, shared.clone());
    uart.set_side_id(0);
    let tx = uart.try_clone_tx().unwrap().unwrap();
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(Default::default()));
    let side = router.add_side_packed("rocket_comms", |_| Ok(()));
    router.set_side_compact_bundle(side, true).unwrap();
    let (sender, receiver) = mpsc::unbounded_channel();
    let budget = Arc::new(TxQueueBudget::new(1 << 20));
    let workers = spawn_comms_worker_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            name: "rocket_comms",
            tx_budget: Some(budget.clone()),
            comms: Arc::new(Mutex::new(Box::new(uart))),
            tx_comms: Some(Arc::new(Mutex::new(tx))),
            side_id: side,
            tx_rx: receiver,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: false,
        },
    )
    .unwrap();
    let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                ts,
                Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    // Six heartbeats 500 ms apart, each queued with other station traffic
    // right behind it, so they share a write.
    const HEARTBEATS: u64 = 6;
    let feeder_budget = budget.clone();
    let feeder = std::thread::spawn(move || {
        for i in 0..HEARTBEATS {
            let heartbeat = pack("HEARTBEAT", "HEART_BEAT", 1_000 + i, &[]);
            let gps = pack("GPS_DATA", "FLIGHT_CONTROLLER", 50_000 + i, &[i as u8; 12]);
            let _ = feeder_budget.try_send(&sender, LIVENESS_PRIORITY, &heartbeat);
            let _ = feeder_budget.try_send(&sender, LIVENESS_PRIORITY, &gps);
            std::thread::sleep(Duration::from_millis(500));
        }
        drop(sender);
    });
    let wire = tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 4096];
        while start.elapsed() < Duration::from_millis(500 * HEARTBEATS + 500) {
            if let Ok(n) = peer.read(&mut chunk) {
                bytes.extend_from_slice(&chunk[..n]);
            }
        }
        bytes
    })
    .await
    .unwrap();
    feeder.join().unwrap();
    state.request_shutdown();
    for worker in workers {
        worker.join().unwrap();
    }
    let mut seen = heartbeats_on_wire(&wire);
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen,
        (0..HEARTBEATS).map(|i| 1_000 + i).collect::<Vec<_>>(),
        "every station HEARTBEAT reaches the radio"
    );
}
