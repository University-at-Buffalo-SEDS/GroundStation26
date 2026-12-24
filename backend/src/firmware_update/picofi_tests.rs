//! Pico-Fi updates end to end against a fake Pico on both link modes: the
//! station's hosted server (client-role Pico) and the station as client of a
//! Pico server. Real `PicoFiTcp` links over loopback TCP.
use super::picofi::*;
use super::picofi_fake::{FakePico, Side, bundle};
use super::tests::{TRANSFER_TESTS, open_gate};
use super::*;
use crate::comms::{CommsDevice, PicoFiTcp};
use crate::comms_config::{PicoFiTcpConfig, TcpMode};
use std::net::TcpListener;
use std::time::Instant;

struct Link {
    device: PicoFiTcp,
    fake: FakePico,
}

fn config(mode: TcpMode, address: String) -> PicoFiTcpConfig {
    PicoFiTcpConfig {
        discovery: false,
        discovery_port: 49361,
        discovery_interface: None,
        mode,
        address,
        allowed_peer: None,
    }
}

/// The station's hosted server and a client-role fake Pico.
fn station_server(base: Instant) -> Link {
    for _ in 0..16 {
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        if let Ok(device) = PicoFiTcp::open(&config(TcpMode::Server, address.to_string())) {
            let fake = FakePico::start(Side::StationServer(address), base);
            return Link { device, fake };
        }
    }
    panic!("no port for the station server");
}

/// A server-role fake Pico and the station as its client.
fn station_client(base: Instant) -> Link {
    let fake = FakePico::start(Side::PicoServer, base);
    let address = fake.address.unwrap().to_string();
    let device = PicoFiTcp::open(&config(TcpMode::Client, address)).unwrap();
    Link { device, fake }
}

fn both(base: Instant) -> [(&'static str, Link); 2] {
    [
        ("station server", station_server(base)),
        ("station client", station_client(base)),
    ]
}

async fn connected(link: &Link) -> Arc<crate::comms::PicoFiOtaPort> {
    let port = link.device.ota_port();
    assert!(port.wait_connected(Duration::from_secs(5)).await);
    port
}

async fn finish(id: u64) -> FirmwareUpdateStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = MANAGER.get(id).unwrap();
        if !status.phase.is_active() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "job {id} did not end: {status:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn gate_closing_after_chunks(
    state: Arc<Mutex<super::picofi_fake::FakeState>>,
    n: usize,
) -> OtaGate {
    Arc::new(move || {
        (state.lock().unwrap().chunks_seen >= n).then(|| "a GSE sequence is running".to_string())
    })
}

#[test]
fn bundle_and_reply_parsing() {
    let file = bundle(3000, "0.2.0+t1");
    let parsed = parse_bundle(&file).unwrap();
    assert_eq!(parsed.version, "0.2.0+t1");
    assert_eq!(parsed.role, "gateway-ethernet");
    assert_eq!(parsed.image.len(), 3000);
    assert!(
        parse_bundle(&file[..file.len() - 1])
            .unwrap_err()
            .contains("header says")
    );
    let mut bad = file.clone();
    bad[0] = b'X';
    assert!(parse_bundle(&bad).is_err());
    assert!(parse_bundle(&bundle(MAX_IMAGE + 1, "x")).is_err());
    assert!(validate_filename("pico-fi-gateway-ethernet.pfw").is_ok());
    assert!(validate_filename("ValveBoard26.seds").is_err());
    assert!(is_target("picofi") && is_target("Pico-Fi") && is_target("PICOFI"));
    assert!(!is_target("VB"));

    let s = super::picofi_fake::FakeState {
        header: Some(file[..HEADER_LEN].to_vec()),
        total: 3000,
        image: vec![0; 1024],
        phase: 1,
        trial: true,
        ..Default::default()
    };
    let raw = super::picofi_fake::reply(OP_CHUNK, 9, 0, &s, "ok");
    let reply = parse_reply(&raw).unwrap();
    assert_eq!(
        (reply.code, reply.phase, reply.received, reply.total),
        (0, 1, 1024, 3000)
    );
    assert_eq!(reply.status.request, "chunk");
    assert_eq!(reply.status.phase, "receiving");
    assert_eq!(reply.status.version, "0.2.0+t1");
    assert!(reply.status.on_trial && !reply.status.reverted);
    assert!(parse_reply(&raw[..raw.len() - 1]).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_stages_with_bridge_traffic_interleaved_on_both_links() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    for (name, mut link) in both(base) {
        let port = connected(&link).await;
        let file = bundle(20 * 1024 + 300, "0.2.0+both");
        let status = start_upload(port.clone(), "pico.pfw", file.clone(), open_gate())
            .await
            .unwrap();
        // Bridge traffic both ways while the transfer runs: the station
        // sends 200 frames (stamped with their send time) and drains what
        // the Pico sends between replies.
        let mut writer = link.device.try_clone_tx().unwrap().unwrap();
        let mut sent = 0_u32;
        let mut uplink = Vec::new();
        while MANAGER.get(status.id).unwrap().phase.is_active() || sent < 200 {
            if sent < 200 {
                let mut payload = base.elapsed().as_micros().to_le_bytes().to_vec();
                payload.extend_from_slice(&sent.to_le_bytes());
                if writer.send_data(&payload).is_ok() {
                    sent += 1;
                }
            }
            link.device
                .recv_serialized_packets(&mut |frame| uplink.push(frame))
                .unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let done = finish(status.id).await;
        assert_eq!(done.phase, FirmwareUpdatePhase::Staged, "{name}: {done:?}");
        assert_eq!(done.bytes_sent, file.len() - HEADER_LEN);
        assert_eq!(done.picofi.as_ref().unwrap().phase, "staged");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            link.device
                .recv_serialized_packets(&mut |frame| uplink.push(frame))
                .unwrap();
            let complete = {
                let s = link.fake.state.lock().unwrap();
                s.data.len() == 200 && uplink.len() == s.uplink_sent
            };
            if complete {
                break;
            }
            assert!(Instant::now() < deadline, "{name}: bridge frames missing");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let s = link.fake.state.lock().unwrap();
        assert_eq!(s.image, file[HEADER_LEN..], "{name}");
        assert_eq!(s.phase, 2);
        assert!(!s.installed, "{name}: an upload never installs");
        // Every bridge frame arrived, in order, and none waited behind the
        // update frames for long.
        for (i, (payload, _)) in s.data.iter().enumerate() {
            assert_eq!(payload[16..20], (i as u32).to_le_bytes(), "{name}");
        }
        let worst = s.data.iter().map(|(_, d)| *d).max().unwrap();
        assert!(worst < 500_000, "{name}: a bridge frame waited {worst} µs");
        for (i, frame) in uplink.iter().enumerate() {
            assert_eq!(frame, &vec![0xee, i as u8], "{name}");
        }
        assert!(s.uplink_sent > 20, "{name}: telemetry between replies");
        // BEGIN, CHUNKs in order, END: one request at a time.
        let ops = s.requests.iter().map(|(op, _)| *op).collect::<Vec<_>>();
        assert_eq!(ops.first(), Some(&OP_BEGIN));
        assert_eq!(ops.last(), Some(&OP_END));
        assert_eq!(ops.iter().filter(|op| **op == OP_CHUNK).count(), 21);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_link_and_a_lost_reply_resume_where_the_pico_stopped() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    for (name, link) in both(base) {
        let port = connected(&link).await;
        {
            let mut s = link.fake.state.lock().unwrap();
            s.lose_chunk_reply = Some(3);
            s.drop_after_chunks = Some(9);
        }
        let file = bundle(16 * 1024, "0.2.0+drop");
        let status = start_upload(port, "pico.pfw", file.clone(), open_gate())
            .await
            .unwrap();
        let done = finish(status.id).await;
        assert_eq!(done.phase, FirmwareUpdatePhase::Staged, "{name}: {done:?}");
        assert!(
            done.notes
                .iter()
                .any(|n| n.starts_with("reconnected; resumed at byte")),
            "{name}: {:?}",
            done.notes
        );
        let s = link.fake.state.lock().unwrap();
        assert_eq!(s.image, file[HEADER_LEN..], "{name}");
        assert_eq!(s.connections, 2, "{name}");
        // The lost reply: the same CHUNK went again and was accepted without
        // a second write. After the drop: BEGIN again, then the next offset.
        let chunks = s
            .requests
            .iter()
            .filter(|(op, _)| *op == OP_CHUNK)
            .map(|(_, offset)| *offset)
            .collect::<Vec<_>>();
        assert_eq!(chunks[2], chunks[3], "{name}: resent chunk {chunks:?}");
        let second_begin = s
            .requests
            .iter()
            .rposition(|(op, _)| *op == OP_BEGIN)
            .unwrap();
        assert!(second_begin > 0);
        assert_eq!(s.requests[second_begin + 1], (OP_CHUNK, 8 * 1024), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gate_stop_keeps_the_bytes_and_the_next_upload_resumes() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    for (name, link) in both(base) {
        let port = connected(&link).await;
        let file = bundle(12 * 1024, "0.2.0+gate");
        let gate = gate_closing_after_chunks(link.fake.state.clone(), 5);
        let status = start_upload(port.clone(), "pico.pfw", file.clone(), gate)
            .await
            .unwrap();
        let done = finish(status.id).await;
        assert_eq!(done.phase, FirmwareUpdatePhase::Failed, "{name}");
        assert!(done.message.contains("GSE sequence"), "{}", done.message);
        assert!(done.message.contains("resume"), "{}", done.message);
        {
            let s = link.fake.state.lock().unwrap();
            assert_eq!(s.image.len(), 5 * 1024, "{name}");
            assert!(
                !s.requests
                    .iter()
                    .any(|(op, _)| *op == OP_ABORT || *op == OP_END)
            );
        }
        let again = start_upload(port, "pico.pfw", file.clone(), open_gate())
            .await
            .unwrap();
        let done = finish(again.id).await;
        assert_eq!(done.phase, FirmwareUpdatePhase::Staged, "{name}");
        assert!(
            done.notes.iter().any(|n| n == "resumed at byte 5120"),
            "{:?}",
            done.notes
        );
        let s = link.fake.state.lock().unwrap();
        assert_eq!(s.image, file[HEADER_LEN..]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_and_abort_discard_the_upload() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    for (name, link) in both(base) {
        let port = connected(&link).await;
        let file = bundle(64 * 1024, "0.2.0+abort");
        let status = start_upload(port.clone(), "pico.pfw", file, open_gate())
            .await
            .unwrap();
        while link.fake.state.lock().unwrap().chunks_seen < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // The Abort request cancels the running job; the job sends ABORT.
        let answer = simple(port.clone(), OP_ABORT).await.unwrap();
        assert_eq!(answer.request, "abort", "{name}");
        let done = finish(status.id).await;
        assert_eq!(done.phase, FirmwareUpdatePhase::Cancelled, "{name}");
        assert!(done.message.contains("discarded"), "{}", done.message);
        {
            let s = link.fake.state.lock().unwrap();
            assert_eq!(s.requests.last().unwrap().0, OP_ABORT);
            assert_eq!((s.phase, s.image.len()), (0, 0));
            assert!(
                !s.requests
                    .iter()
                    .any(|(op, _)| *op == OP_END || *op == OP_INSTALL)
            );
        }
        // Without a job, Abort and Confirm go straight to the Pico.
        assert_eq!(simple(port.clone(), OP_ABORT).await.unwrap().result, "ok");
        let refused = simple(port.clone(), OP_CONFIRM).await.unwrap_err();
        assert!(refused.contains("not on trial"), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_is_refused_without_a_staged_update_or_when_the_gate_refuses() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    for (name, link) in both(base) {
        let port = connected(&link).await;
        // Nothing staged: refused after STATUS; INSTALL is never sent.
        let done = install(port.clone(), open_gate()).await.unwrap();
        assert_eq!(done.phase, FirmwareUpdatePhase::Refused, "{name}");
        assert!(
            done.message.contains("no staged update"),
            "{}",
            done.message
        );
        assert!(
            !link
                .fake
                .state
                .lock()
                .unwrap()
                .requests
                .iter()
                .any(|(op, _)| *op == OP_INSTALL)
        );
        let file = bundle(4096, "0.2.0+inst");
        let up = start_upload(port.clone(), "pico.pfw", file, open_gate())
            .await
            .unwrap();
        assert_eq!(finish(up.id).await.phase, FirmwareUpdatePhase::Staged);
        // The board-OTA gate refuses Install too (flight state, launch clock,
        // sequences ...): nothing is sent.
        let closed: OtaGate = Arc::new(|| Some("the station is in Armed".into()));
        let refused = install(port.clone(), closed).await.unwrap_err();
        assert!(refused.starts_with("install refused: the station is in Armed"));
        // A gate that closes between STATUS and INSTALL refuses as well.
        let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = checks.clone();
        let closing: OtaGate = Arc::new(move || {
            (counted.fetch_add(1, Ordering::SeqCst) >= 1)
                .then(|| "a fill/launch sequence is active".into())
        });
        let done = install(port.clone(), closing).await.unwrap();
        assert_eq!(done.phase, FirmwareUpdatePhase::Refused, "{name}");
        assert!(done.message.contains("fill/launch"), "{}", done.message);
        {
            let s = link.fake.state.lock().unwrap();
            assert!(!s.requests.iter().any(|(op, _)| *op == OP_INSTALL));
            assert!(!s.installed);
        }
        // Staged and allowed: INSTALL goes once and the job says the reboot
        // is not verified.
        let done = install(port, open_gate()).await.unwrap();
        assert_eq!(
            done.phase,
            FirmwareUpdatePhase::PreparedRebootUnverified,
            "{name}"
        );
        assert!(done.message.contains("0.2.0+inst"), "{}", done.message);
        let s = link.fake.state.lock().unwrap();
        assert!(s.installed);
        assert_eq!(
            s.requests
                .iter()
                .filter(|(op, _)| *op == OP_INSTALL)
                .count(),
            1
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_before_anything_is_sent() {
    let _serial = TRANSFER_TESTS.lock().await;
    let base = Instant::now();
    let link = station_server(base);
    let port = connected(&link).await;
    let closed: OtaGate = Arc::new(|| Some("the launch clock is running".into()));
    let err = start_upload(port.clone(), "pico.pfw", bundle(2048, "x"), closed)
        .await
        .unwrap_err();
    assert_eq!(err, "firmware update refused: the launch clock is running");
    let err = probe(
        port.clone(),
        Arc::new(|| Some("the launch clock is running".into())),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("probe refused"));
    assert!(
        start_upload(port.clone(), "pico.seds", bundle(2048, "x"), open_gate())
            .await
            .is_err()
    );
    assert!(link.fake.state.lock().unwrap().requests.is_empty());
    // A Pico on trial refuses BEGIN: the job ends refused.
    link.fake.state.lock().unwrap().trial = true;
    let status = start_upload(port.clone(), "pico.pfw", bundle(2048, "x"), open_gate())
        .await
        .unwrap();
    let done = finish(status.id).await;
    assert_eq!(done.phase, FirmwareUpdatePhase::Refused);
    assert!(done.message.contains("on trial"), "{}", done.message);
    let status = probe(port, open_gate()).await.unwrap();
    assert!(status.on_trial);
}

#[tokio::test]
async fn no_session_means_not_connected_and_nothing_is_queued() {
    let ready = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (device, outgoing) = PicoFiTcp::detached_for_test(ready);
    let port = device.ota_port();
    assert!(!port.connected());
    let err = request(&port, OP_STATUS, &[], Duration::from_millis(50))
        .await
        .unwrap_err();
    assert_eq!(err, crate::comms::PicoFiPortError::NotConnected);
    assert!(outgoing.try_recv().is_err());
}

/// The Pico-Fi upload and Install use the board OTA gate itself
/// (`gate_for_state` -> `ota_refusal`), not a copy: whatever refuses a board
/// update refuses them, with the same reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_and_install_use_the_board_ota_gate_itself() {
    let _serial = TRANSFER_TESTS.lock().await;
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let link = station_server(Instant::now());
    let port = connected(&link).await;
    for flight in [
        crate::types::FlightState::NitrousFill,
        crate::types::FlightState::Armed,
        crate::types::FlightState::InFlight,
    ] {
        *state.state.lock().unwrap() = flight;
        let reason = super::ota_refusal(&state).expect("board OTA refuses");
        let gate = super::gate_for_state(state.clone());
        let err = install(port.clone(), gate.clone()).await.unwrap_err();
        assert_eq!(err, format!("install refused: {reason}"));
        let err = start_upload(port.clone(), "pico.pfw", bundle(2048, "x"), gate)
            .await
            .unwrap_err();
        assert_eq!(err, format!("firmware update refused: {reason}"));
    }
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    state
        .launch_sequence_command_pending
        .store(true, Ordering::SeqCst);
    let err = install(port.clone(), super::gate_for_state(state.clone()))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        format!(
            "install refused: {}",
            crate::launch_mode_gate::LAUNCH_PENDING
        )
    );
    state
        .launch_sequence_command_pending
        .store(false, Ordering::SeqCst);
    assert_eq!(super::ota_refusal(&state), None);
    // Allowed by the gate: nothing staged, so the Pico's own answer refuses.
    let done = install(port, super::gate_for_state(state)).await.unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Refused);
    assert!(
        link.fake
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .all(|(op, _)| *op == OP_STATUS)
    );
}

/// Install first asks the Valve and Actuator Boards to confirm they are at
/// rest (the link hold, `crate::link_hold`) and sends INSTALL only once every
/// one holds; a refusal or silence refuses Install with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_waits_for_every_board_to_confirm_rest() {
    use crate::link_hold::tests::{Fake, fake_boards};
    use crate::link_hold::{CANCEL, HELD, HOLD};
    use crate::types::Board::{ActuatorBoard as AB, ValveBoard as VB};
    let _serial = TRANSFER_TESTS.lock().await;
    let link = station_server(Instant::now());
    let port = connected(&link).await;
    let up = start_upload(
        port.clone(),
        "pico.pfw",
        bundle(4096, "0.2.0+hold"),
        open_gate(),
    )
    .await
    .unwrap();
    assert_eq!(finish(up.id).await.phase, FirmwareUpdatePhase::Staged);
    let installs = || {
        link.fake
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(op, _)| *op == OP_INSTALL)
            .count()
    };
    static KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0x6000_0000);
    let key = || KEY.fetch_add(1, Ordering::Relaxed);

    // A board refuses (an output away from rest): no INSTALL, the other's hold is cancelled.
    let (holds, sent) = fake_boards(
        key(),
        vec![(VB, Fake::Answers(HELD)), (AB, Fake::Answers(18))],
    );
    let done = install_holding(port.clone(), open_gate(), holds)
        .await
        .unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Refused);
    assert!(
        done.message
            .contains("install refused: the Actuator Board did not confirm rest")
            && done.message.contains("rest position"),
        "{}",
        done.message
    );
    assert_eq!(installs(), 0);
    assert!(sent.lock().unwrap().contains(&(VB, CANCEL)));

    // A hold that ends right before INSTALL (within the 200 ms re-read) refuses.
    let k = key();
    let ends = crate::link_hold::Holder::new(
        k,
        Arc::new(|| Ok(vec![VB])),
        Arc::new(move |board, code| {
            crate::link_hold::observe(k, board, if code == HOLD { HELD } else { 0 });
            if code == HOLD {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    crate::link_hold::observe(k, board, 4);
                });
            }
            Ok(())
        }),
    );
    let done = install_holding(port.clone(), open_gate(), ends)
        .await
        .unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Refused);
    assert!(
        done.message.contains("no longer confirms rest") && done.message.contains("left rest"),
        "{}",
        done.message
    );
    assert_eq!(installs(), 0);

    // A board that does not answer refuses too.
    let (holds, _) = fake_boards(key(), vec![(VB, Fake::Answers(HELD)), (AB, Fake::Silent)]);
    let done = install_holding(port.clone(), open_gate(), holds)
        .await
        .unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Refused);
    assert!(done.message.contains("did not answer"), "{}", done.message);
    assert_eq!(installs(), 0);

    // The OTA gate refuses before any board is asked.
    let (holds, sent) = fake_boards(key(), vec![(VB, Fake::Answers(HELD))]);
    let closed: OtaGate = Arc::new(|| Some("the station is in Armed".into()));
    assert!(install_holding(port.clone(), closed, holds).await.is_err());
    assert!(sent.lock().unwrap().is_empty());

    // Both hold: the holds go before INSTALL, then INSTALL once; the job shows them.
    let k = key();
    let fake = link.fake.state.clone();
    let order = Arc::new(Mutex::new(Vec::new()));
    let seen = order.clone();
    let watched = crate::link_hold::Holder::new(
        k,
        Arc::new(move || Ok(vec![VB, AB])),
        Arc::new(move |board, code| {
            let installed = fake
                .lock()
                .unwrap()
                .requests
                .iter()
                .any(|(op, _)| *op == OP_INSTALL);
            seen.lock().unwrap().push((board, code, installed));
            // The fake boards answer as the firmware does.
            crate::link_hold::observe(k, board, if code == HOLD { HELD } else { 0 });
            Ok(())
        }),
    );
    let done = install_holding(port, open_gate(), watched).await.unwrap();
    assert_eq!(
        done.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        done.message
    );
    assert_eq!(installs(), 1);
    assert_eq!(
        *order.lock().unwrap(),
        vec![(VB, HOLD, false), (AB, HOLD, false)]
    );
    assert!(
        done.notes
            .iter()
            .any(|n| n.starts_with("link hold: VB confirms rest")),
        "{:?}",
        done.notes
    );
    assert!(
        done.notes
            .iter()
            .any(|n| n.starts_with("link hold: AB confirms rest")),
        "{:?}",
        done.notes
    );
    assert!(
        done.message.contains("confirmed it is at rest"),
        "{}",
        done.message
    );
    let shown = crate::link_hold::snapshot_key(k);
    assert!(shown.iter().all(|h| h.active && h.expires_at_ms.is_some()));
}

/// An INSTALL that provably never went out (no bridge session) cancels the
/// holds and says it was not sent; one that may have gone out (the link
/// dropped after the worker wrote it) keeps them: the Pico may be restarting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_cancels_the_holds_only_when_install_provably_never_went_out() {
    use crate::link_hold::tests::{Fake, fake_boards};
    use crate::link_hold::{CANCEL, HELD, HOLD};
    use crate::types::Board::ValveBoard as VB;
    let _serial = TRANSFER_TESTS.lock().await;
    let link = station_server(Instant::now());
    let port = connected(&link).await;
    let up = start_upload(
        port.clone(),
        "pico.pfw",
        bundle(2048, "0.2.1+unsent"),
        open_gate(),
    )
    .await
    .unwrap();
    assert_eq!(finish(up.id).await.phase, FirmwareUpdatePhase::Staged);
    let fake = link.fake.state.clone();
    let installs = || {
        fake.lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(op, _)| *op == OP_INSTALL)
            .count()
    };
    static KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0x6100_0000);

    // The link drops while the board holds: INSTALL finds no session.
    let k = KEY.fetch_add(1, Ordering::Relaxed);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (log, unplug) = (sent.clone(), fake.clone());
    let unplugged = crate::link_hold::Holder::new(
        k,
        Arc::new(|| Ok(vec![VB])),
        Arc::new(move |board, code| {
            log.lock().unwrap().push((board, code));
            if code == HOLD {
                unplug.lock().unwrap().away = true;
            }
            crate::link_hold::observe(k, board, if code == HOLD { HELD } else { 0 });
            Ok(())
        }),
    );
    let done = install_holding(port.clone(), open_gate(), unplugged)
        .await
        .unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Failed, "{}", done.message);
    assert!(
        done.message.contains("not connected") && done.message.contains("INSTALL was not sent"),
        "{}",
        done.message
    );
    assert_eq!(installs(), 0);
    assert_eq!(*sent.lock().unwrap(), vec![(VB, HOLD), (VB, CANCEL)]);

    // Back, and the Pico drops the link as it acts on INSTALL: kept.
    fake.lock().unwrap().away = false;
    assert!(port.wait_connected(Duration::from_secs(5)).await);
    fake.lock().unwrap().drop_on_install = true;
    let (holds, sent) = fake_boards(
        KEY.fetch_add(1, Ordering::Relaxed),
        vec![(VB, Fake::Answers(HELD))],
    );
    let done = install_holding(port, open_gate(), holds).await.unwrap();
    assert_eq!(done.phase, FirmwareUpdatePhase::Failed, "{}", done.message);
    assert!(
        done.message.contains("may be restarting"),
        "{}",
        done.message
    );
    assert_eq!(installs(), 1);
    assert_eq!(*sent.lock().unwrap(), vec![(VB, HOLD)], "no cancel");
}
