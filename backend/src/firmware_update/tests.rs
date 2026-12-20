use super::*;
use sedsnet::router::{P2pStreamEvent, RouterConfig};

/// Transfer tests share the station-wide job manager: one at a time.
pub(super) static TRANSFER_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn open_gate() -> OtaGate {
    Arc::new(|| None)
}

/// A station router and a board router joined back to back.
pub(super) fn routed_pair(board_host: &str) -> (Arc<Router>, Arc<Router>) {
    let client = Arc::new(Router::new(
        RouterConfig::default()
            .with_hostname("GS")
            .with_static_address(0x1001),
    ));
    let server = Arc::new(Router::new(
        RouterConfig::default()
            .with_hostname(board_host)
            .with_static_address(0x1002),
    ));
    let server_rx = server.clone();
    client.add_side_packet("to-board", move |packet| server_rx.rx_from_side(packet, 0));
    let client_rx = client.clone();
    server.add_side_packet("to-gs", move |packet| client_rx.rx_from_side(packet, 0));
    client.announce_discovery().expect("client discovery");
    server.announce_discovery().expect("server discovery");
    for _ in 0..3 {
        client.process_all_queues().expect("client queues");
        server.process_all_queues().expect("server queues");
    }
    assert!(client.resolve_hostname(board_host).is_some());
    (client, server)
}

pub(super) fn spawn_pump(
    client: Arc<Router>,
    server: Arc<Router>,
) -> (Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let pumping = Arc::new(AtomicBool::new(true));
    let pumping_task = pumping.clone();
    let pump = tokio::spawn(async move {
        while pumping_task.load(Ordering::Relaxed) {
            client.process_all_queues().expect("client pump");
            server.process_all_queues().expect("server pump");
            tokio::task::yield_now().await;
        }
    });
    (pumping, pump)
}

#[test]
fn prepared_transfer_is_terminal_without_reboot_or_running_image_claim() {
    let manager = FirmwareUpdateManager::new();
    let (id, _, mut lease) = manager
        .create_job(Board::ActuatorBoard, "mock.seds".into(), 250)
        .unwrap();
    manager.update(
        id,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        250,
        Some(4096),
        "Reboot unverified",
    );
    let status = manager.get(id).unwrap();
    assert_eq!(
        serde_json::to_value(&status).unwrap()["phase"],
        "prepared_reboot_unverified"
    );
    assert_eq!(status.progress_percent, 100.0); // Transfer progress, not boot proof.
    assert!(!status.phase.is_active());
    assert!(manager.cancel(id).is_err()); // Never send a late retry/reset.
    lease.complete();
}

#[test]
fn parses_ota_response() {
    assert!(parse_response(&[0_u8; 20]).is_err());
    let mut bytes = [0_u8; 13];
    bytes[0] = OTA_OP_CHUNK | OTA_RESPONSE_FLAG;
    bytes[5..9].copy_from_slice(&240_u32.to_le_bytes());
    bytes[9..13].copy_from_slice(&24_576_u32.to_le_bytes());
    let response = parse_response(&bytes).expect("valid response");
    assert_eq!(response.opcode, 0x82);
    assert_eq!(response.status, 0);
    assert_eq!(response.expected_offset, 240);
    assert_eq!(response.max_patch_size, 24_576);
}

#[test]
fn maps_all_remote_board_targets() {
    for (raw, expected) in [
        ("FC", Board::FlightComputer),
        ("rf-board", Board::RFBoard),
        ("Power Board", Board::PowerBoard),
        ("VB", Board::ValveBoard),
        ("GW", Board::GatewayBoard),
        ("actuator_board", Board::ActuatorBoard),
        ("DAQB", Board::DaqBoard),
    ] {
        assert_eq!(parse_board_target(raw), Some(expected));
    }
}

#[test]
fn ota_chunks_fit_receivers_and_flash_programming_units() {
    assert_eq!(OTA_MAX_CHUNK, 112);
    assert_eq!(OTA_MAX_CHUNK % 16, 0);
    const {
        assert!(OTA_MAX_CHUNK + 5 <= 128);
    }
    let image = vec![0u8; 1001];
    for (index, chunk) in image.chunks(OTA_MAX_CHUNK).enumerate() {
        assert_eq!((index * OTA_MAX_CHUNK) % 16, 0);
        assert!(chunk.len() <= 112);
    }
}

#[test]
fn strips_paths_and_unsafe_filename_characters() {
    assert_eq!(
        validate_firmware_filename("../../build/fw update.seds").unwrap(),
        "fwupdate.seds"
    );
}

#[test]
fn rejects_non_seds_firmware_artifacts() {
    for filename in ["firmware.bin", "firmware.delta", "firmware.seds.zip", ""] {
        assert!(validate_firmware_filename(filename).is_err(), "{filename}");
    }
    assert_eq!(
        validate_firmware_filename("FIRMWARE.SEDS").unwrap(),
        "FIRMWARE.SEDS"
    );
}

#[test]
fn exposes_every_checked_in_live_ota_receiver() {
    for board in [
        Board::RFBoard,
        Board::PowerBoard,
        Board::ValveBoard,
        Board::GatewayBoard,
        Board::ActuatorBoard,
        Board::DaqBoard,
        Board::FlightComputer,
    ] {
        assert!(supports_live_ota(board), "{}", board.as_str());
    }
    assert!(!supports_live_ota(Board::GroundStation));
}

#[test]
fn validates_launchcore_delta_artifacts_and_rejects_recovery_images() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    let mut delta = vec![0_u8; LAUNCHCORE_DELTA_HEADER_SIZE + 1];
    delta[0..4].copy_from_slice(&LAUNCHCORE_DELTA_MAGIC.to_le_bytes());
    delta[4..6].copy_from_slice(&LAUNCHCORE_DELTA_VERSION.to_le_bytes());
    delta[6..8].copy_from_slice(&(LAUNCHCORE_DELTA_HEADER_SIZE as u16).to_le_bytes());
    let delta_size = delta.len() as u32;
    delta[8..12].copy_from_slice(&delta_size.to_le_bytes());
    delta[12..16].copy_from_slice(&2048_u32.to_le_bytes());
    delta[24..28].copy_from_slice(&1_u32.to_le_bytes());
    delta[28..32].copy_from_slice(&(LAUNCHCORE_DELTA_HEADER_SIZE as u32).to_le_bytes());
    let header_crc = crc32(&delta[..96]);
    delta[96..100].copy_from_slice(&header_crc.to_le_bytes());
    validate_live_ota_artifact(&delta).unwrap();

    let mut recovery = vec![0_u8; 256];
    recovery[0..4].copy_from_slice(&LAUNCHCORE_IMAGE_MAGIC.to_le_bytes());
    assert!(
        validate_live_ota_artifact(&recovery)
            .unwrap_err()
            .contains("UART bootloader recovery")
    );

    delta[8..12].copy_from_slice(&999_u32.to_le_bytes());
    assert!(validate_live_ota_artifact(&delta).is_err());
}

#[tokio::test]
async fn transfers_firmware_over_a_routed_p2p_stream() {
    #[derive(Default)]
    struct MockOta {
        declared_size: usize,
        bytes: Vec<u8>,
        finished: bool,
    }

    fn response(opcode: u8, status: u32, offset: usize) -> [u8; 13] {
        let mut response = [0_u8; 13];
        response[0] = opcode | OTA_RESPONSE_FLAG;
        response[1..5].copy_from_slice(&status.to_le_bytes());
        response[5..9].copy_from_slice(&(offset as u32).to_le_bytes());
        response[9..13].copy_from_slice(&4096_u32.to_le_bytes());
        response
    }

    let _serial = TRANSFER_TESTS.lock().await;
    let (client, server) = routed_pair("AB");

    let received = Arc::new(Mutex::new(MockOta::default()));
    let received_for_handler = received.clone();
    let server_for_handler = server.clone();
    server
        .bind_p2p_stream_port(OTA_STREAM_PORT, move |event: P2pStreamEvent<'_>| {
            if event.kind != P2pStreamEventKind::Data || event.payload.is_empty() {
                return Ok(());
            }
            let opcode = event.payload[0];
            let mut state = received_for_handler.lock().expect("mock OTA state");
            let status = match opcode {
                OTA_OP_BEGIN_DELTA if event.payload.len() == 5 => {
                    state.declared_size =
                        u32::from_le_bytes(event.payload[1..5].try_into().expect("declared size"))
                            as usize;
                    state.bytes.clear();
                    0
                }
                OTA_OP_CHUNK if event.payload.len() >= 6 => {
                    let offset =
                        u32::from_le_bytes(event.payload[1..5].try_into().expect("chunk offset"))
                            as usize;
                    if offset != state.bytes.len() {
                        3
                    } else {
                        state.bytes.extend_from_slice(&event.payload[5..]);
                        0
                    }
                }
                OTA_OP_FINISH
                    if state.bytes.len() == state.declared_size && event.payload.len() == 1 =>
                {
                    state.finished = true;
                    0
                }
                OTA_OP_ABORT => 0,
                _ => 1,
            };
            let reply = response(opcode, status, state.bytes.len());
            drop(state);
            server_for_handler.send_p2p_stream(event.stream_id, &reply)
        })
        .expect("bind mock OTA service");

    let (pumping, pump) = spawn_pump(client.clone(), server.clone());

    let firmware = (0..250_u16).map(|value| value as u8).collect::<Vec<_>>();
    let (job, cancel, mut lease) = MANAGER
        .create_job(Board::ActuatorBoard, "mock.seds".into(), firmware.len())
        .unwrap();
    let job = Job {
        id: job,
        board: Board::ActuatorBoard,
        kind: UpdateKind::Auto,
        accept_single_copy_risk: false,
        cancel,
        gate: open_gate(),
        interlock: JobInterlock::detached(Arc::default()),
    };
    let finished = run_update_inner(&job, &client, &Source::Delta(firmware.clone())).await;
    assert!(finished.is_ok(), "OTA transfer should complete");
    let job = job.id;
    pumping.store(false, Ordering::Relaxed);
    pump.await.expect("router pump task");

    let received = received.lock().expect("mock OTA result");
    assert_eq!(received.bytes, firmware);
    assert!(received.finished);
    // This receiver only accepts FINISH; it does not reboot or publish any
    // image/boot identity. An accepted stream cannot prove a new image runs.
    lease.complete();
    let status = update_status(job).unwrap();
    assert_eq!(
        serde_json::to_value(&status).unwrap()["phase"],
        "prepared_reboot_unverified"
    );
    assert!(!status.phase.is_active());
}
