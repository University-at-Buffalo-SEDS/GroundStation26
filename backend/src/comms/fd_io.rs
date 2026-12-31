//! Low-level serial file-descriptor I/O, router queueing and radio test wiring.

use super::*;

/// Receive instant of a frame whose last byte was followed by
/// `trailing_bytes` more before the read at `read_ns` (8N1: 10 bit times each).
pub(super) fn frame_rx_ns(read_ns: u64, trailing_bytes: usize, baud: u32) -> u64 {
    if baud == 0 {
        return read_ns;
    }
    let after = (trailing_bytes as u64).saturating_mul(10_000_000_000) / u64::from(baud);
    read_ns.saturating_sub(after)
}
#[cfg(any(target_os = "linux", test))]
pub(super) fn queue_uart_router_payload(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    protocol: &SerialProtocol,
    packet_tap: &mut dyn FnMut(&Packet),
) -> TelemetryResult<()> {
    queue_uart_router_payload_at(router, side_id, payload, protocol, packet_tap, None)
}
/// As `queue_uart_router_payload`, with the instant the bytes were read
/// (router clock ns): the receive stamp of a time sync exchange.
pub(super) fn queue_uart_router_payload_at(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    protocol: &SerialProtocol,
    packet_tap: &mut dyn FnMut(&Packet),
    rx_ns: Option<u64>,
) -> TelemetryResult<()> {
    if std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()
        && let Ok(packet) = serialize::unpack_packet(payload)
        && packet.data_type() == sedsnet::config::DataType::ReliableAck
    {
        log::info!(
            "full-bay ACK transport RX side={side_id} sim={:?} source_ms={} owners={:?} receipt={:02x?}",
            crate::simulation_clock_ms(),
            packet.timestamp(),
            serialize::peek_envelope(payload).map(|envelope| envelope.target_senders),
            packet.payload()
        );
    }
    maybe_log_raw_uart_decoded(payload, protocol);
    maybe_log_raw_uart_router_queue_before(payload, protocol);
    tap_non_groundstation_gps_payload(payload, packet_tap);
    // A busy or full ingress queue keeps the frame for the next pass.
    ingress_hold::queue(router, side_id, payload, rx_ns)?;
    maybe_log_raw_uart_router_queue_after(payload, protocol);
    Ok(())
}
#[cfg(any(target_os = "linux", test))]
pub(super) fn queue_i2c_router_payload(
    router: &Router,
    side_id: RouterSideId,
    payload: &[u8],
    packet_tap: &mut dyn FnMut(&Packet),
) -> TelemetryResult<bool> {
    let Some((header, data)) = parse_link_frame(payload) else {
        return Ok(false);
    };
    if header != (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1) || data.is_empty() {
        return Ok(false);
    }
    queue_uart_router_payload(router, side_id, data, &SerialProtocol::RawUart, packet_tap)?;
    Ok(true)
}
#[cfg(target_os = "linux")]
pub(super) fn linux_baud_rate_constant(baud: u32) -> Option<libc::speed_t> {
    match baud {
        9600 => Some(libc::B9600),
        19_200 => Some(libc::B19200),
        38_400 => Some(libc::B38400),
        57_600 => Some(libc::B57600),
        115_200 => Some(libc::B115200),
        230_400 => Some(libc::B230400),
        _ => None,
    }
}
#[cfg(target_os = "linux")]
pub(super) fn configure_linux_raw_serial(
    fd: RawFd,
    baud: u32,
    hardware_flow_control: bool,
) -> std::io::Result<()> {
    let baud = linux_baud_rate_constant(baud).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unsupported baud rate for raw serial mode: {baud}"),
        )
    })?;

    // Match the Python test script exactly: raw mode, local receiver enabled,
    // nonblocking reads, and no termios-side inter-byte timers.
    unsafe {
        let mut tty: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }

        tty.c_iflag = 0;
        tty.c_oflag = 0;
        tty.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CSIZE | libc::CRTSCTS);
        tty.c_cflag |= libc::CS8 | libc::CREAD | libc::CLOCAL;
        if hardware_flow_control {
            tty.c_cflag |= libc::CRTSCTS;
        }
        tty.c_lflag = 0;
        tty.c_cc[libc::VMIN] = 0;
        tty.c_cc[libc::VTIME] = 0;

        if libc::cfsetispeed(&mut tty, baud) != 0 || libc::cfsetospeed(&mut tty, baud) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::tcsetattr(fd, libc::TCSANOW, &tty) != 0 {
            return Err(std::io::Error::last_os_error());
        }

        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    Ok(())
}
// Test-only syscall pressure: bytes still go through the real PTY. Limit the
// accepted prefix deterministically instead of racing the kernel's tty worker.
#[cfg(all(test, target_os = "linux"))]
thread_local! {
    pub(super) static SCALAR_UART_WRITE_BUDGET: std::cell::Cell<Option<(RawFd, usize)>> = const { std::cell::Cell::new(None) };
    // Deterministic test observation after a REAL accepted syscall prefix.
    // Single use, thread local and bounded; no production scheduling hook.
    pub(super) static SCALAR_UART_AFTER_WRITE_PAUSE: std::cell::RefCell<Option<(std::sync::mpsc::SyncSender<usize>, std::sync::mpsc::Receiver<()>)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(target_os = "linux")]
pub(super) fn write_once_fd(fd: RawFd, bytes: &[u8]) -> std::io::Result<usize> {
    #[cfg(test)]
    let bytes = {
        let limit = SCALAR_UART_WRITE_BUDGET.with(|slot| {
            slot.get()
                .filter(|(target, _)| *target == fd || *target == -1)
                .map(|(_, remaining)| remaining)
        });
        match limit {
            Some(0) => return Err(std::io::ErrorKind::WouldBlock.into()),
            Some(remaining) => &bytes[..bytes.len().min(remaining)],
            None => bytes,
        }
    };
    let written = unsafe { libc::write(fd, bytes.as_ptr() as *const _, bytes.len()) };
    if written < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(err);
    }
    #[cfg(test)]
    if let Some((accepted, resume)) =
        SCALAR_UART_AFTER_WRITE_PAUSE.with(|slot| slot.borrow_mut().take())
    {
        accepted
            .send(written as usize)
            .map_err(std::io::Error::other)?;
        resume
            .recv_timeout(Duration::from_secs(2))
            .map_err(std::io::Error::other)?;
    }
    #[cfg(test)]
    SCALAR_UART_WRITE_BUDGET.with(|slot| {
        if let Some((target, remaining)) = slot
            .get()
            .filter(|(target, _)| *target == fd || *target == -1)
        {
            slot.set(Some((target, remaining.saturating_sub(written as usize))));
        }
    });
    Ok(written as usize)
}
/// Count accepted std::Write bytes even when a later write/flush fails.
/// Keep flush at the call site, matching the original write_all/flush order.
#[cfg(any(not(target_os = "linux"), test))]
pub(super) fn write_all_std_counted<W: Write + ?Sized>(
    writer: &mut W,
    mut bytes: &[u8],
    accepted: &mut usize,
) -> std::io::Result<()> {
    *accepted = 0;
    while !bytes.is_empty() {
        match writer.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                *accepted += n;
                bytes = &bytes[n..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
#[cfg(target_os = "linux")]
pub(super) fn write_all_fd_with_poll(
    fd: RawFd,
    bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    write_all_fd_with_poll_counted(fd, bytes, timeout, &mut 0)
}
#[cfg(target_os = "linux")]
pub(super) fn write_all_fd_with_poll_counted(
    fd: RawFd,
    bytes: &[u8],
    timeout: Duration,
    accepted: &mut usize,
) -> std::io::Result<()> {
    *accepted = 0;
    let mut deadline = Instant::now() + timeout;
    let mut written_total = 0usize;

    while written_total < bytes.len() {
        match write_once_fd(fd, &bytes[written_total..]) {
            Ok(0) => {}
            Ok(n) => {
                written_total += n;
                *accepted = written_total;
                // A started frame is finished: on EAGAIN wait for the UART
                // to drain and resume. Abandoning it would leave a prefix on
                // the wire and the retry would send the whole frame again.
                // Bounded by the rest of the frame's wire time plus margin.
                let rest = (bytes.len() - written_total) as u64;
                deadline = Instant::now()
                    + timeout.max(UART_PARTIAL_WRITE_RESUME + Duration::from_micros(rest * 100));
                continue;
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err),
        }

        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "short raw UART tx write: wrote {written_total} of {} bytes",
                    bytes.len()
                ),
            ));
        }

        let remaining = deadline.saturating_duration_since(now);
        let timeout_ms = remaining.as_millis().clamp(0, i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        loop {
            let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!(
                        "short raw UART tx write: wrote {written_total} of {} bytes",
                        bytes.len()
                    ),
                ));
            }
            break;
        }
    }

    Ok(())
}
#[cfg(target_os = "linux")]
pub(super) fn drain_fd_with_timeout(fd: RawFd, timeout: Duration) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if unsafe { libc::tcdrain(fd) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if simulated_serial_pty() && err.raw_os_error() == Some(libc::EIO) {
            // Renode's PTY backend can report EIO from tcdrain after accepting
            // the complete write. A physical UART must still surface EIO.
            return Ok(());
        }
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out draining raw UART tx",
            ));
        }
    }
}
#[cfg(target_os = "linux")]
pub(super) fn uart_wire_timeout(len: usize, baud_rate: u32) -> Duration {
    let baud = u64::from(baud_rate.max(1));
    let wire_ms = (len as u64 * 10 * 1_000).div_ceil(baud);
    Duration::from_millis(wire_ms.saturating_add(50).max(100))
}
#[cfg(target_os = "linux")]
pub(super) fn read_once_fd_with_poll(
    fd: RawFd,
    buf: &mut [u8],
    timeout: Duration,
) -> std::io::Result<usize> {
    let timeout_ms = timeout.as_millis().clamp(0, i32::MAX as u128) as i32;
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        let rc = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(0);
        }

        let read_len = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if read_len < 0 {
            let err = std::io::Error::last_os_error();
            if simulated_serial_pty() && err.raw_os_error() == Some(libc::EIO) {
                // A Renode PTY briefly reports EIO while its UART backend is
                // between synchronized virtual-time quanta. Treat that as an
                // idle poll instead of tearing down the comms worker.
                return Ok(0);
            }
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(read_len as usize);
    }
}
#[cfg(target_os = "linux")]
pub(super) fn simulated_serial_pty() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GS_SIMULATED_SERIAL_PTY").ok().as_deref() == Some("1"))
}
#[cfg(test)]
thread_local! {
    /// Every radio TX check refusal on this thread: (gate, an Abort's
    /// FLIGHT_STATE=15).
    pub(super) static GATE_REFUSALS_FOR_TEST: std::cell::RefCell<Vec<(&'static str, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// Sim/trace only (GS_SIM_TRACE_RELIABLE): which radio TX check held a
/// frame back, at most once per check per 100 ms of simulated (or wall) time.
pub(super) fn trace_radio_gate_refusal(
    gate: &'static str,
    priority: u8,
    payload: &[u8],
    detail: impl FnOnce() -> String,
) {
    #[cfg(test)]
    GATE_REFUSALS_FOR_TEST.with(|seen| {
        seen.borrow_mut()
            .push((gate, is_abort_flight_state(payload)))
    });
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("GS_SIM_TRACE_RELIABLE").is_some()) {
        return;
    }
    const GATES: [&str; 5] = [
        "cts",
        "recovery_capacity",
        "control_capacity",
        "ordinary_capacity",
        "wire_quiet",
    ];
    static LAST: [std::sync::atomic::AtomicU64; 5] =
        [const { std::sync::atomic::AtomicU64::new(u64::MAX) }; 5];
    let Some(slot) = GATES.iter().position(|name| *name == gate) else {
        return;
    };
    let now = crate::simulation_clock_ms().unwrap_or_else(unix_now_ms);
    let last = LAST[slot].load(std::sync::atomic::Ordering::Relaxed);
    if last != u64::MAX && now.saturating_sub(last) < 100 {
        return;
    }
    LAST[slot].store(now, std::sync::atomic::Ordering::Relaxed);
    log::info!(
        "full-bay radio gate held side=rocket_comms gate={gate} sim={:?} priority={priority} len={} type={:?}{}",
        crate::simulation_clock_ms(),
        payload.len(),
        serialize::peek_frame_info_unchecked(payload).map(|info| info.envelope.ty),
        detail()
    );
}
pub(super) fn is_idle_serial_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}
pub(super) fn raw_uart_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("GS_RAW_UART_DEBUG").ok().as_deref() == Some("1"))
}
pub(super) fn unix_now_ms() -> u64 {
    match SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as u64,
        Err(_) => 0,
    }
}
pub(super) fn radio_test_wire_with(
    framed: &[u8],
    mut admit: impl FnMut(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let mut kept = Vec::with_capacity(framed.len());
    let mut at = 0;
    while at < framed.len() {
        // Link framing v2: the test judges the frame in version 1's terms.
        if let Some(header) = link_frame_v2::Header::decode(&framed[at..]) {
            let end = at + link_frame_v2::HEADER_BYTES + header.len;
            let Some(payload) = framed.get(at + link_frame_v2::HEADER_BYTES..end) else {
                break;
            };
            let admitted = match link_frame_v2::decode_to_v1_body(&header, payload) {
                link_frame_v2::V1Body::Data(body) | link_frame_v2::V1Body::Command(body) => {
                    admit(&body)
                }
                link_frame_v2::V1Body::Ascii(_) | link_frame_v2::V1Body::Drop => false,
            };
            if admitted {
                kept.extend_from_slice(&framed[at..end]);
            }
            at = end;
            continue;
        }
        let Some(header) = framed.get(at..at + RAW_UART_FRAME_HEADER_SIZE) else {
            break;
        };
        let sync = matches!(
            (header[0], header[1]),
            (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1)
                | (RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1)
        );
        let end = at
            + RAW_UART_FRAME_HEADER_SIZE
            + usize::from(u16::from_le_bytes([header[2], header[3]]));
        if !sync || end > framed.len() {
            break;
        }
        if admit(&framed[at + RAW_UART_FRAME_HEADER_SIZE..end]) {
            kept.extend_from_slice(&framed[at..end]);
        }
        at = end;
    }
    (kept.len() != framed.len()).then_some(kept)
}
/// Writes `framed` to the radio with `write`, minus what the radio test
/// rejects. A rejected frame is lost on the air: on success every byte of
/// `framed` counts as accepted, so pacing, packet contracts and SDK delivery
/// see a frame that was sent and never arrived.
pub(super) fn write_radio_counted(
    recovery: bool,
    framed: &[u8],
    accepted: &mut usize,
    write: impl FnOnce(&[u8], &mut usize) -> std::io::Result<()>,
) -> std::io::Result<()> {
    write_radio_kept(radio_test_wire(recovery, framed), framed, accepted, write)
}
pub(super) fn write_radio_kept(
    kept: Option<Vec<u8>>,
    framed: &[u8],
    accepted: &mut usize,
    write: impl FnOnce(&[u8], &mut usize) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Some(kept) = kept else {
        return write(framed, accepted);
    };
    let mut sent = 0;
    let result = if kept.is_empty() {
        Ok(())
    } else {
        write(&kept, &mut sent)
    };
    *accepted = if result.is_ok() {
        framed.len()
    } else {
        sent.min(framed.len())
    };
    result
}
pub(super) fn hex_preview(bytes: &[u8], limit: usize) -> String {
    let preview = bytes
        .iter()
        .take(limit)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bytes.len() > limit {
        format!("{preview} ...")
    } else {
        preview
    }
}
pub(super) fn start_write_leases(
    leases: &[sedsnet::router::PackedWriteLease],
) -> std::io::Result<()> {
    let leases: Vec<_> = leases.iter().collect();
    match sedsnet::router::PackedWriteLease::try_start_batch(&leases) {
        Ok(sedsnet::router::WriteStart::Ready) => Ok(()),
        Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
        Err(error) => Err(std::io::Error::other(error.to_string())),
    }
}
pub(super) fn report_write_leases_drained(leases: &[sedsnet::router::PackedWriteLease]) {
    for lease in leases {
        if let Err(error) = lease.report_drained() {
            log::warn!("radio write progress unavailable: {error}");
        }
    }
}
