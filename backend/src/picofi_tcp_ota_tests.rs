//! The update frames on the bridge link: bridge data always goes first,
//! update frames never take a bridge queue slot, and replies never block
//! the socket worker.
use super::*;

#[test]
fn bridge_data_goes_before_update_frames_and_old_sessions_are_skipped() {
    let (data_tx, data) = mpsc::sync_channel(8);
    let (update_tx, update) = mpsc::sync_channel(8);
    let queued = AtomicU64::new(7);
    update_tx.send((2, 7, vec![0xb6])).unwrap();
    data_tx.send((1, vec![0])).unwrap();
    data_tx.send((2, vec![1])).unwrap();
    data_tx.send((2, vec![2])).unwrap();
    let next = || ota_port::next_outgoing(&data, &update, &queued, 2).unwrap();
    assert_eq!(next(), Some(vec![1]));
    assert_eq!(next(), Some(vec![2]));
    assert_eq!(next(), Some(vec![0xb6]));
    assert_eq!(next(), None);
    queued.store(8, Ordering::Release);
    update_tx.send((1, 8, vec![0xb6])).unwrap();
    assert_eq!(next(), None, "an update frame of an old session is dropped");
    update_tx.send((2, 9, vec![0xb6])).unwrap();
    assert_eq!(next(), None, "a withdrawn update frame is dropped");
}

#[test]
fn a_waiting_update_frame_never_takes_a_bridge_slot() {
    let ready = Arc::new(AtomicU64::new(4));
    let (tx, outgoing) = mpsc::sync_channel(DEPTH);
    let (_incoming, rx) = mpsc::sync_channel(DEPTH);
    let (ota, worker) = OtaPort::new(ready.clone(), "test".into());
    let mut device = PicoFiTcp {
        shared: Arc::new(Shared {
            ready_generation: ready,
            generation: AtomicU64::new(4),
            tx,
            ota: ota.clone(),
        }),
        rx: Arc::new(Mutex::new(rx)),
        side: None,
        exhausted: false,
    };
    // An exchange queues its frame before it waits for the reply.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let waited = runtime.block_on(ota.exchange(&[4, 0], Duration::from_millis(5)));
    assert_eq!(waited, Err(ota_port::PortError::Withdrawn));
    // The next exchange queues its frame behind the withdrawn one.
    let ota_next = ota.clone();
    let next = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ota_next.exchange(&[4, 1], Duration::from_millis(300)))
    });
    for i in 0..DEPTH {
        device.send_data(&[i as u8]).unwrap();
    }
    assert!(
        device.send_data(&[0]).is_err(),
        "only the bridge queue bounds bridge data"
    );
    // The worker still takes every bridge frame before the update frame.
    for i in 0..DEPTH {
        let frame = ota_port::next_outgoing(&outgoing, &worker.requests, &worker.queued, 4)
            .unwrap()
            .unwrap();
        assert_eq!(frame, vec![0xb5, 0x4e, 1, 0, i as u8]);
    }
    // The withdrawn frame is skipped; the waiting exchange's frame goes out.
    let deadline = Instant::now() + Duration::from_millis(250);
    let frame = loop {
        match ota_port::next_outgoing(&outgoing, &worker.requests, &worker.queued, 4).unwrap() {
            Some(frame) => break frame,
            None => {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    assert_eq!(frame, vec![0xb6, 0x4f, 2, 0, 4, 1]);
    // Taken by the worker, so its timeout is a lost reply, not a withdrawal.
    assert_eq!(next.join().unwrap(), Err(ota_port::PortError::Timeout));
}

#[test]
fn a_request_that_timed_out_in_the_queue_is_never_sent() {
    let ready = Arc::new(AtomicU64::new(3));
    let (ota, worker) = OtaPort::new(ready, "test".into());
    let (_data_tx, data) = mpsc::sync_channel::<(u64, Vec<u8>)>(1);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The worker is busy (never polls): INSTALL times out still queued.
    let waited = runtime.block_on(ota.exchange(&[0x05, 9], Duration::from_millis(5)));
    assert_eq!(waited, Err(ota_port::PortError::Withdrawn));
    assert!(
        waited
            .unwrap_err()
            .to_string()
            .contains("withdrawn and not sent"),
        "the status says it was not sent"
    );
    // When the worker frees up, nothing goes out.
    assert_eq!(
        ota_port::next_outgoing(&data, &worker.requests, &worker.queued, 3).unwrap(),
        None
    );
}

#[test]
fn replies_with_nobody_waiting_are_dropped_without_blocking() {
    let ready = Arc::new(AtomicU64::new(1));
    let (port, worker) = OtaPort::new(ready, "test".into());
    let started = Instant::now();
    for _ in 0..50 {
        worker.deliver(Some(&port), 1, vec![0x84, 0]);
    }
    assert!(started.elapsed() < Duration::from_millis(100));
    assert_eq!(port.dropped_replies(), 46);
}

#[test]
fn mixed_and_fragmented_data_and_update_frames_split_by_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut b, _) = listener.accept().unwrap();
    b.set_nonblocking(true).unwrap();
    let mut d = Decoder::default();
    a.write_all(&[0xb6]).unwrap();
    a.write_all(&[0x4f, 2, 0, 0x84, 7, 0xb5, 0x4e, 1, 0, 9, 0xb6, 0x4f])
        .unwrap();
    a.write_all(&[1, 0, 0x81]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut frames = vec![];
    while frames.len() < 3 && Instant::now() < deadline {
        if let Some(frame) = d.read(&mut b).unwrap() {
            frames.push(frame);
        }
    }
    assert_eq!(
        frames,
        vec![
            (Stream::Update, vec![0x84, 7]),
            (Stream::Data, vec![9]),
            (Stream::Update, vec![0x81]),
        ]
    );
}

#[test]
fn update_replies_reach_the_port_while_bridge_frames_reach_the_router() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let cfg = crate::comms_config::PicoFiTcpConfig {
        discovery: false,
        discovery_port: discovery_wire::PORT,
        discovery_interface: None,
        mode: TcpMode::Client,
        address: address.to_string(),
        allowed_peer: None,
    };
    let mut device = PicoFiTcp::open(&cfg).unwrap();
    let port = device.ota_port();
    let (mut peer, _) = listener.accept().unwrap();
    handshake(&mut peer, false).unwrap();
    peer.set_nonblocking(false).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let pico = std::thread::spawn(move || {
        let mut request = [0_u8; 6];
        peer.read_exact(&mut request).unwrap();
        assert_eq!(request, [0xb6, 0x4f, 2, 0, 0x04, 0x33]);
        // A stale reply, bridge data, then the real reply.
        peer.write_all(&[0xb6, 0x4f, 2, 0, 0x84, 0x32]).unwrap();
        peer.write_all(&[0xb5, 0x4e, 2, 0, 1, 2]).unwrap();
        peer.write_all(&[0xb6, 0x4f, 3, 0, 0x84, 0x33, 0]).unwrap();
        peer
    });
    assert!(runtime.block_on(port.wait_connected(Duration::from_secs(2))));
    let reply = runtime
        .block_on(port.exchange(&[0x04, 0x33], Duration::from_secs(2)))
        .unwrap();
    assert_eq!(reply, vec![0x84, 0x33, 0]);
    let mut frames = vec![];
    let deadline = Instant::now() + Duration::from_secs(2);
    while frames.is_empty() {
        assert!(Instant::now() < deadline);
        device
            .recv_serialized_packets(&mut |f| frames.push(f))
            .unwrap();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(frames, vec![vec![1, 2]]);
    drop(pico.join().unwrap());
}

#[test]
fn a_failed_exchange_says_whether_the_request_may_have_gone_out() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (_data_tx, data) = mpsc::sync_channel::<(u64, Vec<u8>)>(1);
    let failed = |error, may_have_gone_out| ota_port::Failed {
        error,
        may_have_gone_out,
    };
    // No session: nothing queued.
    let (ota, _worker) = OtaPort::new(Arc::new(AtomicU64::new(0)), "test".into());
    let got = runtime.block_on(ota.exchange_tracked(&[0x05, 1], Duration::from_millis(50)));
    assert_eq!(got, Err(failed(ota_port::PortError::NotConnected, false)));

    // The session changes before the worker took the frame: withdrawn, never written.
    let ready = Arc::new(AtomicU64::new(5));
    let (ota, worker) = OtaPort::new(ready.clone(), "test".into());
    let bump = ready.clone();
    let reconnect = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        bump.store(6, Ordering::Release);
    });
    let got = runtime.block_on(ota.exchange_tracked(&[0x05, 2], Duration::from_secs(2)));
    reconnect.join().unwrap();
    assert_eq!(got, Err(failed(ota_port::PortError::Reconnected, false)));
    assert_eq!(
        ota_port::next_outgoing(&data, &worker.requests, &worker.queued, 5).unwrap(),
        None,
        "the withdrawn frame is skipped"
    );

    // The worker wrote it, then the session changed: it may have gone out.
    let ready = Arc::new(AtomicU64::new(5));
    let (ota, worker) = OtaPort::new(ready.clone(), "test".into());
    let bump = ready.clone();
    let writer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(frame) =
                ota_port::next_outgoing(&data, &worker.requests, &worker.queued, 5).unwrap()
            {
                assert_eq!(frame, vec![0xb6, 0x4f, 2, 0, 0x05, 3]);
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        bump.store(6, Ordering::Release);
    });
    let got = runtime.block_on(ota.exchange_tracked(&[0x05, 3], Duration::from_secs(2)));
    writer.join().unwrap();
    assert_eq!(got, Err(failed(ota_port::PortError::Reconnected, true)));
}
