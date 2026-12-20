//! The OTA gate during a transfer: checked before every chunk on both paths
//! and before FINISH; a refusal sends ABORT before any further chunk. Also the
//! delta path's exact exchange. Synthetic artifacts only.
use super::slots_transfer_tests::run_job;
use super::test_artifacts::*;
use super::tests::{TRANSFER_TESTS, open_gate, routed_pair, spawn_pump};
use super::*;
use sedsnet::router::P2pStreamEvent;
use std::sync::atomic::AtomicUsize;

/// Gate checks of a job: 1 at the start, 2 before BEGIN, then one before each
/// chunk, then one before FINISH. This gate passes `open` checks, then refuses.
fn gate_closing_after(open: usize) -> OtaGate {
    let calls = Arc::new(AtomicUsize::new(0));
    Arc::new(move || {
        (calls.fetch_add(1, Ordering::SeqCst) >= open).then(|| "the launch clock is running".into())
    })
}

fn ops(m: &slots_transfer_tests::MockSlots) -> Vec<u8> {
    m.ops.clone()
}

#[tokio::test]
async fn slot_transfer_stops_at_an_arbitrary_chunk_with_abort_before_the_next() {
    let _serial = TRANSFER_TESTS.lock().await;
    let image = image(SLOT_A, [1, 0, 0], 96 * 100);
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_A)),
        package("VB", &[("A", image)], None),
        UpdateKind::Firmware,
        false,
        gate_closing_after(2 + 36),
    )
    .await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Failed);
    assert!(
        status.message.contains("launch clock"),
        "{}",
        status.message
    );
    let m = mock.lock().unwrap();
    let mut expected = vec![OTA_OP_STATUS, OTA_OP_BEGIN_DELTA];
    expected.extend([OTA_OP_CHUNK; 36]);
    expected.push(OTA_OP_ABORT);
    assert_eq!(ops(&m), expected);
    assert_eq!(m.bytes.len(), 36 * 96);
    assert!(!m.finished);
}

#[tokio::test]
async fn slot_transfer_refused_at_the_check_before_finish() {
    let _serial = TRANSFER_TESTS.lock().await;
    let image = image(SLOT_A, [1, 0, 0], 1000);
    let chunks = image.len().div_ceil(96);
    let total = image.len();
    let (status, mock) = run_job(
        slots(2, 5, Some(SLOT_A)),
        package("VB", &[("A", image)], None),
        UpdateKind::Firmware,
        false,
        gate_closing_after(2 + chunks),
    )
    .await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Failed);
    let m = mock.lock().unwrap();
    assert_eq!(m.bytes.len(), total, "every chunk went out");
    assert_eq!(ops(&m).last(), Some(&OTA_OP_ABORT));
    assert!(!ops(&m).contains(&OTA_OP_FINISH) && !m.finished);
}

/// A delta receiver that records every request payload.
/// A whole delta job against a recording mock on "AB". With `garble_begin` the
/// mock answers BEGIN with a reply the station cannot read (as if the answer
/// were lost after the board began).
async fn run_delta_job_with(
    upload: Vec<u8>,
    gate: OtaGate,
    garble_begin: bool,
) -> (FirmwareUpdateStatus, Vec<Vec<u8>>) {
    let (client, server) = routed_pair("AB");
    let board = server.clone();
    let seen = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let log = seen.clone();
    let received = Arc::new(Mutex::new(0_usize));
    server
        .bind_p2p_stream_port(OTA_STREAM_PORT, move |event: P2pStreamEvent<'_>| {
            if event.kind != P2pStreamEventKind::Data || event.payload.is_empty() {
                return Ok(());
            }
            let p = event.payload;
            log.lock().unwrap().push(p.to_vec());
            let mut got = received.lock().unwrap();
            match p[0] {
                OTA_OP_BEGIN_DELTA => *got = 0,
                OTA_OP_CHUNK => *got += p.len() - 5,
                _ => {}
            }
            if garble_begin && p[0] == OTA_OP_BEGIN_DELTA {
                drop(got);
                return board.send_p2p_stream(event.stream_id, &[p[0] | OTA_RESPONSE_FLAG; 5]);
            }
            let mut r = [0_u8; 13];
            r[0] = p[0] | OTA_RESPONSE_FLAG;
            r[5..9].copy_from_slice(&(*got as u32).to_le_bytes());
            r[9..13].copy_from_slice(&(1_u32 << 20).to_le_bytes());
            drop(got);
            board.send_p2p_stream(event.stream_id, &r)
        })
        .unwrap();
    let (pumping, pump) = spawn_pump(client.clone(), server.clone());
    let (id, cancel, mut lease) = MANAGER
        .create_job(Board::ActuatorBoard, "delta.seds".into(), upload.len())
        .unwrap();
    let job = Job {
        id,
        board: Board::ActuatorBoard,
        kind: UpdateKind::Auto,
        accept_single_copy_risk: false,
        cancel,
        gate,
        interlock: JobInterlock::detached(Arc::default()),
    };
    run_update(job, client.clone(), Source::parse(upload).unwrap()).await;
    lease.complete();
    pumping.store(false, Ordering::Relaxed);
    pump.await.unwrap();
    let transcript = seen.lock().unwrap().clone();
    (MANAGER.get(id).unwrap(), transcript)
}

async fn run_delta_job(upload: Vec<u8>, gate: OtaGate) -> (FirmwareUpdateStatus, Vec<Vec<u8>>) {
    run_delta_job_with(upload, gate, false).await
}

/// The exchange the station sent before this change: no STATUS, a 5-byte
/// BEGIN_DELTA, CHUNKs of op + u32 offset + at most 112 bytes, then FINISH.
fn base_delta_exchange(delta: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![{
        let mut begin = vec![0x01];
        begin.extend((delta.len() as u32).to_le_bytes());
        begin
    }];
    for (i, part) in delta.chunks(112).enumerate() {
        let mut chunk = vec![0x02];
        chunk.extend(((i * 112) as u32).to_le_bytes());
        chunk.extend_from_slice(part);
        out.push(chunk);
    }
    out.push(vec![0x03]);
    out
}

#[tokio::test]
async fn delta_path_keeps_the_base_exchange() {
    let _serial = TRANSFER_TESTS.lock().await;
    let upload = delta(250);
    let (status, transcript) = run_delta_job(upload.clone(), open_gate()).await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        "{}",
        status.message
    );
    assert_eq!(status.protocol, Some("delta"));
    assert_eq!(transcript, base_delta_exchange(&upload));
    assert!(transcript.iter().all(|p| p[0] != OTA_OP_STATUS));
}

#[tokio::test]
async fn delta_transfer_stops_at_an_arbitrary_chunk_and_before_finish() {
    let _serial = TRANSFER_TESTS.lock().await;
    let upload = delta(112 * 9);
    let base = base_delta_exchange(&upload);
    let (status, transcript) = run_delta_job(upload.clone(), gate_closing_after(2 + 5)).await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Failed);
    let mut expected = base[..6].to_vec(); // BEGIN and 5 chunks
    expected.push(vec![OTA_OP_ABORT]);
    assert_eq!(transcript, expected);

    let chunks = upload.len().div_ceil(112);
    let (status, transcript) = run_delta_job(upload.clone(), gate_closing_after(2 + chunks)).await;
    assert_eq!(status.phase, FirmwareUpdatePhase::Failed);
    let mut expected = base[..base.len() - 1].to_vec(); // all but FINISH
    expected.push(vec![OTA_OP_ABORT]);
    assert_eq!(transcript, expected);
}

#[tokio::test]
async fn abort_follows_a_sent_begin_whose_answer_is_lost() {
    let _serial = TRANSFER_TESTS.lock().await;
    let upload = delta(250);
    let (status, transcript) = run_delta_job_with(upload.clone(), open_gate(), true).await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Failed,
        "{}",
        status.message
    );
    assert!(
        status.message.contains("invalid OTA response length"),
        "{}",
        status.message
    );
    // BEGIN went out, its answer was unreadable: ABORT once, no chunk.
    assert_eq!(
        transcript,
        vec![base_delta_exchange(&upload)[0].clone(), vec![OTA_OP_ABORT]]
    );
}

#[tokio::test]
async fn no_abort_when_the_gate_refuses_before_begin() {
    let _serial = TRANSFER_TESTS.lock().await;
    // Check 1 (start) passes, check 2 (before BEGIN) refuses.
    let (status, transcript) = run_delta_job(delta(250), gate_closing_after(1)).await;
    assert_eq!(
        status.phase,
        FirmwareUpdatePhase::Refused,
        "{}",
        status.message
    );
    assert!(transcript.is_empty(), "{transcript:?}");
}
