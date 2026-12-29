//! The station's writer on link version 2: framing v2 on the wire and the
//! refusal of a write no window can carry (radio link design 4.1, 4.2; rows
//! L7, A4).

use super::*;
use crate::comms::link_frame_v2;
use crate::comms::slot_grid::{self, LinkVersion, SlotOwner};

struct V2;
impl V2 {
    fn on() -> Self {
        slot_grid::set_link_version_for_test(LinkVersion::V2);
        V2
    }
}
impl Drop for V2 {
    fn drop(&mut self) {
        slot_grid::set_link_version_for_test(LinkVersion::V1);
        slot_grid::lock_grid_for_test(None);
    }
}
fn flight_state_frame() -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            1,
            std::sync::Arc::from([1u8]),
        )
        .unwrap(),
    )
    .to_vec()
}
/// Runs the test `name` alone in a child process (true here: go on), so
/// parallel tests cannot move the process-wide grid, relay and air state
/// under it; in the parent, checks the child passed (false: return).
fn in_child(name: &str) -> bool {
    const CHILD: &str = "GS_LINK_V2_WRITER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let full = format!("comms::raw_uart_tests::link_v2::{name}");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &full, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env_remove("GS_RADIO_TURN_TAKING")
        .env_remove("GS_SIM_CLOCK_FILE")
        .env_remove("GS_SIMULATED_SERIAL_PTY")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}
/// Retries `send` (the writer refuses with WouldBlock while its turn gate or
/// pacing holds) until it returns something else.
fn send_until_decided(
    mut send: impl FnMut() -> Result<(), Box<dyn Error + Send + Sync>>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match send() {
            Err(error)
                if Instant::now() < deadline
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            other => return other,
        }
    }
}

/// Design 4.1 (answer 10, row L7): the station's SEDSnet write goes on the
/// wire as its bare frame behind the 5 B v2 header (B5, node 1, CRC-8), with
/// no RR envelope, and a received B5 frame from RF is a plain data frame.
#[test]
#[cfg(target_os = "linux")]
fn a_v2_station_write_goes_bare_behind_the_crc8_header() {
    if !in_child("a_v2_station_write_goes_bare_behind_the_crc8_header") {
        return;
    }
    let _v2 = V2::on();
    let sdk = flight_state_frame();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(2)).unwrap();
    let (mut uart, _mesh, _) = recovery_uart_fixture(port);
    uart.raw_uart_frame_wait.framing = LinkFraming::for_radio();
    assert_eq!(uart.raw_uart_frame_wait.framing, LinkFraming::V2);
    send_until_decided(|| uart.send_data_with_priority(&sdk, 16)).unwrap();
    let mut wire = vec![0; link_frame_v2::HEADER_BYTES + sdk.len()];
    peer.read_exact(&mut wire).unwrap();
    let header = link_frame_v2::Header::decode(&wire).expect("a v2 header with its CRC-8");
    assert_eq!(header.sync, link_frame_v2::Sync::SedsNet);
    assert_eq!(header.node, link_frame_v2::NODE_GS);
    assert_eq!(header.len, sdk.len());
    assert_eq!(
        &wire[link_frame_v2::HEADER_BYTES..],
        &sdk[..],
        "no RR envelope"
    );
    // RF's frame back: a plain data frame for the router.
    let reply = flight_state_frame();
    let mut rx =
        link_frame_v2::build(link_frame_v2::Sync::SedsNet, link_frame_v2::NODE_RF, &reply).unwrap();
    let mut wait = RawUartFrameWait {
        framing: LinkFraming::V2,
        ..RawUartFrameWait::default()
    };
    assert_eq!(
        take_raw_uart_framed_payload_with_clock(&mut rx, &mut wait, Instant::now(), None).unwrap(),
        Some((RawUartFrameKind::Data, reply))
    );
}

/// Row A4: on the locked v2 grid a write that no window of the station can
/// carry is refused (an error, not a wait) and counted, never written past
/// its deadline; nothing reaches the wire.
#[test]
#[cfg(target_os = "linux")]
fn a_v2_write_larger_than_any_window_is_refused_and_counted() {
    if !in_child("a_v2_write_larger_than_any_window_is_refused_and_counted") {
        return;
    }
    let _v2 = V2::on();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(50)).unwrap();
    let (mut uart, _mesh, _) = recovery_uart_fixture(port);
    uart.raw_uart_frame_wait.framing = LinkFraming::V2;
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16)
            .with_turn_period(slot_grid::PLAN_V2.grid.period_ms);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    // 600 B: more than the station's 297 B window, or 531 B alone.
    let mut big: Vec<u8> = (0..596u32).map(|i| (i % 200) as u8 + 1).collect();
    let crc = crc32fast::hash(&big);
    big.extend_from_slice(&crc.to_le_bytes());
    let before = slot_grid::mesh_status().size_refusals;
    let result = send_until_decided(|| {
        // Inside the station's window, past an owed Abort's reservation, on
        // the locked grid (re-locked on each try: the wall clock moves).
        let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
        slot_grid::lock_grid_for_test(Some((local, 150)));
        uart.send_data_with_priority(&big, 16)
    });
    let error = result.expect_err("refused");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind),
        Some(std::io::ErrorKind::InvalidInput),
        "{error}"
    );
    assert!(slot_grid::mesh_status().size_refusals > before);
    let mut buf = [0u8; 64];
    assert!(
        !matches!(peer.read(&mut buf), Ok(n) if n > 0),
        "nothing was written"
    );
    // A write that fits still goes.
    let sdk = flight_state_frame();
    let sent = send_until_decided(|| {
        let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
        slot_grid::lock_grid_for_test(Some((local, 150)));
        uart.send_data_with_priority(&sdk, 16)
    });
    assert!(sent.is_ok(), "{sent:?}");
    let _ = SlotOwner::Station;
}

/// Reviewer M1: the radio link speaks the link version's framing whether or
/// not an RRLS mesh is attached (GS_RRLS_ROLE=off attaches none); before,
/// a v2 profile without the mesh ran the v2 plan with v1 framing and nothing
/// got through, ABORT included. Other links keep version 1.
#[test]
fn the_radio_link_uses_v2_framing_with_or_without_the_rrls_mesh() {
    let _v2 = V2::on();
    let raw = crate::comms_config::SerialProtocol::RawUart;
    let radio = Some("/dev/ttyRFD");
    assert_eq!(
        link_framing_for(&raw, "/dev/ttyRFD", radio, false),
        LinkFraming::V2,
        "the radio port with no RRLS mesh attached"
    );
    assert_eq!(
        link_framing_for(&raw, "/dev/ttyRFD", radio, true),
        LinkFraming::V2
    );
    assert_eq!(
        link_framing_for(&raw, "/dev/ttyUSB0", radio, false),
        LinkFraming::V1,
        "another serial link"
    );
    assert_eq!(
        link_framing_for(&raw, "/dev/ttyUSB0", None, false),
        LinkFraming::V1
    );
    slot_grid::set_link_version_for_test(LinkVersion::V1);
    assert_eq!(
        link_framing_for(&raw, "/dev/ttyRFD", radio, false),
        LinkFraming::V1
    );
}
