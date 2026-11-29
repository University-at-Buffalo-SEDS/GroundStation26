//! Linux SPI and CAN links and their ioctl helpers.

use super::*;

// ======================================================================
// SPI Comms Implementation
// ======================================================================

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct SpiComms {
    pub(super) inner: File,
    pub(super) side_id: Option<RouterSideId>,
    pub(super) speed_hz: u32,
    pub(super) bits_per_word: u8,
}
impl SpiComms {
    pub fn open(cfg: &SpiLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let inner = OpenOptions::new().read(true).write(true).open(&cfg.port)?;
            let fd = inner.as_raw_fd();

            spi_ioctl_write(fd, SPI_IOC_WR_MODE, &cfg.spi_mode)
                .context("failed to set SPI mode")?;
            spi_ioctl_write(fd, SPI_IOC_WR_BITS_PER_WORD, &cfg.spi_bits_per_word)
                .context("failed to set SPI bits_per_word")?;
            spi_ioctl_write(fd, SPI_IOC_WR_MAX_SPEED_HZ, &cfg.spi_speed_hz)
                .context("failed to set SPI speed")?;

            Ok(Self {
                inner,
                side_id: None,
                speed_hz: cfg.spi_speed_hz,
                bits_per_word: cfg.spi_bits_per_word,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("SPI comms support is only implemented on Linux")
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn transfer(&mut self, tx: &[u8], rx: &mut [u8]) -> anyhow::Result<()> {
        if tx.len() != rx.len() {
            anyhow::bail!("spi transfer tx/rx length mismatch");
        }
        let transfer = SpiIocTransfer {
            tx_buf: tx.as_ptr() as u64,
            rx_buf: rx.as_mut_ptr() as u64,
            len: tx.len() as u32,
            speed_hz: self.speed_hz,
            delay_usecs: 0,
            bits_per_word: self.bits_per_word,
            cs_change: 0,
            tx_nbits: 0,
            rx_nbits: 0,
            word_delay_usecs: 0,
            pad: 0,
        };
        let req = spi_ioc_message_request(1);
        let rc = unsafe { libc::ioctl(self.inner.as_raw_fd(), req as _, &transfer) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("spi ioctl transfer failed");
        }
        Ok(())
    }
}
impl CommsDevice for SpiComms {
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            let mut tx = vec![0u8; MAX_PACKET_SIZE + RAW_UART_FRAME_HEADER_SIZE];
            let mut rx = vec![0u8; MAX_PACKET_SIZE + RAW_UART_FRAME_HEADER_SIZE];
            self.transfer(&tx, &mut rx)
                .map_err(|_| TelemetryError::HandlerError("spi transfer failed"))?;
            tx.clear();

            let Some(((RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1), payload)) =
                parse_link_frame(&rx)
            else {
                return Ok(());
            };
            if payload.is_empty() {
                return Ok(());
            }
            if !is_valid_serialized_packet_or_ack(payload) {
                return Ok(());
            }
            tap_non_groundstation_gps_payload(payload, packet_tap);
            ingress_hold::queue(router, side_id, payload, None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "spi comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if payload.is_empty() || payload.len() > MAX_PACKET_SIZE {
            return Err(
                format!("packet too large to send over spi: {} bytes", payload.len()).into(),
            );
        }

        #[cfg(target_os = "linux")]
        {
            let tx = build_raw_uart_frame(payload)?;
            let mut rx = vec![0u8; tx.len()];
            self.transfer(&tx, &mut rx)?;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("spi comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}
// ======================================================================
// CAN Comms Implementation
// ======================================================================

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct CanComms {
    pub(super) inner: File,
    pub(super) side_id: Option<RouterSideId>,
    pub(super) tx_id: u32,
    pub(super) rx_id: u32,
    pub(super) rx_seq: Option<u8>,
    pub(super) rx_expected_chunks: u8,
    pub(super) rx_received_chunks: u8,
    pub(super) rx_buf: Vec<u8>,
    pub(super) tx_seq: u8,
}
impl CanComms {
    pub fn open(cfg: &CanLinkConfig) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let fd = open_can_socket(&cfg.port)?;
            let inner = unsafe { File::from_raw_fd(fd) };
            Ok(Self {
                inner,
                side_id: None,
                tx_id: cfg.can_tx_id,
                rx_id: cfg.can_rx_id,
                rx_seq: None,
                rx_expected_chunks: 0,
                rx_received_chunks: 0,
                rx_buf: Vec::new(),
                tx_seq: 0,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cfg;
            anyhow::bail!("CAN comms support is only implemented on Linux")
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn reset_rx(&mut self) {
        self.rx_seq = None;
        self.rx_expected_chunks = 0;
        self.rx_received_chunks = 0;
        self.rx_buf.clear();
    }
}
impl CommsDevice for CanComms {
    fn recv_packet(
        &mut self,
        router: &Router,
        packet_tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side_id = self
            .side_id
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        ingress_hold::pass_logged(router, side_id);

        #[cfg(target_os = "linux")]
        {
            let frame = match can_read_frame(self.inner.as_raw_fd()) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(_) => return Err(TelemetryError::HandlerError("can receive failed")),
            };

            if (frame.can_id & CAN_EFF_FLAG) != 0 || (frame.can_id & CAN_ERR_FLAG) != 0 {
                return Ok(());
            }
            if frame.can_id != self.rx_id {
                return Ok(());
            }
            if frame.can_dlc < 4 {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("invalid can fragment header"));
            }

            let seq = frame.data[0];
            let chunk_idx = frame.data[1];
            let total_chunks = frame.data[2];
            let chunk_len = frame.data[3] as usize;

            if chunk_len > 4 || 4 + chunk_len > frame.can_dlc as usize || total_chunks == 0 {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("invalid can fragment size"));
            }

            if chunk_idx == 0 {
                self.rx_seq = Some(seq);
                self.rx_expected_chunks = total_chunks;
                self.rx_received_chunks = 0;
                self.rx_buf.clear();
            }

            if self.rx_seq != Some(seq)
                || self.rx_expected_chunks != total_chunks
                || chunk_idx != self.rx_received_chunks
            {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("out-of-order can fragments"));
            }

            self.rx_buf.extend_from_slice(&frame.data[4..4 + chunk_len]);
            if self.rx_buf.len() > MAX_PACKET_SIZE {
                self.reset_rx();
                return Err(TelemetryError::HandlerError("can packet exceeds max size"));
            }

            self.rx_received_chunks = self.rx_received_chunks.saturating_add(1);
            if self.rx_received_chunks < self.rx_expected_chunks {
                return Ok(());
            }

            let packet = std::mem::take(&mut self.rx_buf);
            self.reset_rx();
            if !is_valid_serialized_packet_or_ack(&packet) {
                return Ok(());
            }
            tap_non_groundstation_gps_payload(&packet, packet_tap);
            ingress_hold::queue(router, side_id, &packet, None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = router;
            let _ = side_id;
            let _ = packet_tap;
            Err(TelemetryError::HandlerError(
                "can comms support is only implemented on Linux",
            ))
        }
    }

    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if payload.is_empty() || payload.len() > MAX_PACKET_SIZE {
            return Err(
                format!("packet too large to send over can: {} bytes", payload.len()).into(),
            );
        }

        #[cfg(target_os = "linux")]
        {
            let total_chunks = payload.len().div_ceil(4) as u8;
            let seq = self.tx_seq;
            self.tx_seq = self.tx_seq.wrapping_add(1);

            for (chunk_idx, chunk) in payload.chunks(4).enumerate() {
                let mut frame = CanFrame {
                    can_id: self.tx_id,
                    can_dlc: (4 + chunk.len()) as u8,
                    ..CanFrame::default()
                };
                frame.data[0] = seq;
                frame.data[1] = chunk_idx as u8;
                frame.data[2] = total_chunks;
                frame.data[3] = chunk.len() as u8;
                frame.data[4..4 + chunk.len()].copy_from_slice(chunk);
                can_write_frame(self.inner.as_raw_fd(), &frame)?;
            }

            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = payload;
            Err("can comms support is only implemented on Linux".into())
        }
    }

    fn set_side_id(&mut self, side_id: RouterSideId) {
        self.side_id = Some(side_id);
    }
}
#[cfg(target_os = "linux")]
pub(super) const SPI_IOC_MAGIC: u8 = b'k';
#[cfg(target_os = "linux")]
pub(super) const I2C_M_RD: u16 = 0x0001;
#[cfg(target_os = "linux")]
pub(super) const I2C_RDWR: libc::c_ulong = 0x0707;
#[cfg(target_os = "linux")]
pub(super) const SPI_IOC_WR_MODE: libc::c_ulong = ioc_write::<u8>(SPI_IOC_MAGIC, 1);
#[cfg(target_os = "linux")]
pub(super) const SPI_IOC_WR_BITS_PER_WORD: libc::c_ulong = ioc_write::<u8>(SPI_IOC_MAGIC, 3);
#[cfg(target_os = "linux")]
pub(super) const SPI_IOC_WR_MAX_SPEED_HZ: libc::c_ulong = ioc_write::<u32>(SPI_IOC_MAGIC, 4);
#[cfg(target_os = "linux")]
pub(super) const IOC_NRBITS: u32 = 8;
#[cfg(target_os = "linux")]
pub(super) const IOC_TYPEBITS: u32 = 8;
#[cfg(target_os = "linux")]
pub(super) const IOC_SIZEBITS: u32 = 14;
#[cfg(target_os = "linux")]
pub(super) const IOC_NRSHIFT: u32 = 0;
#[cfg(target_os = "linux")]
pub(super) const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
#[cfg(target_os = "linux")]
pub(super) const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
#[cfg(target_os = "linux")]
pub(super) const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
#[cfg(target_os = "linux")]
pub(super) const IOC_WRITE: u32 = 1;
#[cfg(target_os = "linux")]
pub(super) const CAN_EFF_FLAG: u32 = 0x8000_0000;
#[cfg(target_os = "linux")]
pub(super) const CAN_ERR_FLAG: u32 = 0x2000_0000;
#[cfg(target_os = "linux")]
pub(super) const PF_CAN_VALUE: libc::c_int = 29;
#[cfg(target_os = "linux")]
pub(super) const AF_CAN_VALUE: libc::sa_family_t = 29;
#[cfg(target_os = "linux")]
pub(super) const CAN_RAW_PROTOCOL: libc::c_int = 1;
#[cfg(target_os = "linux")]
#[repr(C)]
pub(super) struct SpiIocTransfer {
    pub(super) tx_buf: u64,
    pub(super) rx_buf: u64,
    pub(super) len: u32,
    pub(super) speed_hz: u32,
    pub(super) delay_usecs: u16,
    pub(super) bits_per_word: u8,
    pub(super) cs_change: u8,
    pub(super) tx_nbits: u8,
    pub(super) rx_nbits: u8,
    pub(super) word_delay_usecs: u8,
    pub(super) pad: u8,
}
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct SockAddrCan {
    pub(super) can_family: libc::sa_family_t,
    pub(super) can_ifindex: libc::c_int,
    pub(super) addr: [u8; 8],
}
#[cfg(target_os = "linux")]
#[repr(C)]
pub(super) struct I2cMsg {
    pub(super) addr: u16,
    pub(super) flags: u16,
    pub(super) len: u16,
    pub(super) buf: *mut u8,
}
#[cfg(target_os = "linux")]
#[repr(C)]
pub(super) struct I2cRdwrIoctlData {
    pub(super) msgs: *mut I2cMsg,
    pub(super) nmsgs: u32,
}
#[cfg(target_os = "linux")]
pub(super) fn is_i2c_idle_read_error(err: &(dyn Error + 'static)) -> bool {
    err.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
        .is_some_and(|code| {
            code == libc::ETIMEDOUT || code == libc::EREMOTEIO || code == libc::ENXIO
        })
}
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct CanFrame {
    pub(super) can_id: u32,
    pub(super) can_dlc: u8,
    pub(super) __pad: u8,
    pub(super) __res0: u8,
    pub(super) __res1: u8,
    pub(super) data: [u8; 8],
}
#[cfg(target_os = "linux")]
pub(super) const fn ioc_write<T>(kind: u8, nr: u8) -> libc::c_ulong {
    ((IOC_WRITE << IOC_DIRSHIFT)
        | ((kind as u32) << IOC_TYPESHIFT)
        | ((nr as u32) << IOC_NRSHIFT)
        | ((size_of::<T>() as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}
#[cfg(target_os = "linux")]
pub(super) const fn spi_ioc_message_request(count: usize) -> libc::c_ulong {
    ((IOC_WRITE << IOC_DIRSHIFT)
        | ((SPI_IOC_MAGIC as u32) << IOC_TYPESHIFT)
        | ((0u32) << IOC_NRSHIFT)
        | (((count * size_of::<SpiIocTransfer>()) as u32) << IOC_SIZESHIFT)) as libc::c_ulong
}
#[cfg(target_os = "linux")]
pub(super) fn spi_ioctl_write<T>(
    fd: RawFd,
    request: libc::c_ulong,
    value: &T,
) -> std::io::Result<()> {
    let rc = unsafe { libc::ioctl(fd, request as _, value) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(target_os = "linux")]
pub(super) fn open_can_socket(ifname: &str) -> anyhow::Result<RawFd> {
    let fd = unsafe { libc::socket(PF_CAN_VALUE, libc::SOCK_RAW, CAN_RAW_PROTOCOL) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("socket(PF_CAN) failed");
    }

    let timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 200_000,
    };
    let timeout_rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &timeout as *const _ as *const _,
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if timeout_rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context("setsockopt(SO_RCVTIMEO) failed");
    }

    let ifname_c = CString::new(ifname).context("CAN interface contains NUL byte")?;
    let ifindex = unsafe { libc::if_nametoindex(ifname_c.as_ptr()) };
    if ifindex == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context(format!("unknown CAN interface {ifname}"));
    }

    let addr = SockAddrCan {
        can_family: AF_CAN_VALUE,
        can_ifindex: ifindex as libc::c_int,
        addr: [0u8; 8],
    };
    let rc = unsafe {
        libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            size_of::<SockAddrCan>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(fd) };
        return Err(err).context(format!("bind CAN interface {ifname} failed"));
    }

    Ok(fd)
}
#[cfg(target_os = "linux")]
pub(super) fn can_read_frame(fd: RawFd) -> std::io::Result<Option<CanFrame>> {
    let mut frame = CanFrame::default();
    let rc = unsafe {
        libc::read(
            fd,
            &mut frame as *mut _ as *mut libc::c_void,
            size_of::<CanFrame>(),
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        return match err.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => Ok(None),
            _ => Err(err),
        };
    }
    if rc == 0 {
        return Ok(None);
    }
    if rc as usize != size_of::<CanFrame>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "short CAN frame read",
        ));
    }
    Ok(Some(frame))
}
#[cfg(target_os = "linux")]
pub(super) fn can_write_frame(fd: RawFd, frame: &CanFrame) -> std::io::Result<()> {
    let rc = unsafe {
        libc::write(
            fd,
            frame as *const _ as *const libc::c_void,
            size_of::<CanFrame>(),
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if rc as usize != size_of::<CanFrame>() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "short CAN frame write",
        ));
    }
    Ok(())
}
