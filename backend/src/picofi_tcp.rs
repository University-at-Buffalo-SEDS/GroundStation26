//! Pico-Fi's existing PICOFI1 / B5 4E u16LE Ethernet protocol.
//! Socket work never blocks the router. TCP backpressure bounds both queues.
use super::*;
use crate::comms_config::{PicoFiTcpConfig, TcpMode};
use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
};
#[path = "picofi_discovery_wire.rs"]
mod discovery_wire;
#[path = "picofi_lan.rs"]
mod lan;
#[path = "picofi_ota_port.rs"]
pub(crate) mod ota_port;
use lan::LanDiscovery;
use ota_port::{DATA_MAGIC, OtaPort, UPDATE_MAGIC, WorkerSide};
const HELLO: &[u8; 7] = b"PICOFI1";
const MAX: usize = 4096;
const DEPTH: usize = 128;
const STALL: Duration = Duration::from_millis(500);
/// The longest time the Pico stops serving the bridge while it erases flash
/// for an update (RP2040, accepted by Rylan 2026-12-24; END's signature check
/// is about 0.15 s). A write blocked longer than `STALL` drops the session
/// and empties the bridge queue, ABORT included, so `STALL` must stay above
/// this with margin (`docs/backend/link-hold.md`, flash pauses).
const PICO_MAX_FLASH_PAUSE: Duration = Duration::from_millis(400);
const _: () = assert!(
    STALL.as_millis() > PICO_MAX_FLASH_PAUSE.as_millis(),
    "a Pico-Fi flash pause must not reach the write stall limit"
);
struct Shared {
    // One published epoch is the readiness snapshot; zero means disconnected.
    // Separate ready/epoch loads can accidentally tag a new-session send old.
    ready_generation: Arc<AtomicU64>,
    generation: AtomicU64,
    tx: SyncSender<(u64, Vec<u8>)>,
    /// Firmware-update frames on the same connection (`picofi_ota_port.rs`).
    ota: Arc<OtaPort>,
}
type SessionReceiver = Arc<Mutex<Receiver<(u64, Vec<u8>)>>>;
pub struct PicoFiTcp {
    shared: Arc<Shared>,
    rx: SessionReceiver,
    side: Option<RouterSideId>,
    exhausted: bool,
}
impl PicoFiTcp {
    pub fn open(config: &PicoFiTcpConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !config.discovery || config.discovery_port != 0,
            "Discovery UDP port must be nonzero (default {})",
            discovery_wire::PORT
        );
        let address: SocketAddr = config
            .address
            .parse()
            .context("Pico-Fi address must be a numeric IP:port")?;
        anyhow::ensure!(
            address.port() != 0 || config.discovery,
            "Manual Pico-Fi TCP port must be nonzero"
        );
        anyhow::ensure!(
            !config.discovery || address.is_ipv4(),
            "Pico-Fi discovery requires an IPv4 Ethernet address"
        );
        let listener = if config.mode == TcpMode::Server {
            let l = TcpListener::bind(address)?;
            l.set_nonblocking(true)?;
            Some(l)
        } else {
            None
        };
        if config.mode == TcpMode::Server {
            anyhow::ensure!(
                config.discovery || config.allowed_peer.is_some() || address.ip().is_loopback(),
                "A non-loopback Pico-Fi server requires discovery or allowed_peer (Pico IP)"
            );
        }
        let discovery = if config.discovery {
            let port = listener
                .as_ref()
                .map(|l| l.local_addr())
                .transpose()?
                .map_or(address.port(), |a| a.port());
            Some(LanDiscovery::open(
                config.mode,
                port,
                config.allowed_peer,
                config.discovery_port,
                config.discovery_interface.as_deref(),
            )?)
        } else {
            None
        };
        let (tx, outgoing) = mpsc::sync_channel(DEPTH);
        let (incoming, rx) = mpsc::sync_channel(DEPTH);
        let ready_generation = Arc::new(AtomicU64::new(0));
        let label = format!("{:?} {}", config.mode, config.address).to_lowercase();
        let (ota, ota_worker) = OtaPort::new(ready_generation.clone(), label);
        ota_port::register(&ota);
        let shared = Arc::new(Shared {
            ready_generation,
            generation: AtomicU64::new(0),
            tx,
            ota,
        });
        let weak = Arc::downgrade(&shared);
        let cfg = config.clone();
        std::thread::Builder::new()
            .name("picofi-tcp".into())
            .spawn(move || {
                worker(
                    weak, outgoing, incoming, ota_worker, listener, address, cfg, discovery,
                )
            })?;
        Ok(Self {
            shared,
            rx: Arc::new(Mutex::new(rx)),
            side: None,
            exhausted: false,
        })
    }
    /// The firmware-update side of this link (the station finds it through
    /// `ota_port::current`).
    #[cfg(test)]
    pub(crate) fn ota_port(&self) -> Arc<OtaPort> {
        self.shared.ota.clone()
    }
}
#[cfg(test)]
impl PicoFiTcp {
    /// A device with no socket worker: the test owns the ready epoch (zero is
    /// "peer away") and receives what a connected session would write.
    pub(crate) fn detached_for_test(
        ready_generation: Arc<AtomicU64>,
    ) -> (Self, Receiver<(u64, Vec<u8>)>) {
        let (tx, outgoing) = mpsc::sync_channel(DEPTH);
        let (_incoming, rx) = mpsc::sync_channel(DEPTH);
        let (ota, _) = OtaPort::new(ready_generation.clone(), "test".into());
        let shared = Arc::new(Shared {
            ready_generation,
            generation: AtomicU64::new(0),
            tx,
            ota,
        });
        let device = Self {
            shared,
            rx: Arc::new(Mutex::new(rx)),
            side: None,
            exhausted: false,
        };
        (device, outgoing)
    }
}
impl CommsDevice for PicoFiTcp {
    fn connection_generation(&self) -> Option<Arc<AtomicU64>> {
        Some(self.shared.ready_generation.clone())
    }
    fn peer_connected(&self) -> Option<bool> {
        Some(self.shared.ready_generation.load(Ordering::Acquire) != 0)
    }

    fn try_clone_tx(&self) -> std::io::Result<Option<Box<dyn CommsDevice>>> {
        Ok(Some(Box::new(Self {
            shared: self.shared.clone(),
            rx: self.rx.clone(),
            side: self.side,
            exhausted: false,
        })))
    }
    fn set_side_id(&mut self, side: RouterSideId) {
        self.side = Some(side);
    }
    fn receive_budget_exhausted(&self) -> bool {
        self.exhausted
    }
    fn send_data(&mut self, payload: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
        if payload.is_empty() || payload.len() > MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Pico-Fi payload must be 1..4096 bytes",
            )
            .into());
        }
        let generation = self.shared.ready_generation.load(Ordering::Acquire);
        if generation == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::NotConnected).into());
        }
        let frame = ota_port::frame(DATA_MAGIC, payload);
        self.shared
            .tx
            .try_send((generation, frame))
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::WouldBlock))?;
        Ok(())
    }
    fn recv_packet(
        &mut self,
        router: &Router,
        tap: &mut dyn FnMut(&Packet),
    ) -> TelemetryResult<()> {
        let side = self
            .side
            .ok_or(TelemetryError::HandlerError("comms side id not set"))?;
        let mut result = Ok(());
        self.recv_serialized_packets_with_budget(
            &mut |payload| {
                if result.is_ok() {
                    tap_non_groundstation_gps_payload(&payload, tap);
                    result = router.rx_packed_queue_from_side(&payload, side);
                }
            },
            Duration::ZERO,
            64,
        )?;
        result
    }
    fn recv_serialized_packets(&mut self, sink: &mut dyn FnMut(Vec<u8>)) -> TelemetryResult<()> {
        self.recv_serialized_packets_with_budget(sink, Duration::ZERO, 64)
    }
    fn recv_serialized_packets_with_budget(
        &mut self,
        sink: &mut dyn FnMut(Vec<u8>),
        _: Duration,
        max: usize,
    ) -> TelemetryResult<()> {
        self.exhausted = false;
        let rx = self.rx.lock().unwrap();
        for _ in 0..max {
            match rx.try_recv() {
                Ok((generation, frame)) => {
                    if generation != 0
                        && generation == self.shared.ready_generation.load(Ordering::Acquire)
                    {
                        sink(frame);
                    }
                }
                Err(_) => return Ok(()),
            }
        }
        self.exhausted = max > 0;
        Ok(())
    }
}
fn handshake(socket: &mut TcpStream, client: bool) -> std::io::Result<()> {
    handshake_before_reply(socket, client, || {})
}
fn handshake_before_reply(
    socket: &mut TcpStream,
    client: bool,
    before_reply: impl FnOnce(),
) -> std::io::Result<()> {
    // Accepted sockets inherit nonblocking mode on macOS; the bounded
    // handshake must explicitly enter blocking mode on both platforms.
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(STALL))?;
    socket.set_write_timeout(Some(STALL))?;
    let mut hello = [0; 7];
    if client {
        socket.write_all(HELLO)?;
    }
    socket.read_exact(&mut hello)?;
    if &hello != HELLO {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid Pico-Fi handshake",
        ));
    }
    if !client {
        // A replacement peer can transmit as soon as this reply is visible.
        // Retire the old ready epoch before exposing that handshake success.
        before_reply();
        socket.write_all(HELLO)?;
    }
    socket.set_nonblocking(true)
}
/// Which stream a received frame belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stream {
    /// `B5 4E`: bridge data.
    Data,
    /// `B6 4F`: a firmware-update reply.
    Update,
}
type Frame = (Stream, Vec<u8>);
/// A frame is at most 4100 bytes. Never grow based on an unvalidated length.
#[derive(Default)]
struct Decoder {
    bytes: Vec<u8>,
}
impl Decoder {
    fn take(&mut self) -> Frame {
        let stream = if self.bytes[..2] == UPDATE_MAGIC {
            Stream::Update
        } else {
            Stream::Data
        };
        let frame = self.bytes.split_off(4);
        self.bytes.clear();
        (stream, frame)
    }
    fn needed(&self) -> std::io::Result<usize> {
        if self.bytes.len() < 4 {
            return Ok(4 - self.bytes.len());
        }
        if self.bytes[..2] != DATA_MAGIC && self.bytes[..2] != UPDATE_MAGIC {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid Pico-Fi framing",
            ));
        }
        let n = u16::from_le_bytes([self.bytes[2], self.bytes[3]]) as usize;
        if n == 0 || n > MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid Pico-Fi frame size",
            ));
        }
        Ok(4 + n - self.bytes.len())
    }
    fn read(&mut self, socket: &mut TcpStream) -> std::io::Result<Option<Frame>> {
        let need = self.needed()?;
        if need == 0 {
            return Ok(Some(self.take()));
        }
        let mut chunk = [0; 1024];
        let count = need.min(chunk.len());
        match socket.read(&mut chunk[..count]) {
            Ok(0) => Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            Ok(n) => {
                self.bytes.extend_from_slice(&chunk[..n]);
                if self.needed()? == 0 {
                    Ok(Some(self.take()))
                } else {
                    Ok(None)
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
// Reuse the same discovery/allowlist check for initial and replacement peers.
fn accept_peer(
    listener: &TcpListener,
    config: &PicoFiTcpConfig,
    discovery: Option<&LanDiscovery>,
) -> std::io::Result<TcpStream> {
    listener.accept().and_then(|(socket, peer)| {
        if config.allowed_peer.is_none_or(|ip| ip == peer.ip())
            && discovery.is_none_or(|d| d.authorized(peer.ip()))
        {
            Ok(socket)
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        }
    })
}
#[allow(clippy::too_many_arguments)]
fn worker(
    weak: Weak<Shared>,
    tx: Receiver<(u64, Vec<u8>)>,
    rx: SyncSender<(u64, Vec<u8>)>,
    ota: WorkerSide,
    listener: Option<TcpListener>,
    address: SocketAddr,
    config: PicoFiTcpConfig,
    mut discovery: Option<LanDiscovery>,
) {
    let mut replacement = None;
    loop {
        if let Some(discovery) = discovery.as_mut() {
            discovery.poll(false);
        }
        let Some(shared) = weak.upgrade() else { return };
        shared.ready_generation.store(0, Ordering::Release);
        let Ok(previous) = shared
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
        else {
            return;
        };
        let generation = previous + 1;
        while tx.try_recv().is_ok() {}
        ota.drain();
        drop(shared);
        let socket = if let Some(socket) = replacement.take() {
            Ok(socket) // Already authenticated by discovery and PICOFI1.
        } else {
            let candidate = match &listener {
                Some(l) => accept_peer(l, &config, discovery.as_ref()),
                None => {
                    let target = discovery
                        .as_ref()
                        .map_or(Some(address), LanDiscovery::candidate);
                    target
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::WouldBlock))
                        .and_then(|target| {
                            TcpStream::connect_timeout(&target, Duration::from_millis(250))
                        })
                }
            };
            candidate.and_then(|mut s| {
                handshake(&mut s, listener.is_none())?;
                Ok(s)
            })
        };
        let Ok(mut socket) = socket else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let Some(shared) = weak.upgrade() else { return };
        shared.ready_generation.store(generation, Ordering::Release);
        drop(shared);
        let mut decoder = Decoder::default();
        let mut inbound = None;
        let mut pending: Option<(Vec<u8>, usize, Instant)> = None;
        'session: loop {
            if let Some(discovery) = discovery.as_mut() {
                discovery.poll(true);
            }
            if weak.strong_count() == 0 {
                return;
            }
            // A power-cycled or readdressed bridge need not send FIN/RST on
            // its old socket. Keep accepting while it is half-open. Only a
            // compatible new handshake replaces it; failed probes preserve it.
            if let Some(l) = &listener
                && let Ok(mut candidate) = accept_peer(l, &config, discovery.as_ref())
            {
                let mut accepted = false;
                let result = handshake_before_reply(&mut candidate, false, || {
                    accepted = true;
                    if let Some(shared) = weak.upgrade() {
                        shared.ready_generation.store(0, Ordering::Release);
                    }
                });
                if result.is_ok() {
                    replacement = Some(candidate);
                    break 'session;
                }
                if accepted {
                    // A valid reboot retired the old connection, even if
                    // its reply failed. Do not leave a live but unready loop.
                    break 'session;
                }
            }
            // Bounded work per direction prevents a busy reader starving writes.
            for _ in 0..8 {
                if let Some(frame) = inbound.take() {
                    match rx.try_send((generation, frame)) {
                        Ok(()) => {}
                        Err(TrySendError::Full((_, frame))) => {
                            inbound = Some(frame);
                            break;
                        }
                        Err(_) => return,
                    }
                }
                match decoder.read(&mut socket) {
                    Ok(Some((Stream::Data, frame))) => inbound = Some(frame),
                    // Update replies never wait for the bridge queue.
                    Ok(Some((Stream::Update, reply))) => {
                        let port = weak.upgrade();
                        ota.deliver(port.as_ref().map(|s| &*s.ota), generation, reply);
                    }
                    Ok(None) => break,
                    Err(_) => break 'session,
                }
            }
            for _ in 0..8 {
                if pending.is_none() {
                    // Bridge data first; an update frame only when none waits.
                    match ota_port::next_outgoing(&tx, &ota.requests, &ota.queued, generation) {
                        Ok(Some(bytes)) => pending = Some((bytes, 0, Instant::now())),
                        Ok(None) | Err(()) => break,
                    }
                }
                let Some((bytes, offset, started)) = pending.as_mut() else {
                    break;
                };
                if started.elapsed() > STALL {
                    break 'session;
                }
                match socket.write(&bytes[*offset..]) {
                    Ok(0) => break 'session,
                    Ok(n) => {
                        *offset += n;
                        if *offset == bytes.len() {
                            pending = None
                        }
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::Interrupted =>
                    {
                        break;
                    }
                    Err(_) => break 'session,
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = socket.shutdown(std::net::Shutdown::Both);
        if let Some(discovery) = discovery.as_mut() {
            discovery.reconnect();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (b, _) = listener.accept().unwrap();
        (a, b)
    }
    #[test]
    fn published_session_epoch_tags_writes_and_discards_old_receive_frames() {
        let (tx, outgoing) = mpsc::sync_channel(4);
        let (incoming, rx) = mpsc::sync_channel(8);
        let ready = Arc::new(AtomicU64::new(2));
        let shared = Arc::new(Shared {
            ota: OtaPort::new(ready.clone(), "test".into()).0,
            ready_generation: ready,
            generation: AtomicU64::new(99),
            tx,
        });
        let mut device = PicoFiTcp {
            shared: shared.clone(),
            rx: Arc::new(Mutex::new(rx)),
            side: None,
            exhausted: false,
        };
        incoming.send((1, vec![7])).unwrap();
        incoming.send((2, vec![8])).unwrap();
        let mut received = vec![];
        device
            .recv_serialized_packets(&mut |frame| received.push(frame))
            .unwrap();
        assert_eq!(received, vec![vec![8]]);
        shared.ready_generation.store(0, Ordering::Release);
        incoming.send((2, vec![9])).unwrap();
        device
            .recv_serialized_packets(&mut |frame| received.push(frame))
            .unwrap();
        assert_eq!(received, vec![vec![8]]);
        assert!(device.send_data(&[1]).is_err());
        shared.ready_generation.store(3, Ordering::Release);
        incoming.send((2, vec![10])).unwrap();
        incoming.send((3, vec![11])).unwrap();
        device
            .recv_serialized_packets(&mut |frame| received.push(frame))
            .unwrap();
        assert_eq!(received, vec![vec![8], vec![11]]);
        device.send_data(&[12]).unwrap();
        assert_eq!(outgoing.recv().unwrap(), (3, vec![0xb5, 0x4e, 1, 0, 12]));
    }
    #[test]
    fn peer_presence_follows_the_ready_epoch_and_matches_the_write_refusal() {
        let ready = Arc::new(AtomicU64::new(0));
        let (mut device, outgoing) = PicoFiTcp::detached_for_test(ready.clone());
        assert_eq!(device.peer_connected(), Some(false));
        let refused = device.send_data(&[1]).unwrap_err();
        assert_eq!(
            refused.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::NotConnected)
        );
        ready.store(5, Ordering::Release);
        assert_eq!(device.peer_connected(), Some(true));
        device.send_data(&[2]).unwrap();
        assert_eq!(outgoing.recv().unwrap(), (5, vec![0xb5, 0x4e, 1, 0, 2]));
        ready.store(0, Ordering::Release);
        assert_eq!(device.peer_connected(), Some(false));
        let clone = device.try_clone_tx().unwrap().unwrap();
        assert_eq!(clone.peer_connected(), Some(false));
    }
    #[test]
    fn replacement_retires_old_epoch_before_peer_can_observe_handshake_reply() {
        let (mut peer, mut server) = pair();
        let ready = Arc::new(AtomicU64::new(1));
        let worker_ready = ready.clone();
        let (verified, wait_verified) = mpsc::sync_channel(1);
        let (resume, wait_resume) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            handshake_before_reply(&mut server, false, || {
                worker_ready.store(0, Ordering::Release);
                verified.send(()).unwrap();
                wait_resume.recv_timeout(Duration::from_secs(2)).unwrap();
            })
            .unwrap();
        });
        peer.write_all(HELLO).unwrap();
        wait_verified.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.load(Ordering::Acquire), 0);
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0; 7]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        resume.send(()).unwrap();
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(STALL)).unwrap();
        let mut reply = [0; 7];
        peer.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, HELLO);
        worker.join().unwrap();
    }
    #[test]
    fn discovered_ephemeral_server_transfers_frames_and_rediscovers_after_disconnect() {
        use discovery_wire::{Kind, Message, Party, SIZE};
        use std::net::{Ipv4Addr, UdpSocket};
        let reservation = UdpSocket::bind("127.0.0.1:0").unwrap();
        let discovery_port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let config = PicoFiTcpConfig {
            discovery: true,
            discovery_port,
            discovery_interface: None,
            mode: TcpMode::Server,
            address: "0.0.0.0:0".into(),
            allowed_peer: None,
        };
        let mut device = PicoFiTcp::open(&config).unwrap();
        let discovery = UdpSocket::bind("127.0.0.1:0").unwrap();
        discovery
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        for nonce in [10, 11] {
            let query = Message {
                kind: Kind::Query,
                party: Party::Pico,
                port: 0,
                nonce,
                identity: [2, 3, 4, 5, 6, 7],
            };
            discovery
                .send_to(&query.encode(), (Ipv4Addr::LOCALHOST, discovery_port))
                .unwrap();
            let mut bytes = [0; SIZE];
            let (n, _) = discovery.recv_from(&mut bytes).unwrap();
            let offer = Message::decode(&bytes[..n]).unwrap();
            assert!(offer.compatible_offer(query));
            assert_ne!(offer.port, 0);
            let mut peer = TcpStream::connect((Ipv4Addr::LOCALHOST, offer.port)).unwrap();
            handshake(&mut peer, true).unwrap();
            peer.set_nonblocking(false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while device.send_data(&[nonce as u8]).is_err() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let mut frame = [0; 5];
            peer.read_exact(&mut frame).unwrap();
            assert_eq!(frame, [0xb5, 0x4e, 1, 0, nonce as u8]);
            peer.write_all(&[0xb5, 0x4e, 1, 0, 42]).unwrap();
            let mut received = vec![];
            while received.is_empty() {
                assert!(Instant::now() < deadline);
                device
                    .recv_serialized_packets(&mut |frame| received.push(frame))
                    .unwrap();
                std::thread::yield_now();
            }
            assert_eq!(received, vec![vec![42]]);
            peer.shutdown(std::net::Shutdown::Both).unwrap();
            drop(peer);
            while device.shared.ready_generation.load(Ordering::Acquire) != 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
    }
    #[test]
    fn new_boot_replaces_half_open_session_without_waiting_for_old_fin() {
        use discovery_wire::{Kind, Message, Party, SIZE};
        use std::net::{Ipv4Addr, UdpSocket};
        let reservation = UdpSocket::bind("127.0.0.1:0").unwrap();
        let discovery_port = reservation.local_addr().unwrap().port();
        drop(reservation);
        let config = PicoFiTcpConfig {
            discovery: true,
            discovery_port,
            discovery_interface: None,
            mode: TcpMode::Server,
            address: "0.0.0.0:0".into(),
            allowed_peer: None,
        };
        let mut device = PicoFiTcp::open(&config).unwrap();
        let discovery = UdpSocket::bind("127.0.0.1:0").unwrap();
        discovery
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut previous_boot = None;
        for nonce in [10, 11] {
            let query = Message {
                kind: Kind::Query,
                party: Party::Pico,
                port: 0,
                nonce,
                identity: [2, 3, 4, 5, 6, 7],
            };
            discovery
                .send_to(&query.encode(), (Ipv4Addr::LOCALHOST, discovery_port))
                .unwrap();
            let mut bytes = [0; SIZE];
            let (n, _) = discovery.recv_from(&mut bytes).unwrap();
            let offer = Message::decode(&bytes[..n]).unwrap();
            assert!(offer.compatible_offer(query));
            assert_ne!(offer.port, 0);
            let mut peer = TcpStream::connect((Ipv4Addr::LOCALHOST, offer.port)).unwrap();
            handshake(&mut peer, true).unwrap();
            peer.set_nonblocking(false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while device.send_data(&[nonce as u8]).is_err() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let mut frame = [0; 5];
            peer.read_exact(&mut frame).unwrap();
            assert_eq!(frame, [0xb5, 0x4e, 1, 0, nonce as u8]);
            peer.write_all(&[0xb5, 0x4e, 1, 0, 42]).unwrap();
            let mut received = vec![];
            while received.is_empty() {
                assert!(Instant::now() < deadline);
                device
                    .recv_serialized_packets(&mut |frame| received.push(frame))
                    .unwrap();
                std::thread::yield_now();
            }
            assert_eq!(received, vec![vec![42]]);
            if nonce == 10 {
                let mut invalid = TcpStream::connect((Ipv4Addr::LOCALHOST, offer.port)).unwrap();
                invalid.write_all(b"INVALID").unwrap();
                drop(invalid);
                while device.send_data(&[77]).is_err() {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                peer.read_exact(&mut frame).unwrap();
                assert_eq!(frame, [0xb5, 0x4e, 1, 0, 77]);
                // Simulate an interrupted old TCP frame with no FIN/RST. A
                // restarted Pico can use a new address/port while Linux still
                // considers the old connection established.
                peer.write_all(&[0xb5, 0x4e, 4, 0, 0xaa]).unwrap();
                previous_boot = Some(peer);
                continue;
            }
            peer.shutdown(std::net::Shutdown::Both).unwrap();
            drop(peer);
            while device.shared.ready_generation.load(Ordering::Acquire) != 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
        drop(previous_boot);
    }
    #[test]
    fn client_worker_discovers_pico_server_and_reconnects_to_a_new_port() {
        use discovery_wire::{Kind, Message, Party, SIZE};
        use std::net::{Ipv4Addr, UdpSocket};
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let discovery = LanDiscovery::open_at(
            TcpMode::Client,
            0,
            None,
            "127.0.0.1:0".parse().unwrap(),
            vec![udp.local_addr().unwrap()],
        )
        .unwrap();
        let config = PicoFiTcpConfig {
            discovery: true,
            discovery_port: udp.local_addr().unwrap().port(),
            discovery_interface: None,
            mode: TcpMode::Client,
            address: "0.0.0.0:0".into(),
            allowed_peer: None,
        };
        let (tx, outgoing) = mpsc::sync_channel(DEPTH);
        let (incoming, rx) = mpsc::sync_channel(DEPTH);
        let ready = Arc::new(AtomicU64::new(0));
        let (ota, ota_worker) = OtaPort::new(ready.clone(), "test".into());
        let shared = Arc::new(Shared {
            ready_generation: ready,
            generation: AtomicU64::new(0),
            tx,
            ota,
        });
        let weak = Arc::downgrade(&shared);
        let address = config.address.parse().unwrap();
        let mut device = PicoFiTcp {
            shared,
            rx: Arc::new(Mutex::new(rx)),
            side: None,
            exhausted: false,
        };
        let handle = std::thread::spawn(move || {
            worker(
                weak,
                outgoing,
                incoming,
                ota_worker,
                None,
                address,
                config,
                Some(discovery),
            )
        });
        for value in [41, 42] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let mut bytes = [0; SIZE];
            let (n, source) = udp.recv_from(&mut bytes).unwrap();
            let query = Message::decode(&bytes[..n]).unwrap();
            assert_eq!(query.party, Party::GroundStation);
            let offer = Message {
                kind: Kind::Offer,
                party: Party::Pico,
                port: listener.local_addr().unwrap().port(),
                nonce: query.nonce,
                identity: [2, 9, 8, 7, 6, 5],
            };
            udp.send_to(&offer.encode(), source).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut peer = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            handshake(&mut peer, false).unwrap();
            peer.set_nonblocking(false).unwrap();
            while device.send_data(&[value]).is_err() {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            let mut frame = [0; 5];
            peer.read_exact(&mut frame).unwrap();
            assert_eq!(frame, [0xb5, 0x4e, 1, 0, value]);
            peer.shutdown(std::net::Shutdown::Both).unwrap();
            while device.shared.ready_generation.load(Ordering::Acquire) != 0 {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
        drop(device);
        handle.join().unwrap();
    }
    #[test]
    fn fragmented_and_coalesced_frames_preserve_every_payload() {
        let (mut a, mut b) = pair();
        b.set_nonblocking(true).unwrap();
        let mut d = Decoder::default();
        a.write_all(&[0xb5]).unwrap();
        assert!(d.read(&mut b).unwrap().is_none());
        a.write_all(&[0x4e, 3, 0, 1, 2, 3, 0xb5, 0x4e, 1, 0, 9])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut frames = vec![];
        while frames.len() < 2 && Instant::now() < deadline {
            if let Some(p) = d.read(&mut b).unwrap() {
                frames.push(p)
            }
        }
        assert_eq!(
            frames,
            vec![(Stream::Data, vec![1, 2, 3]), (Stream::Data, vec![9])]
        );
    }
    #[test]
    fn malformed_and_oversize_frames_fail_without_unbounded_storage() {
        for header in [
            [0, 0, 1, 0],
            [0xb5, 0x4e, 1, 16],
            [0xb5, 0x4e, 0, 0],
            [0xb6, 0x4f, 1, 16],
            [0xb6, 0x4f, 0, 0],
            [0xb6, 0x4e, 1, 0],
        ] {
            let d = Decoder {
                bytes: header.to_vec(),
            };
            assert!(d.needed().is_err());
            assert_eq!(d.bytes.len(), 4)
        }
    }
    #[test]
    fn bounded_admission_rejects_disconnected_and_full_queues() {
        let (tx, _outgoing) = mpsc::sync_channel(1);
        let (_incoming, rx) = mpsc::sync_channel(1);
        let ready = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(Shared {
            ota: OtaPort::new(ready.clone(), "test".into()).0,
            ready_generation: ready,
            generation: AtomicU64::new(1),
            tx,
        });
        let mut device = PicoFiTcp {
            shared: shared.clone(),
            rx: Arc::new(Mutex::new(rx)),
            side: None,
            exhausted: false,
        };
        assert!(device.send_data(&[1]).is_err());
        shared.ready_generation.store(1, Ordering::Release);
        device.send_data(&[1]).unwrap();
        let error = device.send_data(&[2]).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(device.send_data(&vec![0; MAX + 1]).is_err());
    }
    #[test]
    fn server_accepts_existing_pico_handshake_and_independent_writer() {
        // Manual configuration needs a nonzero port. Another parallel socket
        // test can claim a released reservation before open binds it; retry
        // only that setup race, keeping all handshake assertions unchanged.
        let (device, address) = (0..16)
            .find_map(|_| {
                let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
                let address = reserved.local_addr().unwrap();
                drop(reserved);
                let config = PicoFiTcpConfig {
                    discovery: false,
                    discovery_port: discovery_wire::PORT,
                    discovery_interface: None,
                    mode: TcpMode::Server,
                    address: address.to_string(),
                    allowed_peer: None,
                };
                match PicoFiTcp::open(&config) {
                    Ok(device) => Some((device, address)),
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse) =>
                    {
                        None
                    }
                    Err(error) => panic!("{error:#}"),
                }
            })
            .expect("manual server could not acquire a port after sixteen reservations");
        let mut peer = TcpStream::connect(address).unwrap();
        handshake(&mut peer, true).unwrap();
        peer.set_nonblocking(false).unwrap();
        let mut writer = device.try_clone_tx().unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while writer.send_data(&[9]).is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut bytes = [0; 5];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, [0xb5, 0x4e, 1, 0, 9]);
    }
    #[test]
    fn invalid_handshake_is_rejected_and_public_server_requires_peer() {
        let (mut a, mut b) = pair();
        a.write_all(b"NOTPICO").unwrap();
        assert!(handshake(&mut b, false).is_err());
        let config = PicoFiTcpConfig {
            discovery: false,
            discovery_port: discovery_wire::PORT,
            discovery_interface: None,
            mode: TcpMode::Server,
            address: "0.0.0.0:0".into(),
            allowed_peer: None,
        };
        assert!(PicoFiTcp::open(&config).is_err());
    }
    #[test]
    fn client_server_roundtrip_reconnect_and_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let cfg = PicoFiTcpConfig {
            discovery: false,
            discovery_port: discovery_wire::PORT,
            discovery_interface: None,
            mode: TcpMode::Client,
            address: address.to_string(),
            allowed_peer: None,
        };
        let mut device = PicoFiTcp::open(&cfg).unwrap();
        let fence = device.connection_generation().unwrap();
        let writer = device.try_clone_tx().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &fence,
            &writer.connection_generation().unwrap()
        ));
        drop(writer);
        assert_eq!(
            fence.load(Ordering::Acquire),
            0,
            "no ready generation before PICOFI1 handshake"
        );
        let (mut peer, _) = listener.accept().unwrap();
        handshake(&mut peer, false).unwrap();
        peer.set_nonblocking(false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while device.send_data(&[7, 8]).is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut got = [0; 6];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(got, [0xb5, 0x4e, 2, 0, 7, 8]);
        let first_generation = fence.load(Ordering::Acquire);
        assert!(first_generation > 0);
        drop(peer);
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(
            fence.load(Ordering::Acquire),
            0,
            "new socket cannot reuse old ready ownership before handshake"
        );
        handshake(&mut peer, false).unwrap();
        peer.set_nonblocking(false).unwrap();
        peer.write_all(&[0xb5, 0x4e, 2, 0, 4, 5]).unwrap();
        let mut frames = vec![];
        while frames.is_empty() {
            assert!(Instant::now() < deadline);
            device
                .recv_serialized_packets(&mut |p| frames.push(p))
                .unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(frames, vec![vec![4, 5]]);
        assert!(
            fence.load(Ordering::Acquire) > first_generation,
            "a real new handshake publishes a new generation"
        );
        let weak = Arc::downgrade(&device.shared);
        drop(device);
        while weak.strong_count() != 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
#[cfg(test)]
#[path = "picofi_tcp_ota_tests.rs"]
mod ota_tests;
