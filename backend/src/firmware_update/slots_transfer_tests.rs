//! Whole jobs against a mock slot receiver (H7-Prototype docs/protocol.md
//! section 4) over routed SEDSnet P2P streams. Synthetic artifacts only.
use super::test_artifacts::*;
use super::tests::{TRANSFER_TESTS, open_gate, routed_pair, spawn_pump};
use super::*;
use sedsnet::router::P2pStreamEvent;

#[derive(Default)]
struct MockSlots {
    status: Option<SlotStatus>,
    statuses: usize,
    begin: Option<(usize, u8)>,
    bytes: Vec<u8>,
    misaligned: bool,
    finished: bool,
    aborted: bool,
}

fn reply(op: u8, status: u8, expected: usize, s: &SlotStatus) -> [u8; 32] {
    let mut r = [0_u8; 32];
    r[0] = op | OTA_RESPONSE_FLAG;
    r[1] = status;
    r[4..8].copy_from_slice(&(expected as u32).to_le_bytes());
    r[8..12].copy_from_slice(&s.max_chunk.to_le_bytes());
    r[12] = s.active_slot;
    r[13] = s.target_slot.unwrap_or(0xFF);
    r[14] =
        if s.bootloader_copies == 0 { 0 } else { 1 } | if s.bootloader_on_trial { 4 } else { 0 };
    r[16..20].copy_from_slice(&s.target_slot_base.unwrap_or(0).to_le_bytes());
    r[20..24].copy_from_slice(&s.active_app_version.to_le_bytes());
    r[24..28].copy_from_slice(&s.bootloader_version.to_le_bytes());
    r
}

fn bind_mock(server: &Arc<Router>, status: SlotStatus) -> Arc<Mutex<MockSlots>> {
    let mock = Arc::new(Mutex::new(MockSlots {
        status: Some(status),
        ..Default::default()
    }));
    let state = mock.clone();
    let board = server.clone();
    server
        .bind_p2p_stream_port(OTA_STREAM_PORT, move |event: P2pStreamEvent<'_>| {
            if event.kind != P2pStreamEventKind::Data || event.payload.is_empty() {
                return Ok(());
            }
            let p = event.payload;
            let mut m = state.lock().unwrap();
            let s = m.status.unwrap();
            let code = match p[0] {
                OTA_OP_STATUS => {
                    m.statuses += 1;
                    0
                }
                OTA_OP_BEGIN_DELTA if p.len() == 6 => {
                    m.begin = Some((
                        u32::from_le_bytes(p[1..5].try_into().unwrap()) as usize,
                        p[5],
                    ));
                    m.bytes.clear();
                    0
                }
                OTA_OP_CHUNK if m.begin.is_some() => {
                    let offset = u32::from_le_bytes(p[1..5].try_into().unwrap()) as usize;
                    let data = &p[5..];
                    let total = m.begin.unwrap().0;
                    let last = offset + data.len() == total;
                    if !offset.is_multiple_of(32) || (!last && !data.len().is_multiple_of(32)) {
                        m.misaligned = true;
                    }
                    if offset != m.bytes.len() {
                        3
                    } else {
                        m.bytes.extend_from_slice(data);
                        0
                    }
                }
                OTA_OP_FINISH if m.begin.is_some_and(|(n, _)| n == m.bytes.len()) => {
                    m.finished = true;
                    0
                }
                OTA_OP_ABORT => {
                    m.aborted = true;
                    0
                }
                _ => 1,
            };
            let r = reply(p[0], code, m.bytes.len(), &s);
            drop(m);
            board.send_p2p_stream(event.stream_id, &r)
        })
        .expect("bind mock slot receiver");
    mock
}

async fn run_job(
    status: SlotStatus,
    upload: Vec<u8>,
    kind: UpdateKind,
    accept: bool,
    gate: OtaGate,
) -> (FirmwareUpdateStatus, Arc<Mutex<MockSlots>>) {
    let (client, server) = routed_pair("VB");
    let mock = bind_mock(&server, status);
    let (pumping, pump) = spawn_pump(client.clone(), server.clone());
    let (id, cancel, mut lease) = MANAGER
        .create_job(Board::ValveBoard, "mock.seds".into(), upload.len())
        .unwrap();
    let job = Job {
        id,
        board: Board::ValveBoard,
        kind,
        accept_single_copy_risk: accept,
        cancel,
        gate,
    };
    run_update(job, client.clone(), Source::parse(upload).unwrap()).await;
    lease.complete();
    pumping.store(false, Ordering::Relaxed);
    pump.await.unwrap();
    (MANAGER.get(id).unwrap(), mock)
}

fn h7_style_package(bootloader_ram_linked: bool) -> Vec<u8> {
    package(
        "ValveBoard26",
        &[
            ("A", image(SLOT_A, [1, 2, 3], 1000)),
            ("B", image(SLOT_B, [1, 2, 3], 1000)),
        ],
        Some(bundle(6, bootloader_ram_linked, 2500)),
    )
}

#[tokio::test]
async fn full_update_sends_one_bundle_with_bootloader_and_target_slot_image() {
    let _serial = TRANSFER_TESTS.lock().await;
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_B)),
        h7_style_package(true),
        UpdateKind::Auto,
        false,
        open_gate(),
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert_eq!(status.selected_kind, Some(UpdateKind::Full));
    assert_eq!(status.protocol, Some("slots"));
    assert_eq!(status.artifact_kind, "launchcore_bundle_full");
    assert_eq!(status.bootloader_version, Some(6));
    assert!(matches!(status.receiver, Some(Receiver::Slots(_))));
    let m = mock.lock().unwrap();
    assert_eq!(m.statuses, 1);
    let (total, kind) = m.begin.unwrap();
    assert_eq!((total, kind), (status.total_bytes, 1));
    assert!(m.finished && !m.misaligned && !m.aborted);
    let sent = package::Bundle::parse(m.bytes.clone()).unwrap();
    assert_eq!(sent.app().unwrap().unwrap().slot_base, SLOT_B);
    assert_eq!(status.bytes_sent, status.total_bytes);
}

#[tokio::test]
async fn firmware_and_bootloader_only_updates_use_kinds_0_and_1() {
    let _serial = TRANSFER_TESTS.lock().await;
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_A)),
        h7_style_package(true),
        UpdateKind::Firmware,
        false,
        open_gate(),
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.begin.unwrap().1, 0);
        assert_eq!(
            package::Image::parse(m.bytes.clone()).unwrap().slot_base,
            SLOT_A
        );
    }
    let (status, mock) = run_job(
        slots(2, 5, None),
        h7_style_package(true),
        UpdateKind::Bootloader,
        false,
        open_gate(),
    )
    .await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert_eq!(status.artifact_kind, "launchcore_bundle_bootloader");
    let m = mock.lock().unwrap();
    assert_eq!(m.begin.unwrap().1, 1);
    assert!(
        package::Bundle::parse(m.bytes.clone())
            .unwrap()
            .app()
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_refused_plan_writes_nothing_and_says_why() {
    let _serial = TRANSFER_TESTS.lock().await;
    let (status, mock) = run_job(
        slots(0, 5, Some(SLOT_A)),
        h7_style_package(false),
        UpdateKind::Bootloader,
        false,
        open_gate(),
    )
    .await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Refused);
    assert!(status.message.contains("ST-Link"), "{}", status.message);
    assert!(!status.phase.is_active());
    let m = mock.lock().unwrap();
    assert_eq!(m.statuses, 1);
    assert!(m.begin.is_none() && m.bytes.is_empty() && !m.finished);
}

#[tokio::test]
async fn the_ota_gate_refuses_before_and_stops_during_a_transfer() {
    let _serial = TRANSFER_TESTS.lock().await;
    let closed: OtaGate = Arc::new(|| Some("a GSE sequence is running".into()));
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_A)),
        h7_style_package(true),
        UpdateKind::Firmware,
        false,
        closed,
    )
    .await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Refused);
    assert!(status.message.contains("GSE sequence"));
    assert_eq!(mock.lock().unwrap().statuses, 0, "nothing is sent at all");

    // Opens for admission and the start, then a sequence begins mid-transfer.
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let closing: OtaGate = Arc::new(move || {
        (counter.fetch_add(1, Ordering::SeqCst) >= 2).then(|| "the launch clock is running".into())
    });
    let big = package(
        "VB",
        &[("A", image(SLOT_A, [1, 0, 0], 96 * GATE_EVERY_CHUNKS * 2))],
        None,
    );
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_A)),
        big,
        UpdateKind::Firmware,
        false,
        closing,
    )
    .await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Failed);
    assert!(
        status.message.contains("launch clock"),
        "{}",
        status.message
    );
    let m = mock.lock().unwrap();
    assert!(m.begin.is_some() && m.aborted && !m.finished);
}

#[tokio::test]
async fn a_delta_receiver_refuses_packages_after_its_status_answer() {
    let _serial = TRANSFER_TESTS.lock().await;
    let (client, server) = routed_pair("VB");
    let board = server.clone();
    let seen = Arc::new(Mutex::new(Vec::<u8>::new()));
    let ops = seen.clone();
    server
        .bind_p2p_stream_port(OTA_STREAM_PORT, move |event: P2pStreamEvent<'_>| {
            if event.kind != P2pStreamEventKind::Data || event.payload.is_empty() {
                return Ok(());
            }
            ops.lock().unwrap().push(event.payload[0]);
            let mut r = [0_u8; 13];
            r[0] = event.payload[0] | OTA_RESPONSE_FLAG;
            r[9..13].copy_from_slice(&24_576_u32.to_le_bytes());
            board.send_p2p_stream(event.stream_id, &r)
        })
        .unwrap();
    let (pumping, pump) = spawn_pump(client.clone(), server.clone());
    let upload = h7_style_package(false);
    let (id, cancel, mut lease) = MANAGER
        .create_job(Board::ValveBoard, "mock.seds".into(), upload.len())
        .unwrap();
    let job = Job {
        id,
        board: Board::ValveBoard,
        kind: UpdateKind::Full,
        accept_single_copy_risk: true,
        cancel,
        gate: open_gate(),
    };
    run_update(job, client.clone(), Source::parse(upload).unwrap()).await;
    lease.complete();
    let status = MANAGER.get(id).unwrap();
    assert_eq!(status.phase, FirmwareUpdatePhase::Refused);
    assert!(status.message.contains("deltas only"), "{}", status.message);
    assert_eq!(*seen.lock().unwrap(), [OTA_OP_STATUS]);
    assert_eq!(
        last_receiver(Board::ValveBoard).unwrap().0,
        Receiver::Delta {
            max_patch_size: 24_576
        }
    );
    // A probe asks the same question and changes nothing on the board.
    let probed = probe_receiver(client.clone(), Board::ValveBoard, open_gate()).await;
    assert_eq!(
        probed.unwrap().0,
        Receiver::Delta {
            max_patch_size: 24_576
        }
    );
    assert_eq!(*seen.lock().unwrap(), [OTA_OP_STATUS, OTA_OP_STATUS]);
    let refused = probe_receiver(
        client.clone(),
        Board::ValveBoard,
        Arc::new(|| Some("cold flow is running".into())),
    )
    .await;
    assert!(refused.unwrap_err().contains("cold flow"));
    pumping.store(false, Ordering::Relaxed);
    pump.await.unwrap();
}
