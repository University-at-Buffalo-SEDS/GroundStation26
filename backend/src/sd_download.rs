//! Network download of board SD files into the offline SD recovery pipeline.
//!
//! Boards serve their SD card on SEDSnet P2P stream port 4511 with the SD
//! transfer protocol v2 (`docs/backend/sd-transfer.md`, [`xfer`]): the station
//! OPENs a byte range, the board streams it as independent 16 KiB blocks in
//! SDX ([`sdx`], lossless binary rows, about 5-6x smaller than the CSV) paced
//! to the rate and window the station sets, and the station acknowledges
//! selectively, verifies each block's length and CRC-32, appends the verified
//! prefix to a `.part` file and finally compares the board's SHA-256 of the
//! file with its own copy's. A transfer can be paused (rate 0), cancelled and
//! resumed at any committed byte. Transfers run one at a time and are only
//! admitted (and only continue) in Idle, Landed or Recovery with no
//! fill/launch sequence active. Completed files are handed to
//! `recording_sd::upload` unchanged, so the existing import, provenance and
//! "SD rows win" merge rules apply.
//!
//! The DAQ serves `/LAUNCH`, `/UTC` and `/NO_UTC` (directories 0..2); the
//! Flight Computer serves its card root (directory 0, `ROOT` here, listing
//! `irec*.csv`), and its ground-test image also the IGT replay dataset
//! (directory 1, `/IGT`, read by [`fc_igt_dataset`] for provenance only). The
//! FC is collected automatically after landing by [`fc`].
use crate::{
    auth::Permission,
    state::AppState,
    types::{Board, FlightState},
};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use sedsnet::router::{P2pStreamEventKind, P2pStreamId, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

mod fetch;
mod jobs;
pub(crate) mod launch_match;
mod listing;
mod stream;
mod transfer;
pub(crate) use fetch::*;
pub use jobs::*;
pub use listing::*;
use stream::*;
pub(crate) use transfer::*;

pub const SD_FILE_STREAM_PORT: u16 = 4511;
use xfer::{
    OP_CANCEL, OP_CONFIRM, OP_LIST, RESPONSE as RESPONSE_FLAG, STATUS_BUSY, STATUS_END, STATUS_OK,
};
const STATUS_BAD_MESSAGE: u8 = 1;
const STATUS_BAD_STATE: u8 = 2;
const LIST_HEADER: usize = 12;
const ENTRY_OPEN: u8 = 0x01;
const NAME_MAX: usize = 63;
/// Unit of the lead-up's tail reads and binary-search probes.
pub const BLOCK_BYTES: u64 = 512;
pub const DIRECTORIES: [&str; 3] = ["LAUNCH", "UTC", "NO_UTC"];
/// The FC serves its card root only (directory 0).
pub const FC_DIRECTORIES: [&str; 1] = ["ROOT"];
const MAX_ENTRIES_PER_DIR: u16 = 4096;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const GATE_POLL: Duration = Duration::from_millis(100);
const MAX_RETRIES: u32 = 6;
const SOURCE_PORT_FIRST: u16 = 60_000;
const SOURCE_PORT_LAST: u16 = 64_999;

static MANAGER: LazyLock<Manager> = LazyLock::new(Manager::default);
/// Transfer ids differ between streams too (a stale DATA of an earlier
/// stream can never match).
static NEXT_XFER: AtomicU8 = AtomicU8::new(1);

/// Boards whose current firmware serves the SD download stream.
pub fn supports_sd_download(board: Board) -> bool {
    matches!(board, Board::DaqBoard | Board::FlightComputer)
}

/// The directory table a board serves, by wire index.
pub fn directories(board: Board) -> &'static [&'static str] {
    match board {
        Board::FlightComputer => &FC_DIRECTORIES,
        _ => &DIRECTORIES,
    }
}

/// Downloads run only while nothing is being filled, armed or flown.
pub fn download_allowed(state: FlightState) -> bool {
    matches!(
        state,
        FlightState::Idle | FlightState::Landed | FlightState::Recovery
    )
}

fn station_gate(state: &AppState) -> Option<String> {
    let flight = state.local_flight_state_snapshot();
    if !download_allowed(flight) {
        return Some(format!(
            "SD downloads run only in Idle, Landed or Recovery (now {flight:?})"
        ));
    }
    if state.operator_queue.fill_launch_active() {
        return Some("SD downloads are paused while a fill/launch sequence is active".into());
    }
    None
}

pub(crate) type Gate = Arc<dyn Fn() -> Option<String> + Send + Sync>;

fn max_bytes_per_second() -> u64 {
    std::env::var("GS_SD_DOWNLOAD_MAX_BYTES_PER_SEC")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (512..=262_144).contains(value))
        .unwrap_or(16 * 1024)
}

/// Operator downloads: the FC is usually reached over the AV-bay radio, so
/// its rate follows the FC collection's link rule (radio 512 B/s).
fn max_bytes_per_second_for(state: &AppState, board: Board) -> u64 {
    match board {
        Board::FlightComputer => fc::rate(fc::link(state)),
        _ => max_bytes_per_second(),
    }
}

// ---------------------------------------------------------------- wire codec

fn encode_list(dir: u8, index: u16) -> [u8; 4] {
    let i = index.to_le_bytes();
    [OP_LIST, dir, i[0], i[1]]
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListFrame {
    status: u8,
    dir: u8,
    index: u16,
    size: u32,
    flags: u8,
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Frame {
    List(ListFrame),
    Open(xfer::OpenAnswer),
    Hash(xfer::HashAnswer),
    Cancel(u8),
    Confirm(u8),
}

fn u32_at(p: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(p[at..at + 4].try_into().expect("four bytes"))
}

/// Answers other than DATA (which [`Fetch`] reads itself).
fn decode_frame(p: &[u8]) -> Option<Frame> {
    match *p.first()? {
        b if b == OP_LIST | RESPONSE_FLAG => {
            if p.len() < LIST_HEADER {
                return None;
            }
            let name_len = p[10] as usize;
            if p.len() != LIST_HEADER + name_len {
                return None;
            }
            let name = std::str::from_utf8(&p[LIST_HEADER..]).ok()?.to_owned();
            Some(Frame::List(ListFrame {
                status: p[1],
                dir: p[2],
                index: u16::from_le_bytes([p[3], p[4]]),
                size: u32_at(p, 5),
                flags: p[9],
                name,
            }))
        }
        b if b == xfer::OP_OPEN | RESPONSE_FLAG => xfer::OpenAnswer::decode(p).map(Frame::Open),
        b if b == xfer::OP_HASH | RESPONSE_FLAG => xfer::HashAnswer::decode(p).map(Frame::Hash),
        b if b == OP_CANCEL | RESPONSE_FLAG && p.len() == 2 => Some(Frame::Cancel(p[1])),
        b if b == OP_CONFIRM | RESPONSE_FLAG && p.len() == 2 => Some(Frame::Confirm(p[1])),
        _ => None,
    }
}

/// Same leaf-name rule as the firmware: no separators, not dot-only.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        && name.bytes().any(|b| b != b'.')
}

fn dir_index(board: Board, dir: &str) -> Option<u8> {
    directories(board)
        .iter()
        .position(|d| d.eq_ignore_ascii_case(dir))
        .map(|i| i as u8)
}

fn status_text(status: u8) -> &'static str {
    match status {
        0 => "ok",
        1 => "bad message",
        2 => {
            "board refused: not in an SD download state (DAQ: Idle/Landed/Recovery without launch logging; FC: Landed/Recovery)"
        }
        3 => "board busy",
        4 => "file not found on SD card",
        5 => "SD read error",
        6 => "end of file",
        7 => "bad offset",
        _ => "unknown board status",
    }
}

// ------------------------------------------------------------- job manager

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Queued,
    Connecting,
    Transferring,
    Complete,
    Paused,
    Cancelling,
    Cancelled,
    Failed,
}

impl Phase {
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Connecting | Self::Transferring | Self::Cancelling
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobStatus {
    pub id: u64,
    pub board: String,
    pub dir: String,
    pub name: String,
    pub phase: Phase,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub resumed_from: u64,
    pub bytes_per_second: u64,
    pub message: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
    /// READ answers whose CRC-32 did not match and were requested again.
    #[serde(default)]
    pub crc_errors: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RemoteFile {
    pub dir: String,
    pub name: String,
    pub size: u64,
    pub open: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub board: String,
    pub listed_at_ms: u64,
    pub files: Vec<RemoteFile>,
}

struct JobEntry {
    status: JobStatus,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub(crate) struct Manager {
    jobs: Mutex<HashMap<u64, JobEntry>>,
    listings: Mutex<HashMap<String, Listing>>,
    listing_busy: AtomicBool,
    next_id: AtomicU64,
    next_port: AtomicU16,
}

impl Manager {
    fn create_job(
        &self,
        board: Board,
        dir: &str,
        name: &str,
    ) -> Result<(u64, Arc<AtomicBool>), String> {
        let mut jobs = self.jobs.lock().expect("sd download jobs");
        if let Some(active) = jobs.values().find(|job| job.status.phase.is_active()) {
            return Err(format!(
                "SD download {} ({}) is already active",
                active.status.id, active.status.name
            ));
        }
        if self.listing_busy.load(Ordering::Acquire) {
            return Err("SD file listing is already active".into());
        }
        // Keep a bounded history.
        if jobs.len() >= 32
            && let Some(oldest) = jobs.keys().min().copied()
        {
            jobs.remove(&oldest);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let now = now_ms();
        let cancel = Arc::new(AtomicBool::new(false));
        jobs.insert(
            id,
            JobEntry {
                status: JobStatus {
                    id,
                    board: board.sender_id().into(),
                    dir: dir.into(),
                    name: name.into(),
                    phase: Phase::Queued,
                    bytes_done: 0,
                    total_bytes: 0,
                    resumed_from: 0,
                    bytes_per_second: 0,
                    message: "queued".into(),
                    started_at_ms: now,
                    updated_at_ms: now,
                    crc_errors: 0,
                },
                cancel: cancel.clone(),
            },
        );
        Ok((id, cancel))
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut JobStatus)) {
        if let Some(job) = self.jobs.lock().expect("sd download jobs").get_mut(&id) {
            f(&mut job.status);
            job.status.updated_at_ms = now_ms();
        }
    }

    fn get(&self, id: u64) -> Option<JobStatus> {
        self.jobs
            .lock()
            .expect("sd download jobs")
            .get(&id)
            .map(|job| job.status.clone())
    }

    fn list(&self) -> Vec<JobStatus> {
        let mut out = self
            .jobs
            .lock()
            .expect("sd download jobs")
            .values()
            .map(|job| job.status.clone())
            .collect::<Vec<_>>();
        out.sort_by_key(|job| std::cmp::Reverse(job.id));
        out
    }

    fn cancel(&self, id: u64) -> Result<JobStatus, String> {
        let mut jobs = self.jobs.lock().expect("sd download jobs");
        let job = jobs.get_mut(&id).ok_or("SD download not found")?;
        if !job.status.phase.is_active() {
            return Err("SD download is no longer active".into());
        }
        job.cancel.store(true, Ordering::Release);
        job.status.phase = Phase::Cancelling;
        job.status.message = "cancelling".into();
        job.status.updated_at_ms = now_ms();
        Ok(job.status.clone())
    }

    fn active(&self) -> bool {
        self.listing_busy.load(Ordering::Acquire)
            || self
                .jobs
                .lock()
                .expect("sd download jobs")
                .values()
                .any(|job| job.status.phase.is_active())
    }

    fn next_source_port(&self) -> u16 {
        let span = u32::from(SOURCE_PORT_LAST - SOURCE_PORT_FIRST) + 1;
        let n = u32::from(self.next_port.fetch_add(1, Ordering::Relaxed)) % span;
        SOURCE_PORT_FIRST + n as u16
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ----------------------------------------------------------- board stream

pub(crate) struct OwnedEvent {
    kind: P2pStreamEventKind,
    stream_id: P2pStreamId,
    peer: String,
    payload: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum StreamError {
    Gate(String),
    Cancelled,
    Other(String),
}

impl From<String> for StreamError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

pub(crate) struct BoardStream {
    router: Arc<Router>,
    board: &'static str,
    port: u16,
    stream: P2pStreamId,
    rx: mpsc::UnboundedReceiver<OwnedEvent>,
    open: bool,
    /// The last transfer id used on this stream.
    xfer: u8,
    /// CANCELs sent on this stream whose answer has not come back yet.
    unanswered_cancels: u32,
}

#[cfg(not(test))]
mod timing {
    use std::time::Duration;
    /// An OPEN or HASH whose answer did not come is sent again after this.
    pub const OPEN_RETRY: Duration = Duration::from_secs(3);
    pub const HASH_RETRY: Duration = Duration::from_secs(10);
    /// A board answering BUSY to a HASH is asked again this often (no CANCEL:
    /// it is usually still hashing the file, and a CANCEL would restart that).
    pub const HASH_BUSY_POLL: Duration = Duration::from_secs(1);
    /// BUSY for this long: CANCEL whatever the board still holds, then ask again.
    pub const HASH_BUSY_CANCEL: Duration = Duration::from_secs(60);
    /// No new DATA for this long while not paused: OPEN again from the
    /// committed offset (the board may have dropped the transfer).
    pub const STALL: Duration = Duration::from_secs(8);
    /// A pause holds the open transfer (rate 0, ACK every 5 s) this long; a
    /// longer one closes the stream and resumes later by a new OPEN.
    pub const PAUSE_HOLD: Duration = Duration::from_secs(15);
}
#[cfg(test)]
mod timing {
    use std::time::Duration;
    pub const OPEN_RETRY: Duration = Duration::from_millis(1500);
    pub const HASH_RETRY: Duration = Duration::from_secs(2);
    pub const HASH_BUSY_POLL: Duration = Duration::from_millis(200);
    pub const HASH_BUSY_CANCEL: Duration = Duration::from_secs(30);
    pub const STALL: Duration = Duration::from_secs(4);
    pub const PAUSE_HOLD: Duration = Duration::from_secs(3);
}
use timing::PAUSE_HOLD;

#[path = "sd_download/leadup.rs"]
pub(crate) mod leadup;

#[path = "sd_download/fc.rs"]
pub(crate) mod fc;

#[path = "sd_download/relay.rs"]
pub(crate) mod relay;

#[path = "sd_download/sdx.rs"]
pub(crate) mod sdx;

#[path = "sd_download/xfer.rs"]
pub(crate) mod xfer;

#[cfg(test)]
#[path = "sd_download/test_data.rs"]
pub(crate) mod test_data;

#[cfg(test)]
mod tests;
