//! UART link: write state, the `UartComms` device, opening the port and filling the receive buffer.

use super::*;

// ======================================================================
//  Real Comms Implementation
// ======================================================================
// Match RF's damaged-frame recovery window. Track simulation time separately:
// slow instruction emulation must not expire valid frames using wall time.
pub(super) struct RawUartPartialStart {
    pub(super) header: [u8; RAW_UART_FRAME_HEADER_SIZE],
    pub(super) wall: Instant,
    pub(super) simulated_ms: Option<u64>,
}
/// The framing of a serial link: the radio link's (the link version in use)
/// on the AV-bay radio, whether or not an RRLS mesh is attached to it
/// (`recovery_attached`; GS_RRLS_ROLE=off attaches none), else version 1.
/// The radio link is the port the RFD profile was selected for.
pub(super) fn link_framing_for(
    protocol: &SerialProtocol,
    port: &str,
    radio_port: Option<&str>,
    recovery_attached: bool,
) -> LinkFraming {
    let radio = recovery_attached || radio_port == Some(port);
    if radio && matches!(protocol, SerialProtocol::RawUart) {
        LinkFraming::for_radio()
    } else {
        LinkFraming::V1
    }
}
pub(super) struct RawUartFrameWait {
    // Bytes still belonging to the last CRC-rejected frame. A new boundary
    // outside this prefix returns to ordinary partial-frame handling.
    pub(super) failed_prefix: usize,
    pub(super) started: Option<RawUartPartialStart>,
    pub(super) timeout: Duration,
    /// The link's framing (version 2 only on the radio link with link
    /// version 2 selected; see LinkFraming::for_radio).
    pub(super) framing: LinkFraming,
}
impl Default for RawUartFrameWait {
    fn default() -> Self {
        Self::for_baud(115_200)
    }
}
impl RawUartFrameWait {
    pub(super) fn for_baud(baud: u32) -> Self {
        let wire_ms = ((STREAM_PACKET_MAX_SIZE + RAW_UART_FRAME_HEADER_SIZE) as u64 * 10 * 1_000)
            .div_ceil(u64::from(baud.max(1)));
        Self {
            failed_prefix: 0,
            started: None,
            timeout: Duration::from_millis(wire_ms.saturating_add(500).max(2_000)),
            framing: LinkFraming::V1,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryEgressSelection {
    All,
    ModeReplyOnly,
    /// One settings framing offer or mode reply owed after a long wait.
    OwedSettings,
    PrimaryBackground,
    PrimaryBackgroundControls,
    PaidBudgetOnly,
}
/// An ordinary frame that waited this long for radio capacity may take one
/// bounded critical turn. Receipts and commands keep the air debt a little
/// ahead, so on a link they fill (faithful HITL: an unproven S5=10 pace and
/// a busy AV bay) the ordinary lane otherwise never became ready: a parked
/// schema chunk stayed counted as control and blocked recovery quiesce.
pub(super) const ORDINARY_STARVATION_MS: u64 = 1_000;
impl UartWriteState {
    /// Brings the station's air-turn gate up to date before a readiness
    /// check: the AV bay's last air, and whether the frame being admitted is
    /// one that is never held for a turn (ABORT, RR mesh control).
    pub(super) fn sync_turn(&mut self, bypass: bool, own: bool) {
        if let Some(cap) = self.radio_capacity.as_mut()
            && cap.turn_gated()
        {
            if let Some(at) = last_air_rx() {
                cap.note_air_rx(at);
            }
            if let Some(at) = last_av_bay_air() {
                cap.note_heard_source(rfd_capacity::HeardSource::AvBay, at);
            }
            // An RRLS that has taken over the AV bay transmits AV-bay traffic
            // as the station does, so it follows the station's turn rules.
            cap.set_turn_standby(self.relay_link && !crate::rrls::takeover_active());
            cap.set_turn_relaying(!self.relay_link && crate::rrls::primary_relaying());
            // Numbered gap slots on the locked turn grid (slot_grid): the
            // station's direct link and a standby RRLS. Relaying and takeover
            // keep the heard-gap rules.
            cap.set_turn_slot_owner(if !slot_grid::slots_enabled() {
                None
            } else if self.relay_link {
                (!crate::rrls::takeover_active()).then_some(slot_grid::SlotOwner::Rrls)
            } else {
                (!crate::rrls::primary_relaying()).then_some(slot_grid::SlotOwner::Station)
            });
            // The station's window: it runs on into the RRLS's slot only with
            // no RRLS heard and no Abort owed, and an owed Abort goes first.
            if !self.relay_link && slot_grid::slots_enabled() {
                let local = slot_grid::local_ms(Instant::now(), crate::simulation_clock_ms());
                let owed = abort_owed();
                let abort_first = owed
                    && slot_grid::grid_now(local)
                        .is_some_and(|(turn, _)| !slot_grid::abort_written_in(turn));
                cap.set_turn_slot_context(slot_grid::rrls_absent(local) && !owed, abort_first);
            }
            cap.set_turn_bypass(bypass);
            cap.set_turn_mesh_own(false);
            // A standby RRLS's own frames wait (bounded) for quiet air.
            cap.set_turn_sense(own, Instant::now(), crate::simulation_clock_ms());
        }
    }
    /// Whether the ordinary frame now asking has waited long enough for a
    /// critical turn; starts its wait otherwise.
    pub(super) fn ordinary_starved(&mut self, wall: Instant, clock: Option<u64>) -> bool {
        let since = *self.ordinary_waiting.get_or_insert((wall, clock));
        match (since.1, clock) {
            (Some(then), Some(now)) => now.saturating_sub(then) >= ORDINARY_STARVATION_MS,
            _ => {
                wall.saturating_duration_since(since.0)
                    >= Duration::from_millis(ORDINARY_STARVATION_MS)
            }
        }
    }
    /// Ordinary radio readiness: the normal airtime check, or one bounded
    /// critical turn once the frame has waited ORDINARY_STARVATION_MS.
    pub(super) fn ordinary_ready(
        &mut self,
        wall: Instant,
        clock: Option<u64>,
        close: bool,
    ) -> bool {
        let Some(cap) = self.radio_capacity.as_ref() else {
            return true;
        };
        if cap.ready_for(wall, clock, close) {
            return true;
        }
        let loan = cap.ready_for(wall, clock, true);
        !close && self.ordinary_starved(wall, clock) && loan
    }
}
/// Per-packet air overhead charged for bytes heard from other modems.
pub(super) const RADIO_HEARD_PACKET_OVERHEAD_BYTES: u64 = 16;
#[derive(Default)]
pub(super) struct UartWriteState {
    pub(super) radio_capacity: Option<rfd_capacity::Capacity>,
    /// Since when an ordinary frame has waited for radio capacity.
    pub(super) ordinary_waiting: Option<(Instant, Option<u64>)>,
    pub(super) heard_air: rfd_capacity::HeardAir,
    pub(super) cts_ready: bool,
    pub(super) retry_tracker: Option<sedsnet::router::RetryTracker>,
    pub(super) retry_peer_session: Option<Option<u32>>,
    #[cfg(target_os = "linux")]
    pub(super) wire: virtual_uart::WireDrain,
    /// An RRLS link: the turn gate stands by except during an RRLS takeover.
    pub(super) relay_link: bool,
    /// Since when a write of RR mesh control alone (HEALTH, READY, budget and
    /// RF-profile control) has waited for the station's turn gap.
    pub(super) mesh_control_held: Option<(Instant, Option<u64>)>,
    /// Abort-critical SDK packets (see `abort_critical_id`) this link has
    /// written: a link's first write of one is a new Abort there (see
    /// `UartWriteState::new_abort_write`), whatever other links carried it.
    pub(super) abort_written: VecDeque<u64>,
    /// The grid turn whose window end last wrote FEC repairs
    /// (`service_fec_flush`, once per turn).
    pub(super) fec_flush_turn: Option<u64>,
    /// FEC repairs this turn's writes completed, held for the end of the
    /// station's window, and their turn (radio_fec).
    pub(super) fec_held: Vec<Vec<u8>>,
    pub(super) fec_held_turn: Option<u64>,
}
impl UartWriteState {
    /// Repairs held at most per turn (a window carries a few writes).
    pub(super) const FEC_HELD_MAX: usize = 4;
    /// Holds a repair completed in `turn` for that turn's window end. Held
    /// repairs of an earlier turn are dropped: a repair goes in the window of
    /// the frames it protects or not at all.
    pub(super) fn fec_hold(&mut self, turn: u64, repair: Vec<u8>) {
        self.fec_drop_held_unless(Some(turn));
        self.fec_held_turn = Some(turn);
        if self.fec_held.len() >= Self::FEC_HELD_MAX {
            let oldest = self.fec_held.remove(0);
            radio_fec::note_skipped(oldest.len());
        }
        self.fec_held.push(repair);
    }
    /// Drops held repairs unless they belong to `turn`.
    pub(super) fn fec_drop_held_unless(&mut self, turn: Option<u64>) {
        if self.fec_held_turn != turn || turn.is_none() {
            for repair in self.fec_held.drain(..) {
                radio_fec::note_skipped(repair.len());
            }
            self.fec_held_turn = turn;
        }
    }
}
pub struct UartComms {
    #[cfg(target_os = "linux")]
    pub(super) inner: serialport::TTYPort,
    #[cfg(not(target_os = "linux"))]
    pub(super) inner: Box<dyn SerialPort>,
    pub(super) side_id: Option<RouterSideId>,
    pub(super) rx_buf: Vec<u8>,
    pub(super) raw_uart_frame_wait: RawUartFrameWait,
    pub(super) raw_uart_data_frames: VecDeque<Vec<u8>>,
    /// Bytes buffered behind each data frame in `raw_uart_data_frames` when
    /// it was decoded: they arrived after it, so its last byte reached the
    /// UART that many byte times before the read that delivered them.
    pub(super) raw_uart_data_trailing: VecDeque<usize>,
    /// `raw_uart_data_trailing` of the frame `try_take_packet` returned last.
    pub(super) last_take_trailing: usize,
    pub(super) radio_window_updates: VecDeque<RadioWindowUpdate>,
    pub(super) protocol: SerialProtocol,
    pub(super) recovery: Option<crate::rrls::Shared>,
    pub(super) write_lock: std::sync::Arc<std::sync::Mutex<UartWriteState>>,
    /// Raw-UART radio: air bytes received from other modems since the writer
    /// last charged them to its pacing (the channel is shared, half duplex).
    pub(super) heard_air: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub(super) baud_rate: u32,
    pub(super) hardware_flow_control: bool,
    pub(super) slow_start_deadline: Option<Instant>,
    /// When the newest received bytes were read: time sync receive stamp.
    pub(super) last_rx_read: Option<crate::telemetry_task::RxReadStamp>,
}
#[cfg(not(target_os = "linux"))]
pub(super) fn serial_open_baud(cfg: &SerialLinkConfig) -> u32 {
    #[cfg(target_os = "macos")]
    if macos_fixture_pty(
        &cfg.port,
        std::env::var("GS_SIMULATED_SERIAL_PTY").as_deref() == Ok("1"),
    ) {
        // serialport explicitly accepts baud 0 for PTYs, avoiding IOSSIOSPEED.
        // Retain cfg.baud_rate for framing deadlines and simulated wire pacing.
        return 0;
    }
    cfg.baud_rate as u32
}
#[cfg(target_os = "macos")]
pub(super) fn macos_fixture_pty(port: &str, simulator_enabled: bool) -> bool {
    simulator_enabled
        && port.strip_prefix("/dev/ttys").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}
#[cfg(all(test, target_os = "macos"))]
#[test]
pub(super) fn macos_pty_fixture_never_changes_a_hardware_ports_baud() {
    assert!(macos_fixture_pty("/dev/ttys023", true));
    for port in [
        "/dev/ttys023",
        "/dev/cu.usbserial-fixture",
        "/dev/tty.usbserial-fixture",
        "/dev/ttys",
        "/dev/ttysABC",
    ] {
        assert!(!macos_fixture_pty(port, false));
        if port != "/dev/ttys023" {
            assert!(!macos_fixture_pty(port, true));
        }
    }
}

impl UartComms {
    pub(super) fn observe_retry_peer_session(&self, session: Option<u32>) {
        let mut state = self.write_lock.lock().unwrap();
        if state.retry_peer_session.is_some_and(|old| old != session)
            && let Some(tracker) = &state.retry_tracker
            && let Err(error) = tracker.invalidate_generation()
        {
            log::warn!("radio retry fence unavailable: {error}");
        }
        state.retry_peer_session = Some(session);
    }
    pub(super) fn invalidate_retry_on_metadata(&self, bytes: &[u8]) {
        // A cheap envelope check keeps ordinary telemetry off this CRC/parse path.
        // Only a complete protocol-valid Leave proves a peer epoch change.
        if serialize::peek_envelope(bytes)
            .is_ok_and(|env| env.ty == sedsnet::config::DataType::DiscoveryLeave)
            && serialize::unpack_packet(bytes).is_ok_and(|packet| {
                packet.data_type() == sedsnet::config::DataType::DiscoveryLeave
                    && packet.payload().is_empty()
                    && !packet.sender().is_empty()
                    && packet
                        .endpoints()
                        .contains(&sedsnet::config::DataEndpoint::Discovery)
            })
            && let Some(tracker) = &self.write_lock.lock().unwrap().retry_tracker
            && let Err(error) = tracker.invalidate_generation()
        {
            log::warn!("radio retry fence unavailable: {error}");
        }
    }
    pub(super) fn poll_hardware_flow_control(&mut self) -> std::io::Result<bool> {
        if !self.hardware_flow_control {
            return Ok(true);
        }
        let ready = self.inner.read_clear_to_send();
        // Status errors must not leave an old CTS assertion authorizing TX.
        self.write_lock.lock().unwrap().cts_ready = ready.as_ref().copied().unwrap_or(false);
        ready.map_err(std::io::Error::other)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_scalar_limit(&self, limit: Option<usize>) -> Option<usize> {
        SCALAR_UART_WRITE_BUDGET.with(|slot| {
            let old = slot.get().map(|(_, n)| n);
            slot.set(limit.map(|n| (self.inner.as_raw_fd(), n)));
            old
        })
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn test_mesh_pty(inner: serialport::TTYPort, recovery: crate::rrls::Shared) -> Self {
        Self {
            inner,
            side_id: None,
            rx_buf: Vec::new(),
            raw_uart_frame_wait: RawUartFrameWait::default(),
            raw_uart_data_frames: VecDeque::new(),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::new(),
            protocol: SerialProtocol::RawUart,
            recovery: Some(recovery),
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: 115200,
            hardware_flow_control: false,
            slow_start_deadline: None,
            last_rx_read: None,
        }
    }
    /// Test hook: the station's shipped air turn gate on this writer.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn enable_turn_gate_for_test(&mut self, share_percent: u64) {
        let mut capacity =
            rfd_capacity::Capacity::new(64000, share_percent, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        self.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        self.enable_radio_capacity_control();
    }
    pub fn open(cfg: &SerialLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        let inner = serialport::new(&cfg.port, cfg.baud_rate as u32)
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(if cfg.hardware_flow_control {
                serialport::FlowControl::Hardware
            } else {
                serialport::FlowControl::None
            })
            .timeout(UART_STARTUP_TIMEOUT)
            .open_native()
            .context("failed to configure serial port")?;
        #[cfg(not(target_os = "linux"))]
        let inner = serialport::new(&cfg.port, serial_open_baud(cfg))
            .data_bits(serialport::DataBits::Eight)
            .parity(serialport::Parity::None)
            .stop_bits(serialport::StopBits::One)
            .flow_control(if cfg.hardware_flow_control {
                serialport::FlowControl::Hardware
            } else {
                serialport::FlowControl::None
            })
            .timeout(UART_STARTUP_TIMEOUT)
            .open()
            .context("failed to configure serial port")?;
        #[cfg(target_os = "linux")]
        configure_linux_raw_serial(
            inner.as_raw_fd(),
            cfg.baud_rate as u32,
            cfg.hardware_flow_control,
        )
        .context("failed to switch serial port into raw mode")?;
        let recovery = crate::rrls::attach(&cfg.port);
        let mut raw_uart_frame_wait = RawUartFrameWait::for_baud(cfg.baud_rate as u32);
        raw_uart_frame_wait.framing = link_framing_for(
            &cfg.protocol,
            &cfg.port,
            rfd_profile::radio_port(),
            recovery.is_some(),
        );
        Ok(Self {
            inner,
            side_id: None,
            rx_buf: Vec::with_capacity(STREAM_PACKET_MAX_SIZE),
            raw_uart_frame_wait,
            raw_uart_data_frames: VecDeque::with_capacity(16),
            raw_uart_data_trailing: VecDeque::new(),
            last_take_trailing: 0,
            radio_window_updates: VecDeque::with_capacity(8),
            protocol: cfg.protocol.clone(),
            recovery,
            write_lock: Default::default(),
            heard_air: Default::default(),
            baud_rate: cfg.baud_rate as u32,
            hardware_flow_control: cfg.hardware_flow_control,
            slow_start_deadline: Some(Instant::now() + UART_STARTUP_TIMEOUT),
            last_rx_read: None,
        })
    }
    pub(super) fn update_uart_timeout_mode(&mut self) -> std::io::Result<()> {
        if self
            .slow_start_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
            self.slow_start_deadline = None;
        }
        Ok(())
    }
    /// Raw-UART radio: count received bytes plus the modem's per-packet
    /// overhead (air packets of about 256 bytes) as air another modem used.
    pub(super) fn note_heard_air(&self, n: usize) {
        if matches!(self.protocol, SerialProtocol::RawUart) {
            note_air_rx_now();
            let n = n as u64;
            let air = n + RADIO_HEARD_PACKET_OVERHEAD_BYTES * n.div_ceil(256);
            self.heard_air
                .fetch_add(air, std::sync::atomic::Ordering::Relaxed);
        }
    }
    pub(super) fn fill_rx_buf(&mut self) -> std::io::Result<()> {
        let timeout = if self.slow_start_deadline.is_some() {
            UART_STARTUP_TIMEOUT
        } else {
            UART_NORMAL_TIMEOUT
        };
        self.fill_rx_buf_with_timeout(timeout)
    }
    pub(super) fn fill_rx_buf_with_timeout(&mut self, timeout: Duration) -> std::io::Result<()> {
        self.update_uart_timeout_mode()?;
        #[cfg(target_os = "linux")]
        {
            let mut scratch = [0u8; UART_READ_CHUNK_BYTES];
            match read_once_fd_with_poll(self.inner.as_raw_fd(), &mut scratch, timeout) {
                Ok(0) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Ok(n) => {
                    if self.slow_start_deadline.take().is_some() {
                        self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
                    }
                    maybe_log_raw_uart_read_outcome(
                        "read returned bytes",
                        self.rx_buf.len(),
                        Some(n),
                        &self.protocol,
                    );
                    self.rx_buf.extend_from_slice(&scratch[..n]);
                    self.last_rx_read = Some(crate::telemetry_task::RxReadStamp::now());
                    maybe_log_raw_uart_rx(&scratch[..n], &self.protocol);
                    self.note_heard_air(n);
                    Ok(())
                }
                Err(err) if is_idle_serial_timeout(&err) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Err(err) => {
                    maybe_log_raw_uart_read_error(&err, self.rx_buf.len(), &self.protocol);
                    Err(err)
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let original_timeout = if timeout != UART_NORMAL_TIMEOUT {
                let original = if self.slow_start_deadline.is_some() {
                    UART_STARTUP_TIMEOUT
                } else {
                    UART_NORMAL_TIMEOUT
                };
                self.inner.set_timeout(timeout)?;
                Some(original)
            } else {
                None
            };
            let mut scratch = [0u8; UART_READ_CHUNK_BYTES];
            let result = match self.inner.read(&mut scratch) {
                Ok(0) => {
                    maybe_log_raw_uart_read_outcome(
                        "read returned 0 bytes",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Ok(n) => {
                    if self.slow_start_deadline.take().is_some() {
                        self.inner.set_timeout(UART_NORMAL_TIMEOUT)?;
                    }
                    maybe_log_raw_uart_read_outcome(
                        "read returned bytes",
                        self.rx_buf.len(),
                        Some(n),
                        &self.protocol,
                    );
                    self.rx_buf.extend_from_slice(&scratch[..n]);
                    self.last_rx_read = Some(crate::telemetry_task::RxReadStamp::now());
                    maybe_log_raw_uart_rx(&scratch[..n], &self.protocol);
                    self.note_heard_air(n);
                    Ok(())
                }
                Err(err) if is_idle_serial_timeout(&err) => {
                    maybe_log_raw_uart_read_outcome(
                        "read timeout/wouldblock",
                        self.rx_buf.len(),
                        None,
                        &self.protocol,
                    );
                    Ok(())
                }
                Err(err) => {
                    maybe_log_raw_uart_read_error(&err, self.rx_buf.len(), &self.protocol);
                    Err(err)
                }
            };
            if let Some(original_timeout) = original_timeout {
                let _ = self.inner.set_timeout(original_timeout);
            }
            result
        }
    }
    pub(super) fn drain_recovery_frames(&mut self) -> TelemetryResult<()> {
        let shared = self.recovery.as_ref().unwrap().clone();
        {
            let mut mesh = shared.lock().unwrap();
            let now = mesh.now();
            while let Some((kind, payload)) = take_raw_uart_framed_payload_with_clock(
                &mut self.rx_buf,
                &mut self.raw_uart_frame_wait,
                Instant::now(),
                crate::simulation_clock_ms(),
            )? {
                if kind == RawUartFrameKind::Ascii {
                    continue;
                }
                // Radio test mode: a rejected frame was never heard.
                if !crate::radio_reject_test::admit_rx(&payload) {
                    continue;
                }
                note_heard_frame_of(&payload, kind == RawUartFrameKind::Command);
                if let Some(frame) = mesh.incoming(kind == RawUartFrameKind::Command, &payload, now)
                {
                    if frame.command {
                        if let Some(window) = parse_radio_window_update(&frame.bytes) {
                            self.radio_window_updates.push_back(window);
                        }
                    } else {
                        self.raw_uart_data_frames.push_back(frame.bytes);
                        self.raw_uart_data_trailing.push_back(self.rx_buf.len());
                    }
                }
            }
            mesh.tick(now);
            let session = mesh.operating_mode_session(now);
            drop(mesh);
            self.observe_retry_peer_session(session);
        }
        // RX never selects primary ordinary Mesh work independently of the
        // SDK TX backlog. The RRLS remains the sole owner of its Mesh egress.
        let minimum_priority = if shared.lock().unwrap().role == crate::rrls::Role::Primary {
            255
        } else {
            0
        };
        self.flush_recovery_output(minimum_priority)
    }
    pub(super) fn refresh_recovery_capacity(
        &self,
        state: &mut UartWriteState,
        wall: Instant,
        virtual_ms: Option<u64>,
    ) -> bool {
        let mut charge_heard = true;
        let requested = if let Some(shared) = self.recovery.as_ref() {
            let mut mesh = shared.lock().unwrap();
            if let Some(expected) = mesh.budget_expected_profile() {
                mesh.note_budget_effective(state.radio_capacity.as_ref().map(|cap| {
                    cap.effective_budget_snapshot(self.baud_rate, self.hardware_flow_control)
                }));
                let matches = self.baud_rate == expected.baud
                    && !self.hardware_flow_control
                    && state
                        .radio_capacity
                        .as_ref()
                        .is_some_and(|cap| cap.recovery_profile_matches(expected));
                if !mesh.budget_effective_transport(matches) {
                    return false;
                }
            }
            let now = mesh.now();
            charge_heard = mesh.charges_heard_air(now);
            mesh.recovery_air_share(now)
        } else {
            None
        };
        if let Some(capacity) = state.radio_capacity.as_mut() {
            // Pace for the copies the modems actually send (S5), not only
            // the profile's, while they differ.
            let link_cap = rfd_profile::active().and_then(|profile| {
                rfd_modem::link_share_cap_percent(
                    profile.modem.air_bps,
                    profile.transport.usable_air_bps,
                    rfd_modem::pacing_global_retries(),
                )
            });
            let requested = match link_cap {
                None => requested,
                Some(cap) => {
                    Some(requested.map_or(cap.min(capacity.default_share()), |r| r.min(cap)))
                }
            };
            capacity.apply_recovery_share(requested, wall, virtual_ms);
            let heard = self.heard_air.swap(0, std::sync::atomic::Ordering::Relaxed);
            if charge_heard {
                state.heard_air.charge(capacity, wall, virtual_ms, heard);
            } else {
                // A relaying RRLS: heard air is not charged, and no pending
                // charge carries over when relaying ends. The reset credit is
                // the normal ceiling, so the first charge afterwards takes no
                // more than the normal 150 ms credit (HEARD_CREDIT_MAX_US).
                state.heard_air = rfd_capacity::HeardAir::default();
            }
            crate::telemetry_task::set_radio_paced_bytes_per_s(capacity.paced_bytes_per_s());
        }
        true
    }
    pub(super) fn flush_recovery_output(&mut self, minimum_priority: u8) -> TelemetryResult<()> {
        self.flush_recovery_selection(minimum_priority, RecoveryEgressSelection::All)
    }
    pub(super) fn flush_recovery_selection(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<()> {
        self.flush_recovery_selection_counted(minimum_priority, selection)
            .map(|_| ())
    }
    pub(super) fn flush_recovery_selection_counted(
        &mut self,
        minimum_priority: u8,
        selection: RecoveryEgressSelection,
    ) -> TelemetryResult<BackgroundProgress> {
        let result = self.flush_recovery_selection_gated(minimum_priority, selection);
        // The mesh-control turn bypass covers only the frame being admitted.
        if let Some(cap) = self.write_lock.lock().unwrap().radio_capacity.as_mut() {
            cap.set_turn_bypass(false);
        }
        result
    }
}
