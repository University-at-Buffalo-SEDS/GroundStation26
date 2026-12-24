//! A fake Pico-Fi for tests: the PICOFI1 handshake, `B5 4E` bridge data and
//! the `B6 4F` update protocol of Pico-Fi `OTA.md`, on either side of the
//! TCP connection (the station's hosted server, or the station as client).
use super::picofi::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELLO: &[u8; 7] = b"PICOFI1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    /// The station hosts the server; the Pico connects (client roles).
    StationServer(SocketAddr),
    /// The Pico listens; the station connects (server roles).
    PicoServer,
}

#[derive(Default)]
pub(super) struct FakeState {
    pub header: Option<Vec<u8>>,
    pub total: u32,
    pub image: Vec<u8>,
    pub phase: u8,
    pub trial: bool,
    pub signature_ok: bool,
    pub installed: bool,
    /// Every request as (op, CHUNK offset or 0).
    pub requests: Vec<(u8, u32)>,
    /// Bridge payloads received from the station, with their delay in µs.
    pub data: Vec<(Vec<u8>, u128)>,
    /// Bridge frames the fake sent to the station.
    pub uplink_sent: usize,
    /// Close the connection after this many CHUNK requests (once).
    pub drop_after_chunks: Option<usize>,
    /// Lose the reply to this CHUNK request (once).
    pub lose_chunk_reply: Option<usize>,
    pub chunks_seen: usize,
    pub connections: usize,
    /// Close the connection on INSTALL after acting on it, without a reply
    /// (the Pico restarting).
    pub drop_on_install: bool,
    /// Close the connection and stay away while set (unplugged).
    pub away: bool,
}

pub(super) struct FakePico {
    pub state: Arc<Mutex<FakeState>>,
    pub address: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for FakePico {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn reply(op: u8, seq: u8, code: u8, s: &FakeState, message: &str) -> Vec<u8> {
    let mut out = vec![op | 0x80, seq, code, s.phase];
    out.extend_from_slice(&(s.image.len() as u32).to_le_bytes());
    out.extend_from_slice(&s.total.to_le_bytes());
    let mut version = [0_u8; 16];
    if let Some(h) = &s.header {
        version.copy_from_slice(&h[12..28]);
    }
    out.extend_from_slice(&version);
    out.push(u8::from(s.trial));
    out.push(message.len() as u8);
    out.extend_from_slice(message.as_bytes());
    out
}

/// The Pico's side of one request; None loses the reply.
fn handle(s: &mut FakeState, request: &[u8]) -> Option<Vec<u8>> {
    let (op, seq, body) = (request[0], request[1], &request[2..]);
    let offset = if op == OP_CHUNK && body.len() >= 4 {
        u32::from_le_bytes(body[..4].try_into().unwrap())
    } else {
        0
    };
    s.requests.push((op, offset));
    let code = match op {
        OP_BEGIN => {
            if body.len() != HEADER_LEN || &body[..4] != b"PFFW" {
                2
            } else if s.trial {
                14
            } else {
                if s.header.as_deref() != Some(body) || s.phase == 3 || s.phase == 0 {
                    s.header = Some(body.to_vec());
                    s.total = u32::from_le_bytes(body[8..12].try_into().unwrap());
                    s.image.clear();
                    s.phase = 1;
                }
                0
            }
        }
        OP_CHUNK => {
            s.chunks_seen += 1;
            if s.lose_chunk_reply == Some(s.chunks_seen) {
                s.lose_chunk_reply = None;
                // The write happens; only the reply is lost.
                let data = &body[4..];
                if offset as usize == s.image.len() {
                    s.image.extend_from_slice(data);
                }
                return None;
            }
            let data = &body[4..];
            if s.phase != 1 {
                9
            } else if offset as usize > s.image.len() {
                5
            } else {
                let have = s.image.len() - offset as usize;
                if data.len() > have {
                    s.image.extend_from_slice(&data[have..]);
                }
                if s.image.len() > s.total as usize {
                    6
                } else {
                    0
                }
            }
        }
        OP_END => {
            if s.phase != 1 {
                9
            } else if s.image.len() < s.total as usize {
                7
            } else if s.signature_ok {
                s.phase = 2;
                0
            } else {
                s.phase = 3;
                8
            }
        }
        OP_STATUS => 0,
        OP_INSTALL => {
            if s.phase != 2 {
                11
            } else {
                s.phase = 4;
                s.installed = true;
                0
            }
        }
        OP_ABORT => {
            s.header = None;
            s.image.clear();
            s.total = 0;
            s.phase = 0;
            0
        }
        OP_CONFIRM => {
            if s.trial {
                s.trial = false;
                0
            } else {
                17
            }
        }
        _ => 15,
    };
    Some(reply(op, seq, code, s, code_name(code)))
}

fn frame(magic: [u8; 2], payload: &[u8]) -> Vec<u8> {
    let mut f = magic.to_vec();
    f.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    f.extend_from_slice(payload);
    f
}

impl FakePico {
    pub(super) fn start(side: Side, base: Instant) -> Self {
        let state = Arc::new(Mutex::new(FakeState {
            signature_ok: true,
            ..FakeState::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let listener = match side {
            Side::PicoServer => {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                l.set_nonblocking(true).unwrap();
                Some(l)
            }
            Side::StationServer(_) => None,
        };
        let address = listener.as_ref().map(|l| l.local_addr().unwrap());
        let (st, sp) = (state.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !sp.load(Ordering::Acquire) {
                if st.lock().unwrap().away {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let socket = match (&listener, side) {
                    (Some(l), _) => match l.accept() {
                        Ok((mut s, _)) => {
                            s.set_nonblocking(false).unwrap();
                            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                            let mut hello = [0; 7];
                            if s.read_exact(&mut hello).is_err() || &hello != HELLO {
                                continue;
                            }
                            s.write_all(HELLO).unwrap();
                            Some(s)
                        }
                        Err(_) => None,
                    },
                    (None, Side::StationServer(at)) => {
                        match TcpStream::connect_timeout(&at, Duration::from_millis(200)) {
                            Ok(mut s) => {
                                s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                                s.write_all(HELLO).unwrap();
                                let mut hello = [0; 7];
                                if s.read_exact(&mut hello).is_ok() && &hello == HELLO {
                                    Some(s)
                                } else {
                                    None
                                }
                            }
                            Err(_) => None,
                        }
                    }
                    (None, Side::PicoServer) => unreachable!(),
                };
                let Some(socket) = socket else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                st.lock().unwrap().connections += 1;
                serve(socket, &st, &sp, base);
            }
        });
        Self {
            state,
            address,
            stop,
            thread: Some(thread),
        }
    }
}

/// One connection: answers requests, echoes nothing, and sends one bridge
/// frame of its own before every reply (telemetry interleaved with replies).
fn serve(mut socket: TcpStream, state: &Mutex<FakeState>, stop: &AtomicBool, base: Instant) {
    socket.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    while !stop.load(Ordering::Acquire) {
        if state.lock().unwrap().away {
            let _ = socket.shutdown(std::net::Shutdown::Both);
            return;
        }
        match socket.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return,
        }
        while bytes.len() >= 4 {
            let n = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
            if bytes.len() < 4 + n {
                break;
            }
            let magic = [bytes[0], bytes[1]];
            let payload = bytes[4..4 + n].to_vec();
            bytes.drain(..4 + n);
            let mut s = state.lock().unwrap();
            match magic {
                [0xb5, 0x4e] => {
                    let sent = u128::from_le_bytes(payload[..16].try_into().unwrap());
                    let delay = base.elapsed().as_micros().saturating_sub(sent);
                    s.data.push((payload, delay));
                }
                [0xb6, 0x4f] => {
                    let out = handle(&mut s, &payload);
                    let drop_now = (payload[0] == OP_CHUNK
                        && s.drop_after_chunks.is_some_and(|k| s.chunks_seen >= k))
                        || (payload[0] == OP_INSTALL && s.drop_on_install);
                    let telemetry = frame([0xb5, 0x4e], &[0xee, s.uplink_sent as u8]);
                    s.uplink_sent += 1;
                    drop(s);
                    socket.set_nonblocking(false).unwrap();
                    let _ = socket.write_all(&telemetry);
                    if drop_now {
                        state.lock().unwrap().drop_after_chunks = None;
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                        return;
                    }
                    if let Some(out) = out {
                        let _ = socket.write_all(&frame([0xb6, 0x4f], &out));
                    }
                    socket.set_nonblocking(true).unwrap();
                }
                _ => panic!("the station sent an unknown frame {magic:02x?}"),
            }
        }
    }
}

/// A `.pfw` bundle of `len` image bytes (the signature is not checked here).
pub(super) fn bundle(len: usize, version: &str) -> Vec<u8> {
    let mut header = vec![0_u8; HEADER_LEN];
    header[..4].copy_from_slice(b"PFFW");
    header[4] = 1;
    header[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    header[12..12 + version.len()].copy_from_slice(version.as_bytes());
    header[96..96 + 16].copy_from_slice(b"gateway-ethernet");
    header.extend((0..len).map(|i| (i * 7 + i / 251) as u8));
    header
}
