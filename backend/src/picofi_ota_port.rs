//! Pico-Fi firmware-update frames (`B6 4F`, u16 LE length, payload) on the
//! same TCP connection as the bridge data (`B5 4E`), in both link modes: the
//! station as client of a Pico server, and the station's hosted server that a
//! client-role Pico connects to (Pico-Fi `OTA.md`).
//!
//! Bridge data always wins: the socket worker takes an update frame only when
//! no bridge frame is waiting, update frames have their own queue (one frame
//! deep), so they never take a bridge queue slot, and replies go to their own
//! channel, dropped rather than waited for when it is full. The update side
//! only ever calls `try_send`; nothing here can block the router, the socket
//! worker or a command such as ABORT or Launch.
//!
//! A request that times out while still queued is withdrawn: each request has
//! an id, the worker claims that id before it writes the frame, and the
//! exchange takes the claim back on timeout. A withdrawn frame is skipped and
//! never sent (`PortError::Withdrawn`); one the worker already took went out
//! and only its reply is missing (`PortError::Timeout`).
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

pub(super) const DATA_MAGIC: [u8; 2] = [0xb5, 0x4e];
pub(super) const UPDATE_MAGIC: [u8; 2] = [0xb6, 0x4f];
/// One request in flight (`OTA.md`: send one request, wait for its reply).
const REQUEST_DEPTH: usize = 1;
const REPLY_DEPTH: usize = 4;
/// The largest request: CHUNK = op, seq, u32 offset, 1024 bytes.
pub(crate) const MAX_REQUEST: usize = 2 + 4 + 1024;

/// Why an exchange produced no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PortError {
    /// No bridge session is up (the Pico is away or reconnecting).
    NotConnected,
    /// The session ended or was replaced while waiting; the reply is lost.
    Reconnected,
    /// The request went out but no reply came in time; it may be resent.
    /// After INSTALL this means the Pico may be restarting.
    Timeout,
    /// No reply in time and the request never went out (the link stayed
    /// busy): it was withdrawn from the queue and will not be sent.
    Withdrawn,
    /// The request is malformed (empty or too long).
    Invalid,
}

impl std::fmt::Display for PortError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotConnected => "the Pico-Fi bridge link is not connected",
            Self::Reconnected => "the Pico-Fi bridge link reconnected before the reply",
            Self::Timeout => "timed out waiting for the Pico-Fi reply",
            Self::Withdrawn => {
                "the request did not go out in time (the Pico-Fi link stayed busy); it was withdrawn and not sent"
            }
            Self::Invalid => "invalid Pico-Fi update request",
        })
    }
}

/// A failed exchange: why, and whether the request may have reached the Pico.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failed {
    pub(crate) error: PortError,
    pub(crate) may_have_gone_out: bool,
}

/// The update side of one Pico-Fi TCP link.
pub(crate) struct OtaPort {
    ready_generation: Arc<AtomicU64>,
    /// (session, request id, frame).
    requests: SyncSender<(u64, u64, Vec<u8>)>,
    /// Id of the request queued and not yet taken by the worker, 0 none.
    queued: Arc<AtomicU64>,
    next_id: AtomicU64,
    /// Held for a whole request and its reply: one exchange at a time.
    replies: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<(u64, Vec<u8>)>>,
    label: String,
    dropped_replies: AtomicU64,
}

/// The socket worker's ends of the update queues.
pub(super) struct WorkerSide {
    pub(super) requests: Receiver<(u64, u64, Vec<u8>)>,
    /// Shared with the port: the worker claims a request's id before sending it.
    pub(super) queued: Arc<AtomicU64>,
    pub(super) replies: tokio::sync::mpsc::Sender<(u64, Vec<u8>)>,
}

impl WorkerSide {
    /// Drops requests queued for an earlier session.
    pub(super) fn drain(&self) {
        while self.requests.try_recv().is_ok() {}
    }

    /// Hands a reply to the waiting exchange. Never blocks: with the channel
    /// full the reply is dropped and the station resends after its timeout.
    pub(super) fn deliver(&self, port: Option<&OtaPort>, generation: u64, payload: Vec<u8>) {
        if self.replies.try_send((generation, payload)).is_err()
            && let Some(port) = port
        {
            port.dropped_replies.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The next frame for the socket: a bridge frame whenever one waits, an
/// update frame only when none does. Frames of another session, and update
/// frames whose exchange withdrew them (timed out), are skipped.
pub(super) fn next_outgoing(
    data: &Receiver<(u64, Vec<u8>)>,
    update: &Receiver<(u64, u64, Vec<u8>)>,
    queued: &AtomicU64,
    generation: u64,
) -> Result<Option<Vec<u8>>, ()> {
    loop {
        match data.try_recv() {
            Ok((g, bytes)) if g == generation => return Ok(Some(bytes)),
            Ok(_) => continue,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => return Err(()),
        }
    }
    loop {
        match update.try_recv() {
            Ok((g, id, bytes))
                if g == generation
                    && queued
                        .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok() =>
            {
                return Ok(Some(bytes));
            }
            Ok(_) => continue,
            Err(_) => return Ok(None),
        }
    }
}

pub(super) fn frame(magic: [u8; 2], payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.extend_from_slice(&magic);
    frame.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

impl OtaPort {
    pub(super) fn new(ready_generation: Arc<AtomicU64>, label: String) -> (Arc<Self>, WorkerSide) {
        let (requests, worker_requests) = mpsc::sync_channel(REQUEST_DEPTH);
        let (worker_replies, replies) = tokio::sync::mpsc::channel(REPLY_DEPTH);
        let queued = Arc::new(AtomicU64::new(0));
        let port = Arc::new(Self {
            ready_generation,
            requests,
            queued: queued.clone(),
            next_id: AtomicU64::new(1),
            replies: tokio::sync::Mutex::new(replies),
            label,
            dropped_replies: AtomicU64::new(0),
        });
        (
            port,
            WorkerSide {
                requests: worker_requests,
                queued,
                replies: worker_replies,
            },
        )
    }

    /// The link as configured (mode and address).
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    /// A bridge session is up (TCP connected and the PICOFI1 handshake done).
    pub(crate) fn connected(&self) -> bool {
        self.ready_generation.load(Ordering::Acquire) != 0
    }

    /// Replies dropped because nobody was waiting with room for them.
    #[cfg(test)]
    pub(crate) fn dropped_replies(&self) -> u64 {
        self.dropped_replies.load(Ordering::Relaxed)
    }

    /// Waits up to `limit` for a bridge session.
    pub(crate) async fn wait_connected(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while !self.connected() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    /// Sends one request (`op`, `seq`, payload) and waits for the reply with
    /// the same `seq` and `op | 0x80` from the same session. Replies to
    /// earlier requests are skipped. (The station uses `exchange_tracked`.)
    #[cfg(test)]
    pub(crate) async fn exchange(
        &self,
        request: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, PortError> {
        self.exchange_tracked(request, limit)
            .await
            .map_err(|failed| failed.error)
    }

    /// `exchange`, also saying whether a failed request may have reached the
    /// Pico: `may_have_gone_out` is false only when the worker provably never
    /// wrote the frame (no session, or the request was withdrawn unclaimed).
    pub(crate) async fn exchange_tracked(
        &self,
        request: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, Failed> {
        let unsent = |error| Failed {
            error,
            may_have_gone_out: false,
        };
        if request.len() < 2 || request.len() > MAX_REQUEST {
            return Err(unsent(PortError::Invalid));
        }
        let mut replies = self.replies.lock().await;
        while replies.try_recv().is_ok() {}
        let generation = self.ready_generation.load(Ordering::Acquire);
        if generation == 0 {
            return Err(unsent(PortError::NotConnected));
        }
        // Claim taken back: never written. Otherwise the worker wrote it (or
        // was writing it) and only the reply is missing.
        let failed = |error, withdrawn: bool| Failed {
            error,
            may_have_gone_out: !withdrawn,
        };
        let deadline = tokio::time::Instant::now() + limit;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // Claimable from now on; a withdrawn older frame still in the queue
        // carries another id and is skipped.
        self.queued.store(id, Ordering::Release);
        let mut pending = Some(frame(UPDATE_MAGIC, request));
        loop {
            if self.ready_generation.load(Ordering::Acquire) != generation {
                return Err(failed(PortError::Reconnected, self.withdraw(id)));
            }
            if let Some(bytes) = pending.take() {
                // The queue holds one frame; it is free once the worker
                // took (or skipped) the previous one.
                match self.requests.try_send((generation, id, bytes)) {
                    Ok(()) => {}
                    Err(TrySendError::Full((_, _, bytes))) => pending = Some(bytes),
                    Err(TrySendError::Disconnected(_)) => {
                        return Err(failed(PortError::NotConnected, self.withdraw(id)));
                    }
                }
            }
            let wait = if pending.is_some() {
                Duration::from_millis(2)
            } else {
                Duration::from_millis(20)
            };
            let until = deadline.min(tokio::time::Instant::now() + wait);
            match tokio::time::timeout_at(until, replies.recv()).await {
                Ok(Some((g, reply))) => {
                    if pending.is_none()
                        && g == generation
                        && reply.len() >= 2
                        && reply[0] == request[0] | 0x80
                        && reply[1] == request[1]
                    {
                        return Ok(reply);
                    }
                }
                Ok(None) => {
                    return Err(failed(PortError::NotConnected, self.withdraw(id)));
                }
                Err(_) if tokio::time::Instant::now() >= deadline => {
                    return Err(if self.withdraw(id) {
                        failed(PortError::Withdrawn, true)
                    } else {
                        failed(PortError::Timeout, false)
                    });
                }
                Err(_) => {}
            }
        }
    }

    /// Takes back request `id` if the worker has not claimed it: true when it
    /// was never sent.
    fn withdraw(&self, id: u64) -> bool {
        self.queued
            .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

static PORTS: LazyLock<Mutex<Vec<Weak<OtaPort>>>> = LazyLock::new(|| Mutex::new(Vec::new()));

pub(super) fn register(port: &Arc<OtaPort>) {
    let mut ports = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    ports.retain(|p| p.strong_count() > 0);
    ports.push(Arc::downgrade(port));
}

/// `current`'s answer when the station has no Pico-Fi link.
pub(crate) const NO_LINK: &str = "no Pico-Fi TCP link is configured on this station";

/// The station's Pico-Fi link, if exactly one is open.
pub(crate) fn current() -> Result<Arc<OtaPort>, String> {
    let mut ports = PORTS.lock().unwrap_or_else(|e| e.into_inner());
    ports.retain(|p| p.strong_count() > 0);
    let live = ports.iter().filter_map(Weak::upgrade).collect::<Vec<_>>();
    match live.len() {
        0 => Err(NO_LINK.into()),
        1 => Ok(live.into_iter().next().expect("one port")),
        n => Err(format!(
            "{n} Pico-Fi TCP links are open; Pico-Fi updates need exactly one"
        )),
    }
}
