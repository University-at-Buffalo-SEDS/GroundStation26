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
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
/// carry is refused (SizeRefused, not a wait) and counted once, never
/// written past its deadline; nothing reaches the wire.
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
    assert!(slot_grid::is_size_refusal(error.as_ref()), "{error}");
    assert_eq!(slot_grid::mesh_status().size_refusals, before + 1);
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

/// An ABORT of `counted` bytes as the writer counts it on v2 (its SEDSnet
/// frame, the 1 B RR marker and the 5 B header); `ts` keeps packet IDs apart.
#[cfg(target_os = "linux")]
fn abort_of_counted_size(counted: usize, ts: u64) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    let pack = |reason: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("ABORT")],
                "GS",
                ts,
                std::sync::Arc::from(reason),
            )
            .unwrap(),
        )
        .to_vec()
    };
    // Varied text (a run of one letter compresses and would not grow): the
    // first length whose frame is `counted` B as the writer counts it.
    let mut seed = 0x2545_f491_u32;
    let mut reason = b"SEDS_MANUAL_ABORT_V1:".to_vec();
    for _ in 0..400 {
        let frame = pack(&reason);
        let size =
            frame.len() + crate::rrls::RR_SELF_CHECKED_OVERHEAD + link_frame_v2::HEADER_BYTES;
        if size == counted {
            return frame;
        }
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        reason.push(b'!' + (seed >> 16) as u8 % 94);
    }
    panic!("no reason length gives {counted} B");
}

/// Reviewer M3 (rows A2, A4): on the real writer and the locked v2 grid, a
/// real Abort-critical write of 183 B goes while its own bytes end by 200 ms
/// (up to 139 ms into the turn), waits (WouldBlock) at 140 ms and goes at the
/// next window's opening; it is never refused for size.
#[test]
#[cfg(target_os = "linux")]
fn a_real_abort_write_is_admitted_by_its_actual_size_on_the_v2_grid() {
    if !in_child("a_real_abort_write_is_admitted_by_its_actual_size_on_the_v2_grid") {
        return;
    }
    let _v2 = V2::on();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(20)).unwrap();
    let (mut uart, _mesh, _) = recovery_uart_fixture(port);
    uart.raw_uart_frame_wait.framing = LinkFraming::V2;
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16)
            .with_turn_period(slot_grid::PLAN_V2.grid.period_ms);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let mut read_all = || {
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    };
    // Sends at `phase` ms into turn `turn` of the locked grid (re-locked on
    // each call: the wall clock moves; it can only move later).
    let mut send_at = |turn: u64, phase: u64, frame: &[u8]| {
        let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
        slot_grid::lock_grid_for_test(Some((local, 250 * turn + phase)));
        let result = uart.send_data_with_priority(frame, u8::MAX);
        if let Err(error) = &result {
            assert!(
                !slot_grid::is_size_refusal(error.as_ref()),
                "an Abort-critical write was refused for size: {error}"
            );
            assert_ne!(
                error
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(std::io::ErrorKind::InvalidInput),
                "an Abort-critical write was refused: {error}"
            );
        }
        result
    };
    let would_block = |result: &Result<(), Box<dyn Error + Send + Sync>>| {
        result.as_ref().err().and_then(|error| {
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind)
        }) == Some(std::io::ErrorKind::WouldBlock)
    };
    // 139 ms into the turn: its 183 B still end on air by 200 ms. (A retry
    // only when the wall clock crossed into 140 between lock and check.)
    let first = abort_of_counted_size(183, 1);
    let mut result = send_at(4, 139, &first);
    for _ in 0..20 {
        if !would_block(&result) {
            break;
        }
        result = send_at(4, 139, &first);
    }
    assert!(result.is_ok(), "admitted at 139 ms: {result:?}");
    let wire = read_all();
    assert_eq!(wire.len(), first.len() + link_frame_v2::HEADER_BYTES);
    assert_eq!(wire[0], link_frame_v2::SYNC_SEDSNET);
    assert_eq!(&wire[link_frame_v2::HEADER_BYTES..], &first[..]);
    // Let the modem model drain the first write.
    std::thread::sleep(Duration::from_millis(300));
    // 140 ms: it would end past 200 ms. It waits, never refused.
    let second = abort_of_counted_size(183, 2);
    let result = send_at(8, 140, &second);
    assert!(would_block(&result), "held at 140 ms: {result:?}");
    for phase in [160, 200, 249] {
        assert!(
            would_block(&send_at(8, phase, &second)),
            "held at {phase} ms"
        );
    }
    assert!(read_all().is_empty(), "nothing written after 139 ms");
    // The next window's opening: it goes.
    let result = send_at(9, slot_grid::PLAN_V2.plan.station_open_ms, &second);
    assert!(result.is_ok(), "next window: {result:?}");
    let wire = read_all();
    assert_eq!(&wire[link_frame_v2::HEADER_BYTES..], &second[..]);
    // An Abort-critical write larger than the window to the shared deadline
    // (none ships; coordinator follow-up): never refused, never held for
    // ever. It goes early in the next window, late, and is logged.
    std::thread::sleep(Duration::from_millis(300));
    let largest = slot_grid::PLAN_V2.largest_write(SlotOwner::Station, true, false) as usize;
    let huge = abort_of_counted_size(largest + 23, 3);
    let late_before = slot_grid::late_abort_writes_for_test();
    let refusals_before = slot_grid::mesh_status().size_refusals;
    assert!(would_block(&send_at(12, 140, &huge)), "held past 125 ms");
    let result = send_at(13, slot_grid::PLAN_V2.plan.station_open_ms, &huge);
    assert!(result.is_ok(), "goes late at the opening: {result:?}");
    let wire = read_all();
    assert_eq!(&wire[link_frame_v2::HEADER_BYTES..], &huge[..]);
    assert_eq!(slot_grid::late_abort_writes_for_test(), late_before + 1);
    assert_eq!(slot_grid::mesh_status().size_refusals, refusals_before);
}

/// Reviewer M2 / LOW (row A4): a mesh write no window of the link can carry
/// (here a standby RRLS's 256 B command proxy against its 200 B slot) is
/// dropped once with one log line and one count, not held at the head of the
/// queue and refused every turn; nothing reaches the wire.
#[test]
#[cfg(target_os = "linux")]
fn an_oversize_mesh_write_is_dropped_once_on_the_v2_grid() {
    if !in_child("an_oversize_mesh_write_is_dropped_once_on_the_v2_grid") {
        return;
    }
    let _v2 = V2::on();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(5)).unwrap();
    let mesh = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Rrls,
        1,
    )));
    let mut uart = UartComms::test_mesh_pty(port, mesh.clone());
    uart.raw_uart_frame_wait.framing = LinkFraming::V2;
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16)
            .with_turn_period(slot_grid::PLAN_V2.grid.period_ms);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    crate::rrls::set_takeover_for_test(false);
    let mut payload = vec![0; crate::command_proxy::MAX_WIRE];
    payload[..4].copy_from_slice(b"CP\x01\x00");
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        assert!(mesh.queue_command_proxy(&payload, now));
    }
    let before = slot_grid::mesh_status().size_refusals;
    let dropped_before = mesh.lock().unwrap().dropped_frames_for_test();
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    for step in 0..60u64 {
        // In and around the RRLS's slot of successive turns.
        let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
        slot_grid::lock_grid_for_test(Some((local, 250 * step + 185 + step % 20)));
        let _ = uart.flush_recovery_output(0);
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        slot_grid::mesh_status().size_refusals,
        before + 1,
        "counted once"
    );
    assert_eq!(
        mesh.lock().unwrap().dropped_frames_for_test(),
        dropped_before + 1,
        "dropped once"
    );
    assert!(
        !out.windows(4).any(|w| w == b"CP\x01\x00"),
        "the oversize write never reached the wire"
    );
}

/// The layout of a sealed command-proxy Abort request with an actor of
/// `actor` bytes (command_proxy::wire::seal); the signature is filler.
fn proxy_abort_request(actor: usize) -> Vec<u8> {
    let mut wire = b"CP\x01\x02".to_vec();
    wire.resize(68, 0x11);
    wire.push(0);
    wire.push(actor as u8);
    wire.extend(std::iter::repeat_n(b'u', actor));
    wire.extend([0, 5]);
    wire.extend(b"Abort");
    wire.extend([0x5a; 64]);
    wire
}

/// Coordinator re-review (row A4, a manual ABORT always goes through): an
/// RRLS operator's manual Abort travels as a command-proxy request in
/// HOST_CONTROL. With the longest actor (64 B) it is larger than the RRLS's
/// 200 B slot: the late path is needed, and it is taken.
#[test]
fn the_largest_proxy_abort_needs_the_late_path_on_the_v2_rrls_slot() {
    let counted = |actor: usize| {
        proxy_abort_request(actor).len()
            + crate::rrls::RR_CRC_OVERHEAD
            + link_frame_v2::HEADER_BYTES
    };
    assert_eq!(
        proxy_abort_request(64).len(),
        crate::command_proxy::MAX_ABORT_REQUEST_WIRE
    );
    let slot = slot_grid::PLAN_V2.largest_write(SlotOwner::Rrls, false, false) as usize;
    assert_eq!(counted(64), 215);
    assert!(
        counted(64) > slot,
        "the largest proxy Abort exceeds the slot"
    );
    assert!(
        counted(49) <= slot && counted(50) > slot,
        "actors up to 49 B fit"
    );
}

/// Coordinator re-review: a manual Abort from an RRLS operator with a 64 B
/// username is never dropped for size on v2; it goes at the slot's opening
/// (late, logged) and reaches the wire.
#[test]
#[cfg(target_os = "linux")]
fn a_proxy_abort_with_the_longest_username_is_never_dropped_on_v2() {
    if !in_child("a_proxy_abort_with_the_longest_username_is_never_dropped_on_v2") {
        return;
    }
    let _v2 = V2::on();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(5)).unwrap();
    let mesh = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Rrls,
        1,
    )));
    let mut uart = UartComms::test_mesh_pty(port, mesh.clone());
    uart.raw_uart_frame_wait.framing = LinkFraming::V2;
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16)
            .with_turn_period(slot_grid::PLAN_V2.grid.period_ms);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    crate::rrls::set_takeover_for_test(false);
    let payload = proxy_abort_request(64);
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        assert!(mesh.queue_command_proxy(&payload, now));
    }
    let refusals = slot_grid::mesh_status().size_refusals;
    let dropped = mesh.lock().unwrap().dropped_frames_for_test();
    let late = slot_grid::late_abort_writes_for_test();
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    for step in 0..60u64 {
        // In and around the RRLS's slot of successive turns.
        let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
        slot_grid::lock_grid_for_test(Some((local, 250 * step + 185 + step % 20)));
        let _ = uart.flush_recovery_output(0);
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        if out.windows(payload.len()).any(|w| w == &payload[..]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        out.windows(payload.len()).any(|w| w == &payload[..]),
        "the proxy Abort reached the wire"
    );
    assert_eq!(
        slot_grid::mesh_status().size_refusals,
        refusals,
        "never refused"
    );
    assert_eq!(
        mesh.lock().unwrap().dropped_frames_for_test(),
        dropped,
        "never dropped"
    );
    assert_eq!(
        slot_grid::late_abort_writes_for_test(),
        late + 1,
        "sent late, logged"
    );
}
