//! Pico-Fi slot-based I2C link (`I2cComms`).

use super::*;

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
pub(super) struct I2cMailboxSlot {
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) transfer_id: u16,
    pub(super) offset: u32,
    pub(super) total_len: u32,
    pub(super) data: Vec<u8>,
}
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(super) struct I2cRxAssembly {
    pub(super) kind: u8,
    pub(super) transfer_id: u16,
    pub(super) total_len: usize,
    pub(super) next_offset: usize,
    pub(super) payload: Vec<u8>,
    pub(super) last_activity_at: Instant,
}
#[cfg(target_os = "linux")]
impl I2cRxAssembly {
    pub(super) fn new(slot: &I2cMailboxSlot) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if slot.flags & I2C_FLAG_START == 0 {
            return Err(std::io::Error::other("i2c transfer must start with START flag").into());
        }
        if slot.offset != 0 {
            return Err(std::io::Error::other("i2c transfer start must have offset 0").into());
        }
        let total_len = slot.total_len as usize;
        if total_len > STREAM_PACKET_MAX_SIZE {
            return Err(std::io::Error::other("i2c transfer exceeds max packet size").into());
        }
        if total_len < slot.data.len() {
            return Err(
                std::io::Error::other("i2c transfer total length smaller than first slot").into(),
            );
        }
        let mut payload = Vec::with_capacity(total_len);
        payload.extend_from_slice(&slot.data);
        Ok(Self {
            kind: slot.kind,
            transfer_id: slot.transfer_id,
            total_len,
            next_offset: slot.data.len(),
            payload,
            last_activity_at: Instant::now(),
        })
    }

    pub(super) fn push(
        &mut self,
        slot: &I2cMailboxSlot,
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        self.push_at(slot, Instant::now())
    }

    pub(super) fn push_at(
        &mut self,
        slot: &I2cMailboxSlot,
        now: Instant,
    ) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        if slot.kind != self.kind {
            return Err(std::io::Error::other("i2c transfer kind changed mid-stream").into());
        }
        if slot.transfer_id != self.transfer_id {
            return Err(std::io::Error::other("i2c transfer id changed mid-stream").into());
        }
        if slot.offset as usize != self.next_offset {
            return Err(std::io::Error::other(format!(
                "i2c transfer offset mismatch: expected {} got {}",
                self.next_offset, slot.offset
            ))
            .into());
        }
        if self.payload.len() + slot.data.len() > self.total_len {
            return Err(
                std::io::Error::other("i2c transfer exceeded declared total length").into(),
            );
        }
        if slot.offset != 0 {
            self.payload.extend_from_slice(&slot.data);
            self.next_offset += slot.data.len();
        }
        self.last_activity_at = now;
        if slot.flags & I2C_FLAG_END != 0 {
            if self.payload.len() != self.total_len {
                return Err(std::io::Error::other(format!(
                    "i2c transfer ended early: expected {} bytes got {}",
                    self.total_len,
                    self.payload.len()
                ))
                .into());
            }
            return Ok(Some(std::mem::take(&mut self.payload)));
        }
        Ok(None)
    }

    pub(super) fn inactive_at(&self, now: Instant) -> bool {
        now.duration_since(self.last_activity_at) >= I2C_PARTIAL_PACKET_TIMEOUT
    }
}
#[cfg(target_os = "linux")]
pub(super) fn encode_i2c_slot(
    kind: u8,
    flags: u8,
    transfer_id: u16,
    offset: u32,
    total_len: u32,
    data: &[u8],
) -> [u8; I2C_SLOT_SIZE] {
    let mut raw = [0u8; I2C_SLOT_SIZE];
    let data_len = data.len().min(I2C_SLOT_PAYLOAD_SIZE);
    raw[0] = I2C_SLOT_MAGIC_0;
    raw[1] = I2C_SLOT_MAGIC_1;
    raw[2] = I2C_SLOT_VERSION;
    raw[3] = kind;
    raw[4] = flags;
    raw[5] = 0;
    raw[6..10].copy_from_slice(&offset.to_le_bytes());
    raw[10..14].copy_from_slice(&total_len.to_le_bytes());
    raw[14..16].copy_from_slice(&(data_len as u16).to_le_bytes());
    raw[16..18].copy_from_slice(&transfer_id.to_le_bytes());
    raw[I2C_SLOT_HEADER_SIZE..I2C_SLOT_HEADER_SIZE + data_len].copy_from_slice(&data[..data_len]);
    raw
}
#[cfg(target_os = "linux")]
pub(super) fn decode_i2c_slot(
    raw: &[u8; I2C_SLOT_SIZE],
) -> Result<Option<I2cMailboxSlot>, Box<dyn Error + Send + Sync>> {
    let all_zero = raw.iter().all(|byte| *byte == 0x00);
    let all_ff = raw.iter().all(|byte| *byte == 0xFF);
    if all_zero || all_ff {
        return Ok(None);
    }
    if raw[0] != I2C_SLOT_MAGIC_0 || raw[1] != I2C_SLOT_MAGIC_1 {
        return Err(std::io::Error::other(format!(
            "invalid i2c slot magic: {:02x} {:02x}",
            raw[0], raw[1]
        ))
        .into());
    }
    if raw[2] != I2C_SLOT_VERSION {
        return Err(
            std::io::Error::other(format!("unsupported i2c slot version: {}", raw[2])).into(),
        );
    }
    let kind = raw[3];
    if kind == I2C_KIND_IDLE {
        return Ok(None);
    }
    let flags = raw[4];
    let offset = u32::from_le_bytes(raw[6..10].try_into().unwrap());
    let total_len = u32::from_le_bytes(raw[10..14].try_into().unwrap());
    let data_len = u16::from_le_bytes(raw[14..16].try_into().unwrap()) as usize;
    let transfer_id = u16::from_le_bytes(raw[16..18].try_into().unwrap());
    if data_len > I2C_SLOT_PAYLOAD_SIZE {
        return Err(
            std::io::Error::other(format!("invalid i2c slot payload length: {data_len}")).into(),
        );
    }
    let data = raw[I2C_SLOT_HEADER_SIZE..I2C_SLOT_HEADER_SIZE + data_len].to_vec();
    Ok(Some(I2cMailboxSlot {
        kind,
        flags,
        transfer_id,
        offset,
        total_len,
        data,
    }))
}
// ======================================================================
// I2C Comms Implementation
// ======================================================================

// This Linux backend speaks the Pico slot-based I2C protocol directly:
// one self-describing 32-byte slot per transfer, not the legacy fake 258-byte
// framing model used by older host experiments.

pub struct I2cComms {
    pub(super) rx_budget_exhausted: bool,
    #[cfg(target_os = "linux")]
    pub(super) protocol_version: u8,
    #[cfg(target_os = "linux")]
    pub(super) v2_ready: bool,
    #[cfg(target_os = "linux")]
    pub(super) inner: Option<File>,
    /// Simulation-only transaction endpoint. This preserves the production
    /// I2C slot framing while the simulator models the Pico-Fi I2C-to-UART
    /// bridge on the other end of the socket.
    #[cfg(target_os = "linux")]
    pub(super) simulated: Option<UnixStream>,
    pub(super) side_id: Option<RouterSideId>,
    #[cfg(target_os = "linux")]
    pub(super) addr: u16,
    #[cfg(target_os = "linux")]
    pub(super) chunk_delay: Duration,
    #[cfg(target_os = "linux")]
    pub(super) initial_wait: Duration,
    #[cfg(target_os = "linux")]
    pub(super) tx_transfer_id: u16,
    #[cfg(target_os = "linux")]
    pub(super) rx_assembly: Option<I2cRxAssembly>,
}
impl I2cComms {
    pub fn open(cfg: &I2cLinkConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            matches!(cfg.protocol_version, 1 | 2),
            "I2C protocol_version must be 1 or 2"
        );
        #[cfg(target_os = "linux")]
        {
            if let Some(socket) = std::env::var_os("GS_SIMULATED_I2C_SOCKET") {
                let simulated = UnixStream::connect(&socket).with_context(|| {
                    format!(
                        "connecting simulated Pico-Fi I2C endpoint {}",
                        socket.to_string_lossy()
                    )
                })?;
                return Ok(Self {
                    rx_budget_exhausted: false,
                    protocol_version: cfg.protocol_version,
                    v2_ready: false,
                    inner: None,
                    simulated: Some(simulated),
                    side_id: None,
                    addr: cfg.addr,
                    chunk_delay: Duration::from_millis(cfg.chunk_delay_ms),
                    initial_wait: Duration::from_millis(cfg.initial_wait_ms),
                    tx_transfer_id: 1,
                    rx_assembly: None,
                });
            }
            let path = format!("/dev/i2c-{}", cfg.bus);
            let inner = OpenOptions::new().read(true).write(true).open(&path)?;
            Ok(Self {
                rx_budget_exhausted: false,
                protocol_version: cfg.protocol_version,
                v2_ready: false,
                inner: Some(inner),
                simulated: None,
                side_id: None,
                addr: cfg.addr,
                chunk_delay: Duration::from_millis(cfg.chunk_delay_ms),
                initial_wait: Duration::from_millis(cfg.initial_wait_ms),
                tx_transfer_id: 1,
                rx_assembly: None,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("I2C comms support is only implemented on Linux")
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ensure_v2(&mut self) -> Result<(), Box<dyn Error + Send + Sync>> {
        if !self.v2_ready {
            self.transfer_write(&i2c_packet::SELECT)?;
            let mut reply = [0; i2c_packet::HEADER_LEN];
            self.transfer_read(&mut reply)?;
            i2c_packet::decode(&reply).map_err(std::io::Error::other)?;
            // This peek retains any pending packet on the Pico.
            self.v2_ready = true;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn read_v2(&mut self) -> Result<Option<Vec<u8>>, Box<dyn Error + Send + Sync>> {
        self.ensure_v2()?;
        let mut header = [0; i2c_packet::HEADER_LEN];
        self.transfer_read(&mut header)?;
        let (kind, len) = i2c_packet::decode(&header).map_err(std::io::Error::other)?;
        if kind == i2c_packet::IDLE {
            return Ok(None);
        }
        if len == 0 {
            return Err("empty non-idle I2C v2 packet".into());
        }
        let mut frame = vec![0; i2c_packet::HEADER_LEN + len];
        self.transfer_read(&mut frame)?;
        if frame[..i2c_packet::HEADER_LEN] != header {
            return Err("I2C v2 packet changed after peek".into());
        }
        let (kind, payload) = i2c_packet::packet(&frame).map_err(std::io::Error::other)?;
        if kind != i2c_packet::DATA {
            return Err("unexpected I2C v2 command/error response".into());
        }
        Ok(Some(payload.to_vec()))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn write_v2(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.ensure_v2()?;
        let header =
            i2c_packet::header(i2c_packet::DATA, payload.len()).map_err(std::io::Error::other)?;
        let mut frame = Vec::with_capacity(header.len() + payload.len());
        frame.extend_from_slice(&header);
        frame.extend_from_slice(payload);
        self.transfer_write(&frame)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn read_slot(
        &mut self,
    ) -> Result<Option<I2cMailboxSlot>, Box<dyn Error + Send + Sync>> {
        let mut raw = [0u8; I2C_SLOT_SIZE];
        match self.transfer_read(&mut raw) {
            Ok(()) => decode_i2c_slot(&raw),
            Err(err) if is_i2c_idle_read_error(err.as_ref()) => Ok(None),
            Err(err) => Err(err),
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn next_transfer_id(&mut self) -> u16 {
        let current = self.tx_transfer_id;
        self.tx_transfer_id = self.tx_transfer_id.wrapping_add(1).max(1);
        current
    }

    #[cfg(target_os = "linux")]
    pub(super) fn write_payload(
        &mut self,
        kind: u8,
        payload: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let total_len = payload.len();
        if total_len > STREAM_PACKET_MAX_SIZE {
            return Err(format!("packet too large to send over i2c: {total_len} bytes").into());
        }
        let transfer_id = self.next_transfer_id();
        let mut offset = 0usize;

        if total_len == 0 {
            let slot = encode_i2c_slot(kind, I2C_FLAG_START | I2C_FLAG_END, transfer_id, 0, 0, &[]);
            self.transfer_write(&slot)?;
            return Ok(());
        }

        while offset < total_len {
            let end = (offset + I2C_SLOT_PAYLOAD_SIZE).min(total_len);
            let mut flags = 0u8;
            if offset == 0 {
                flags |= I2C_FLAG_START;
            }
            if end >= total_len {
                flags |= I2C_FLAG_END;
            }
            let slot = encode_i2c_slot(
                kind,
                flags,
                transfer_id,
                offset as u32,
                total_len as u32,
                &payload[offset..end],
            );
            self.transfer_write(&slot)?;
            offset = end;
            if offset < total_len {
                std::thread::sleep(self.chunk_delay);
            }
        }
        if !self.initial_wait.is_zero() {
            std::thread::sleep(self.initial_wait);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn ingest_rx_slot(&mut self, slot: I2cMailboxSlot) -> MailboxReceiveResult {
        if slot.kind == I2C_KIND_IDLE {
            return Ok(None);
        }

        if self
            .rx_assembly
            .as_ref()
            .is_some_and(|assembly| assembly.inactive_at(Instant::now()))
        {
            self.rx_assembly = None;
        }

        if slot.flags & I2C_FLAG_START != 0 {
            let assembly = I2cRxAssembly::new(&slot)?;
            if slot.flags & I2C_FLAG_END != 0 {
                return Ok(Some((slot.kind, assembly.payload)));
            }
            self.rx_assembly = Some(assembly);
            return Ok(None);
        }

        let assembly = self
            .rx_assembly
            .as_mut()
            .ok_or_else(|| std::io::Error::other("i2c slot arrived without an active transfer"))?;
        let completed = match assembly.push(&slot) {
            Ok(completed) => completed,
            Err(err) => {
                self.rx_assembly = None;
                return Err(err);
            }
        };
        if completed.is_some() {
            self.rx_assembly = None;
        }
        Ok(completed.map(|payload| (slot.kind, payload)))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn transfer_write(
        &mut self,
        data: &[u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(simulated) = self.simulated.as_mut() {
            if self.protocol_version == 2 {
                simulated.write_all(b"w")?;
                simulated.write_all(&(data.len() as u16).to_le_bytes())?;
            } else {
                simulated.write_all(b"W")?;
            }
            simulated.write_all(data)?;
            simulated.flush()?;
            let mut status = [0u8; 1];
            simulated.read_exact(&mut status)?;
            if status[0] != 0 {
                return Err(std::io::Error::other("simulated Pico-Fi rejected I2C write").into());
            }
            return Ok(());
        }
        let mut msg = I2cMsg {
            addr: self.addr,
            flags: 0,
            len: data.len() as u16,
            buf: data.as_ptr() as *mut u8,
        };
        self.transfer_ioctl(&mut msg)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn transfer_read(
        &mut self,
        data: &mut [u8],
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(simulated) = self.simulated.as_mut() {
            if self.protocol_version == 2 {
                simulated.write_all(b"r")?;
                simulated.write_all(&(data.len() as u16).to_le_bytes())?;
            } else {
                simulated.write_all(b"R")?;
            }
            simulated.flush()?;
            simulated.read_exact(data)?;
            return Ok(());
        }
        let mut msg = I2cMsg {
            addr: self.addr,
            flags: I2C_M_RD,
            len: data.len() as u16,
            buf: data.as_mut_ptr(),
        };
        self.transfer_ioctl(&mut msg)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn transfer_ioctl(
        &mut self,
        msg: &mut I2cMsg,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let mut ioctl_data = I2cRdwrIoctlData {
            msgs: msg as *mut _,
            nmsgs: 1,
        };

        let inner = self
            .inner
            .as_ref()
            .ok_or_else(|| std::io::Error::other("physical I2C device is not open"))?;
        let rc = unsafe { libc::ioctl(inner.as_raw_fd(), I2C_RDWR as _, &mut ioctl_data) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
}
impl CommsDevice for I2cComms {
    fn receive_budget_exhausted(&self) -> bool {
        self.rx_budget_exhausted
    }
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        self.rx_budget_exhausted = false;
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            if self.protocol_version == 2 {
                for index in 0..i2c_rx_poll_burst() {
                    match self.read_v2() {
                        Ok(Some(payload)) => {
                            self.rx_budget_exhausted = index + 1 == i2c_rx_poll_burst();
                            queue_uart_router_payload(
                                router,
                                side_id,
                                &payload,
                                &SerialProtocol::RawUart,
                                packet_tap,
                            )?;
                        }
                        Ok(None) => break,
                        Err(err) => {
                            self.v2_ready = false;
                            eprintln!("I2C v2 receive failed: {err}");
                            return Err(TelemetryError::HandlerError("I2C v2 receive failed"));
                        }
                    }
                }
                return Ok(());
            }
            for index in 0..i2c_rx_poll_burst() {
                match self.read_slot() {
                    Ok(Some(slot)) => {
                        self.rx_budget_exhausted = index + 1 == i2c_rx_poll_burst();
                        let assembled = match self.ingest_rx_slot(slot) {
                            Ok(assembled) => assembled,
                            Err(err) => {
                                let _ = err;
                                continue;
                            }
                        };
                        if let Some((kind, payload)) = assembled {
                            if kind != I2C_KIND_DATA {
                                continue;
                            }
                            // Pico-Fi stages a complete DATA response frame
                            // inside the mailbox slots. Remove that I2C-side
                            // envelope before passing SEDSNet bytes to the
                            // router; the UART-side Pico uses an independent
                            // envelope on its Gateway connection.
                            // Each Pico-Fi DATA envelope contains one router-side
                            // transport unit. It may be a compact frame or a
                            // chunk, not necessarily a complete canonical
                            // SEDSNet packet. Let the router validate and
                            // reassemble it just like the raw-UART path does.
                            if !queue_i2c_router_payload(router, side_id, &payload, packet_tap)
                                .unwrap_or(false)
                            {
                                continue;
                            }
                        }
                    }
                    // An idle slot means the slave mailbox is currently empty,
                    // so release the shared comms lock instead of burning the
                    // rest of the poll burst on guaranteed-empty reads.
                    Ok(None) => break,
                    Err(err) => {
                        let _ = err;
                        continue;
                    }
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "i2c comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        #[cfg(target_os = "linux")]
        {
            if self.protocol_version == 2 {
                let result = self.write_v2(payload);
                if result.is_err() {
                    self.v2_ready = false;
                }
                return result;
            }
            let framed = build_raw_uart_frame(payload)?;
            self.write_payload(I2C_KIND_DATA, &framed)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("i2c comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}
