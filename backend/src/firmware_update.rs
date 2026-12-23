mod gate;
mod interlock;
mod package;
pub(crate) mod picofi;
mod plan;

pub(crate) use gate::{OtaGate, for_state as gate_for_state, ota_refusal};
pub(crate) use interlock::{
    JobInterlock, OtaInterlock, command_refusal, controller_board, sequence_start_refusal,
};
pub(crate) use package::Source;
pub use plan::{KindAvailability, Receiver, SlotStatus, UpdateKind};
pub(crate) use plan::{RISK_HEADER, RISK_VALUE};

use crate::types::Board;
use plan::{Plan, Wire};
use sedsnet::router::{P2pStreamEventKind, P2pStreamId, Router};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

pub const OTA_STREAM_PORT: u16 = 4510;
// All board receivers accept 112 bytes; also a multiple of H5's 16-byte
// programming unit. 120-byte chunks fail the receiver bound/alignment checks.
pub const OTA_MAX_CHUNK: usize = 112;
pub const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;

const LAUNCHCORE_DELTA_MAGIC: u32 = 0x4C43_4450;
const LAUNCHCORE_IMAGE_MAGIC: u32 = 0x4C43_494D;
const LAUNCHCORE_DELTA_VERSION: u16 = 1;
const LAUNCHCORE_DELTA_HEADER_SIZE: usize = 100;

const OTA_OP_BEGIN_DELTA: u8 = 0x01;
const OTA_OP_CHUNK: u8 = 0x02;
const OTA_OP_FINISH: u8 = 0x03;
const OTA_OP_ABORT: u8 = 0x04;
const OTA_OP_STATUS: u8 = 0x05;
/// Slot receivers (32-byte answers) take chunks in multiples of this.
const SLOTS_CHUNK_ALIGN: usize = 32;
const OTA_RESPONSE_FLAG: u8 = 0x80;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SOURCE_PORT_FIRST: u16 = 49_152;
const SOURCE_PORT_LAST: u16 = 65_535;

static MANAGER: LazyLock<FirmwareUpdateManager> = LazyLock::new(FirmwareUpdateManager::new);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareUpdatePhase {
    Queued,
    Connecting,
    Beginning,
    Transferring,
    Finishing,
    PreparedRebootUnverified,
    /// Pico-Fi only: the Pico holds the verified update and keeps running the
    /// old firmware until an explicit Install.
    Staged,
    /// Nothing was written: the station or the plan refused, with the reason.
    Refused,
    Cancelling,
    Cancelled,
    Failed,
}

impl FirmwareUpdatePhase {
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::Connecting
                | Self::Beginning
                | Self::Transferring
                | Self::Finishing
                | Self::Cancelling
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FirmwareUpdateStatus {
    pub id: u64,
    pub board: String,
    pub board_label: String,
    pub filename: String,
    pub artifact_kind: &'static str,
    /// What the operator asked for (`auto`, `firmware`, `bootloader`, `full`).
    pub update_kind: UpdateKind,
    /// What is being sent, once the board's receiver has answered.
    pub selected_kind: Option<UpdateKind>,
    /// `delta` (13-byte receiver) or `slots` (32-byte receiver), once known.
    pub protocol: Option<&'static str>,
    pub app_version: Option<String>,
    pub bootloader_version: Option<u32>,
    /// Why a bootloader was left out, accepted risks and the like.
    pub notes: Vec<String>,
    /// The board's STATUS answer for this job, when one was asked for.
    pub receiver: Option<Receiver>,
    /// Pico-Fi jobs: the Pico's last answer (left out for board jobs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picofi: Option<picofi::PicoFiStatus>,
    pub phase: FirmwareUpdatePhase,
    pub bytes_sent: usize,
    pub total_bytes: usize,
    pub progress_percent: f32,
    pub board_max_bytes: Option<u32>,
    pub message: String,
    pub started_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone)]
struct JobEntry {
    status: FirmwareUpdateStatus,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct TransferLifecycle {
    in_flight: AtomicUsize,
    poisoned: AtomicBool,
}
struct TransferLease {
    lifecycle: Arc<TransferLifecycle>,
    completed: bool,
}
impl TransferLease {
    fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for TransferLease {
    fn drop(&mut self) {
        if !self.completed {
            self.lifecycle.poisoned.store(true, Ordering::Release);
        }
        self.lifecycle.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}
struct FirmwareUpdateManager {
    shutdown_closed: AtomicBool,
    probing: AtomicBool,
    lifecycle: Arc<TransferLifecycle>,
    jobs: Mutex<HashMap<u64, JobEntry>>,
    next_id: AtomicU64,
    next_source_port: AtomicU16,
}

#[derive(Debug, Clone)]
struct OwnedStreamEvent {
    kind: P2pStreamEventKind,
    stream_id: P2pStreamId,
    peer_hostname: String,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
struct OtaResponse {
    opcode: u8,
    status: u32,
    expected_offset: u32,
    /// Delta receivers: the largest patch; slot receivers: the largest chunk.
    max_patch_size: u32,
    slots: Option<SlotStatus>,
}

impl FirmwareUpdateManager {
    fn new() -> Self {
        Self {
            shutdown_closed: AtomicBool::new(false),
            probing: AtomicBool::new(false),
            lifecycle: Arc::new(TransferLifecycle::default()),
            jobs: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            next_source_port: AtomicU16::new(SOURCE_PORT_FIRST),
        }
    }

    fn seal_shutdown_and_is_quiescent(&self) -> bool {
        let _jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        self.shutdown_closed.store(true, Ordering::Release);
        self.lifecycle.in_flight.load(Ordering::Acquire) == 0
            && !self.lifecycle.poisoned.load(Ordering::Acquire)
    }
    fn next_source_port(&self) -> u16 {
        self.next_source_port
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |port| {
                Some(if port == SOURCE_PORT_LAST {
                    SOURCE_PORT_FIRST
                } else {
                    port + 1
                })
            })
            .unwrap_or(SOURCE_PORT_FIRST)
    }

    fn create_job(
        &self,
        board: Board,
        filename: String,
        total_bytes: usize,
    ) -> Result<(u64, Arc<AtomicBool>, TransferLease), String> {
        self.create_named_job(board.sender_id(), board.as_str(), filename, total_bytes)
    }

    /// A job for any target: a board, or the Pico-Fi bridge (`picofi.rs`).
    fn create_named_job(
        &self,
        target: &str,
        label: &str,
        filename: String,
        total_bytes: usize,
    ) -> Result<(u64, Arc<AtomicBool>, TransferLease), String> {
        let mut jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        if self.shutdown_closed.load(Ordering::Acquire) {
            return Err("ground station is shutting down".into());
        }

        if let Some(active) = jobs.values().find(|job| job.status.phase.is_active()) {
            return Err(format!(
                "firmware update {} for {} is already active",
                active.status.id, active.status.board
            ));
        }
        if self.probing.load(Ordering::Acquire) {
            return Err("a board receiver probe is already active".into());
        }
        self.lifecycle
            .in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_add(1)
            })
            .map_err(|_| "firmware producer ownership exhausted")?;
        let lease = TransferLease {
            lifecycle: self.lifecycle.clone(),
            completed: false,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_ms();
        let cancel = Arc::new(AtomicBool::new(false));
        jobs.insert(
            id,
            JobEntry {
                status: FirmwareUpdateStatus {
                    id,
                    board: target.to_string(),
                    board_label: label.to_string(),
                    filename,
                    artifact_kind: "launchcore_delta",
                    update_kind: UpdateKind::Auto,
                    selected_kind: None,
                    protocol: None,
                    app_version: None,
                    bootloader_version: None,
                    notes: Vec::new(),
                    receiver: None,
                    picofi: None,
                    phase: FirmwareUpdatePhase::Queued,
                    bytes_sent: 0,
                    total_bytes,
                    progress_percent: 0.0,
                    board_max_bytes: None,
                    message: "queued".to_string(),
                    started_at_ms: now_ms,
                    updated_at_ms: now_ms,
                },
                cancel: cancel.clone(),
            },
        );
        Ok((id, cancel, lease))
    }

    fn update(
        &self,
        id: u64,
        phase: FirmwareUpdatePhase,
        bytes_sent: usize,
        board_max_bytes: Option<u32>,
        message: impl Into<String>,
    ) {
        let mut jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        let Some(job) = jobs.get_mut(&id) else {
            return;
        };
        job.status.phase = phase;
        job.status.bytes_sent = bytes_sent.min(job.status.total_bytes);
        job.status.progress_percent = if job.status.total_bytes == 0 {
            0.0
        } else {
            job.status.bytes_sent as f32 * 100.0 / job.status.total_bytes as f32
        };
        if board_max_bytes.is_some() {
            job.status.board_max_bytes = board_max_bytes;
        }
        job.status.message = message.into();
        job.status.updated_at_ms = now_ms();
    }

    /// Admits a receiver probe: like a job, it excludes every other OTA stream.
    fn begin_probe(&self) -> Result<TransferLease, String> {
        let jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        if self.shutdown_closed.load(Ordering::Acquire) {
            return Err("ground station is shutting down".into());
        }
        if let Some(active) = jobs.values().find(|job| job.status.phase.is_active()) {
            return Err(format!(
                "firmware update {} for {} is already active",
                active.status.id, active.status.board
            ));
        }
        if self.probing.swap(true, Ordering::AcqRel) {
            return Err("a board receiver probe is already active".into());
        }
        self.lifecycle.in_flight.fetch_add(1, Ordering::AcqRel);
        Ok(TransferLease {
            lifecycle: self.lifecycle.clone(),
            completed: false,
        })
    }

    fn end_probe(&self) {
        self.probing.store(false, Ordering::Release);
    }

    fn amend(&self, id: u64, change: impl FnOnce(&mut FirmwareUpdateStatus)) {
        let mut jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        if let Some(job) = jobs.get_mut(&id) {
            change(&mut job.status);
            job.status.updated_at_ms = now_ms();
        }
    }

    fn get(&self, id: u64) -> Option<FirmwareUpdateStatus> {
        self.jobs
            .lock()
            .expect("firmware update jobs poisoned")
            .get(&id)
            .map(|entry| entry.status.clone())
    }

    fn list(&self) -> Vec<FirmwareUpdateStatus> {
        let mut statuses = self
            .jobs
            .lock()
            .expect("firmware update jobs poisoned")
            .values()
            .map(|entry| entry.status.clone())
            .collect::<Vec<_>>();
        statuses.sort_by_key(|status| std::cmp::Reverse(status.id));
        statuses
    }

    fn cancel(&self, id: u64) -> Result<FirmwareUpdateStatus, String> {
        let mut jobs = self.jobs.lock().expect("firmware update jobs poisoned");
        let Some(job) = jobs.get_mut(&id) else {
            return Err("firmware update not found".to_string());
        };
        if !job.status.phase.is_active() {
            return Err("firmware update is no longer active".to_string());
        }
        job.cancel.store(true, Ordering::Relaxed);
        job.status.phase = FirmwareUpdatePhase::Cancelling;
        job.status.message = "cancellation requested".to_string();
        job.status.updated_at_ms = now_ms();
        Ok(job.status.clone())
    }
}

/// What the operator asked for with an upload.
pub struct UpdateRequest {
    pub board: Board,
    pub filename: String,
    pub firmware: Vec<u8>,
    pub kind: UpdateKind,
    /// The operator accepted that a single-bootloader board can be bricked by
    /// a power loss during its bootloader update (`RISK_HEADER`).
    pub accept_single_copy_risk: bool,
}

/// Refusals that need no board: the file and the request alone.
pub(crate) fn file_refusal(board: Board, source: &Source, kind: UpdateKind) -> Option<String> {
    if let Source::Package(p) = source
        && !plan::package_is_for(board, &p.board)
    {
        return Some(format!(
            "the package is for {}, not {}",
            p.board,
            board.as_str()
        ));
    }
    let (firmware, bootloader) = source.offers();
    match kind {
        UpdateKind::Bootloader if !bootloader => Some("this file carries no bootloader".into()),
        UpdateKind::Full if !(firmware && bootloader) => {
            Some("a full update needs a file with both a bootloader and firmware".into())
        }
        UpdateKind::Firmware if !firmware => Some("this file carries only a bootloader".into()),
        _ => plan::unnamed_bootloader_refusal(source, kind),
    }
}

pub(crate) fn start_update(
    router: Arc<Router>,
    request: UpdateRequest,
    gate: OtaGate,
    interlock: JobInterlock,
) -> Result<FirmwareUpdateStatus, String> {
    let UpdateRequest {
        board,
        filename,
        firmware,
        kind,
        accept_single_copy_risk,
    } = request;
    let filename = validate_firmware_filename(&filename)?;
    if board == Board::GroundStation {
        return Err("the ground station cannot be an OTA target".to_string());
    }
    if !supports_live_ota(board) {
        return Err(format!(
            "{} does not expose a live SEDSnet OTA receiver in its current firmware",
            board.as_str()
        ));
    }
    if firmware.is_empty() {
        return Err("firmware upload is empty".to_string());
    }
    if firmware.len() > MAX_UPLOAD_BYTES {
        return Err(format!(
            "firmware upload exceeds the {} byte server limit",
            MAX_UPLOAD_BYTES
        ));
    }
    if firmware.len() > u32::MAX as usize {
        return Err("firmware upload is too large for the OTA protocol".to_string());
    }
    let upload_bytes = firmware.len();
    let source = Source::parse(firmware)?;
    if let Some(reason) = file_refusal(board, &source, kind) {
        return Err(reason);
    }
    if let Some(reason) = gate() {
        return Err(format!("firmware update refused: {reason}"));
    }
    if router.resolve_hostname(board.sender_id()).is_none() {
        return Err(format!(
            "{} ({}) is not present in the SEDSnet address book",
            board.as_str(),
            board.sender_id()
        ));
    }

    let (id, cancel, lease) = MANAGER.create_job(board, filename, upload_bytes)?;
    MANAGER.amend(id, |status| {
        status.update_kind = kind;
        status.artifact_kind = source.summary().artifact;
    });
    let status = MANAGER.get(id).expect("new firmware update must exist");
    let job = Job {
        id,
        board,
        kind,
        accept_single_copy_risk,
        cancel,
        gate,
        interlock,
    };
    tokio::spawn(run_owned_transfer(lease, run_update(job, router, source)));

    Ok(status)
}

async fn run_owned_transfer<T>(
    mut lease: TransferLease,
    work: impl std::future::Future<Output = T>,
) -> T {
    let result = work.await;
    lease.complete();
    result
}

pub fn update_status(id: u64) -> Option<FirmwareUpdateStatus> {
    MANAGER.get(id)
}

pub fn update_history() -> Vec<FirmwareUpdateStatus> {
    MANAGER.list()
}

pub fn cancel_update(id: u64) -> Result<FirmwareUpdateStatus, String> {
    MANAGER.cancel(id)
}

static RECEIVERS: LazyLock<Mutex<HashMap<Board, (Receiver, u64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn remember_receiver(board: Board, receiver: &Receiver) {
    RECEIVERS
        .lock()
        .expect("receiver cache poisoned")
        .insert(board, (receiver.clone(), now_ms()));
}

/// The board's last STATUS answer and when it came (ms since the epoch).
pub fn last_receiver(board: Board) -> Option<(Receiver, u64)> {
    RECEIVERS
        .lock()
        .expect("receiver cache poisoned")
        .get(&board)
        .cloned()
}

/// Availability of each update kind for `board`, from its last STATUS answer
/// and, with a file, from what the file holds.
pub(crate) fn update_kinds(board: Board, source: Option<&Source>) -> Vec<KindAvailability> {
    let receiver = last_receiver(board).map(|(receiver, _)| receiver);
    plan::kinds(board, receiver.as_ref(), source)
}

/// Asks a board's OTA receiver what it takes (STATUS only; nothing is written).
pub(crate) async fn probe_receiver(
    router: Arc<Router>,
    board: Board,
    gate: OtaGate,
) -> Result<(Receiver, u64), String> {
    if board == Board::GroundStation || !supports_live_ota(board) {
        return Err(format!(
            "{} does not expose a live SEDSnet OTA receiver",
            board.as_str()
        ));
    }
    if router.resolve_hostname(board.sender_id()).is_none() {
        return Err(format!(
            "{} ({}) is not present in the SEDSnet address book",
            board.as_str(),
            board.sender_id()
        ));
    }
    if let Some(reason) = gate::refusal(&gate).await {
        return Err(format!("probe refused: {reason}"));
    }
    let lease = MANAGER.begin_probe()?;
    let probing = ProbeGuard;
    let task = tokio::spawn(run_owned_transfer(lease, async move {
        // Cleared on every exit, a panic included.
        let _probing = probing;
        probe_inner(&router, board).await
    }));
    let receiver = task
        .await
        .map_err(|_| "probe failed: the receiver probe stopped unexpectedly".to_string())?
        .map_err(|error| format!("probe failed: {error}"))?;
    remember_receiver(board, &receiver);
    Ok((receiver, now_ms()))
}

/// Ends a probe's exclusion when dropped.
struct ProbeGuard;
impl Drop for ProbeGuard {
    fn drop(&mut self) {
        MANAGER.end_probe();
    }
}

async fn probe_inner(router: &Arc<Router>, board: Board) -> Result<Receiver, String> {
    let mut link = OtaLink::open(router, board).await?;
    let result = link.status().await;
    link.close(result.is_ok());
    result
}

struct Job {
    id: u64,
    board: Board,
    kind: UpdateKind,
    accept_single_copy_risk: bool,
    cancel: Arc<AtomicBool>,
    gate: OtaGate,
    /// The reverse interlock: set from just before BEGIN until the job ends.
    interlock: JobInterlock,
}

enum Stop {
    /// Nothing was written to the board.
    Refused(String),
    Failed(String),
}
impl From<String> for Stop {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

async fn run_update(job: Job, router: Arc<Router>, source: Source) {
    if let Err(stop) = run_update_inner(&job, &router, &source).await {
        let sent = MANAGER.get(job.id).map_or(0, |status| status.bytes_sent);
        let (phase, message) = match stop {
            _ if job.cancel.load(Ordering::Relaxed) => (
                FirmwareUpdatePhase::Cancelled,
                job.interlock.stopped().map_or_else(
                    || "firmware update cancelled".to_string(),
                    |reason| format!("firmware update cancelled: {reason}"),
                ),
            ),
            Stop::Refused(message) => (FirmwareUpdatePhase::Refused, message),
            Stop::Failed(message) => (FirmwareUpdatePhase::Failed, message),
        };
        MANAGER.update(job.id, phase, sent, None, message);
    }
}

/// One OTA stream to a board's receiver on port 4510.
struct OtaLink<'a> {
    router: &'a Router,
    board: Board,
    source_port: u16,
    events: mpsc::UnboundedReceiver<OwnedStreamEvent>,
    stream: Option<P2pStreamId>,
}

impl<'a> OtaLink<'a> {
    async fn open(router: &'a Router, board: Board) -> Result<OtaLink<'a>, String> {
        let source_port = MANAGER.next_source_port();
        let (event_tx, events) = mpsc::unbounded_channel::<OwnedStreamEvent>();
        router
            .bind_p2p_stream_port(source_port, move |event| {
                event_tx
                    .send(OwnedStreamEvent {
                        kind: event.kind,
                        stream_id: event.stream_id,
                        peer_hostname: event.peer_hostname.to_string(),
                        payload: event.payload.to_vec(),
                    })
                    .map_err(|_| sedsnet::TelemetryError::HandlerError("OTA event receiver closed"))
            })
            .map_err(|err| format!("failed to bind OTA response stream: {err}"))?;
        let mut link = OtaLink {
            router,
            board,
            source_port,
            events,
            stream: None,
        };
        if let Err(error) = link.connect().await {
            link.close(false);
            return Err(error);
        }
        Ok(link)
    }

    async fn connect(&mut self) -> Result<(), String> {
        let host = self.board.sender_id();
        let stream_id = self
            .router
            .open_p2p_stream_to_hostname(host, OTA_STREAM_PORT, self.source_port)
            .map_err(|err| format!("failed to open OTA stream to {host}: {err}"))?;
        self.stream = Some(stream_id);
        wait_for_connected(&mut self.events, stream_id, host)
            .await
            .map_err(|error| {
                if self.board == Board::FlightComputer {
                    format!("{error}. FC must first receive the OTA-capable combined factory image over ST-Link; older firmware has no OTA receiver.")
                } else {
                    error
                }
            })
    }

    fn stream(&self) -> P2pStreamId {
        self.stream.expect("connected OTA link")
    }

    async fn request(&mut self, payload: &[u8]) -> Result<OtaResponse, String> {
        let host = self.board.sender_id();
        let stream_id = self.stream();
        send_ota(self.router, stream_id, host, payload)?;
        wait_for_response(&mut self.events, stream_id, host, payload[0]).await
    }

    async fn status(&mut self) -> Result<Receiver, String> {
        let response = self.request(&[OTA_OP_STATUS]).await?;
        ensure_ota_ok(response)?;
        Ok(match response.slots {
            Some(slots) => Receiver::Slots(slots),
            None => Receiver::Delta {
                max_patch_size: response.max_patch_size,
            },
        })
    }

    fn abort(&self) {
        if let Some(stream_id) = self.stream {
            let _ = self.router.send_p2p_stream(stream_id, &[OTA_OP_ABORT]);
        }
    }

    fn close(mut self, clean: bool) {
        if let Some(stream_id) = self.stream.take() {
            if clean {
                let _ = self.router.close_p2p_stream(stream_id);
            } else {
                let _ = self.router.reset_p2p_stream(stream_id);
            }
        }
        self.router.clear_p2p_stream_port(self.source_port);
    }
}

async fn run_update_inner(job: &Job, router: &Arc<Router>, source: &Source) -> Result<(), Stop> {
    let id = job.id;
    let host = job.board.sender_id();
    gate::check(&job.gate).await.map_err(Stop::Refused)?;
    MANAGER.update(
        id,
        FirmwareUpdatePhase::Connecting,
        0,
        None,
        format!("connecting to {host} on stream port {OTA_STREAM_PORT}"),
    );
    let mut link = OtaLink::open(router, job.board).await?;
    let mut began = false;
    // Set just before BEGIN; held until ABORT and the close are done, and
    // cleared on every exit (a panic or a dropped task included).
    let mut engaged = None;
    let result = transfer(job, &mut link, source, &mut began, &mut engaged).await;
    if result.is_err() && began {
        link.abort();
    }
    link.close(result.is_ok());
    drop(engaged);
    result
}

/// Sets the reverse interlock for the job's board (off the async workers: it
/// waits briefly for the GSE dispatch gate).
async fn engage(job: &Job) -> Result<interlock::Engaged, String> {
    let interlock = job.interlock.clone();
    let (id, board) = (job.id, job.board);
    tokio::task::spawn_blocking(move || interlock.engage(id, board))
        .await
        .unwrap_or_else(|_| Err("the OTA interlock could not be set".into()))
}

/// Once BEGIN may have gone out: a safe direction to the board or an ABORT
/// cancels the job (its cancel flag), so it sends ABORT and never FINISH.
fn cancel_on_stop(job: &Job) {
    if job.interlock.stop_reason(job.board).is_some() {
        job.cancel.store(true, Ordering::Relaxed);
    }
}

async fn transfer(
    job: &Job,
    link: &mut OtaLink<'_>,
    source: &Source,
    began: &mut bool,
    engaged: &mut Option<interlock::Engaged>,
) -> Result<(), Stop> {
    let id = job.id;
    check_cancel(&job.cancel)?;
    // A delta for a firmware update keeps the original delta exchange: no
    // STATUS first. Everything else asks the receiver what it takes.
    let delta_only = matches!(source, Source::Delta(_))
        && matches!(job.kind, UpdateKind::Auto | UpdateKind::Firmware);
    let receiver = if delta_only {
        Receiver::Delta { max_patch_size: 0 }
    } else {
        MANAGER.update(
            id,
            FirmwareUpdatePhase::Connecting,
            0,
            None,
            "asking the board what its OTA receiver takes",
        );
        let receiver = link.status().await?;
        remember_receiver(job.board, &receiver);
        MANAGER.amend(id, |status| status.receiver = Some(receiver.clone()));
        receiver
    };
    let plan = plan::plan(
        job.board,
        source,
        job.kind,
        &receiver,
        job.accept_single_copy_risk,
    )
    .map_err(Stop::Refused)?;
    MANAGER.amend(id, |status| {
        status.total_bytes = plan.bytes.len();
        status.artifact_kind = plan.artifact_kind;
        status.selected_kind = Some(plan.kind);
        status.protocol = Some(match plan.wire {
            Wire::Delta => "delta",
            Wire::Slots { .. } => "slots",
        });
        status.app_version = plan.app_version.clone();
        status.bootloader_version = plan.bootloader_version;
        status.notes = plan.notes.clone();
    });
    check_cancel(&job.cancel)?;
    // The interlock is set before the last gate check: a sequence admitted
    // before it is seen by the check, and one after it is refused.
    *engaged = Some(engage(job).await.map_err(Stop::Refused)?);
    if let Some(reason) = job.interlock.stop_reason(job.board) {
        return Err(Stop::Refused(format!(
            "stopped before the board committed anything: {reason}"
        )));
    }
    gate::check(&job.gate).await.map_err(Stop::Refused)?;
    send_plan(job, link, &plan, &receiver, began).await?;
    let firmware_len = plan.bytes.len();
    // FINISH OK certifies preparation only. No transaction-correlated
    // boot/image identity is observed here; Launch can suppress the reset.
    let mut message = "Patch prepared; reset requested, but reboot and running image are not verified. Launch may prevent reset. Verify the board before another explicit update.".to_string();
    // A safe direction or ABORT never waits for the update, so one can go out
    // while FINISH is already on its way; the reset then drops its effect.
    if let Some(reason) = job.interlock.stop_reason(job.board) {
        message = format!(
            "{message} Warning: {reason} while FINISH was committing; the board resets and its outputs go to their reset state. Check it and send the safe commands again."
        );
        MANAGER.amend(id, |status| {
            status.notes.push(format!("{reason} during FINISH"))
        });
    }
    MANAGER.update(
        id,
        FirmwareUpdatePhase::PreparedRebootUnverified,
        firmware_len,
        None,
        message,
    );
    Ok(())
}

async fn send_plan(
    job: &Job,
    link: &mut OtaLink<'_>,
    plan: &Plan,
    receiver: &Receiver,
    began: &mut bool,
) -> Result<(), String> {
    let id = job.id;
    let host = job.board.sender_id();
    let firmware = &plan.bytes;
    let what = match plan.kind {
        UpdateKind::Bootloader => "bootloader",
        UpdateKind::Full => "bootloader and firmware",
        _ => "firmware",
    };
    MANAGER.update(
        id,
        FirmwareUpdatePhase::Beginning,
        0,
        None,
        match plan.wire {
            Wire::Delta => "starting delta update".to_string(),
            Wire::Slots { .. } => format!("starting {what} update"),
        },
    );
    let mut begin = vec![OTA_OP_BEGIN_DELTA];
    begin.extend_from_slice(&(firmware.len() as u32).to_le_bytes());
    if let Wire::Slots { begin_kind } = plan.wire {
        begin.push(begin_kind);
    }
    // From the moment BEGIN is sent the board may have begun, even if its
    // answer is lost (a timeout or a dropped stream): any failure from here on
    // sends ABORT.
    *began = true;
    let begin_response = link.request(&begin).await?;
    ensure_ota_ok(begin_response)?;
    if begin_response.expected_offset != 0 {
        return Err(format!(
            "{host} began the update at offset {}; expected 0",
            begin_response.expected_offset
        ));
    }
    let (chunk_len, board_max) = match plan.wire {
        Wire::Delta => {
            if firmware.len() > begin_response.max_patch_size as usize {
                return Err(format!(
                    "firmware is {} bytes but {host} accepts at most {} bytes",
                    firmware.len(),
                    begin_response.max_patch_size
                ));
            }
            (OTA_MAX_CHUNK, Some(begin_response.max_patch_size))
        }
        Wire::Slots { .. } => {
            let max_chunk = match receiver {
                Receiver::Slots(slots) => slots.max_chunk.min(begin_response.max_patch_size),
                Receiver::Delta { .. } => begin_response.max_patch_size,
            } as usize;
            let len = max_chunk.min(OTA_MAX_CHUNK) / SLOTS_CHUNK_ALIGN * SLOTS_CHUNK_ALIGN;
            if len == 0 {
                return Err(format!(
                    "{host} reports a chunk limit of {max_chunk} bytes; at least {SLOTS_CHUNK_ALIGN} are needed"
                ));
            }
            (len, None)
        }
    };
    MANAGER.update(
        id,
        FirmwareUpdatePhase::Transferring,
        0,
        board_max,
        format!("transferring {what}"),
    );

    let mut offset = 0_usize;
    while offset < firmware.len() {
        cancel_on_stop(job);
        if job.cancel.load(Ordering::Relaxed) {
            MANAGER.update(
                id,
                FirmwareUpdatePhase::Cancelling,
                offset,
                None,
                "aborting update on board",
            );
            return Err("firmware update cancelled".to_string());
        }
        // Before every chunk: a sequence, launch or phase change stops the
        // transfer before one more flash write (a held GSE lock refuses too).
        gate::check(&job.gate).await?;
        let end = (offset + chunk_len).min(firmware.len());
        let mut chunk = Vec::with_capacity(5 + end - offset);
        chunk.push(OTA_OP_CHUNK);
        chunk.extend_from_slice(&(offset as u32).to_le_bytes());
        chunk.extend_from_slice(&firmware[offset..end]);
        let response = link.request(&chunk).await?;
        ensure_ota_ok(response)?;
        if response.expected_offset != end as u32 {
            return Err(format!(
                "{host} acknowledged offset {}, expected {end}",
                response.expected_offset
            ));
        }
        offset = end;
        MANAGER.update(
            id,
            FirmwareUpdatePhase::Transferring,
            offset,
            board_max.map(|_| response.max_patch_size),
            format!("transferred {offset}/{} bytes", firmware.len()),
        );
    }

    cancel_on_stop(job);
    check_cancel(&job.cancel)?;
    gate::check(&job.gate).await?;
    // Checked again after the gate (which may wait briefly for the GSE lock).
    cancel_on_stop(job);
    check_cancel(&job.cancel)?;
    MANAGER.update(
        id,
        FirmwareUpdatePhase::Finishing,
        firmware.len(),
        None,
        "validating and committing firmware",
    );
    let finish = link.request(&[OTA_OP_FINISH]).await?;
    ensure_ota_ok(finish)?;
    *began = false;
    Ok(())
}

fn send_ota(
    router: &Router,
    stream_id: P2pStreamId,
    board: &str,
    payload: &[u8],
) -> Result<(), String> {
    router
        .send_p2p_stream(stream_id, payload)
        .map_err(|err| format!("failed to send OTA message to {board}: {err}"))
}

async fn wait_for_connected(
    event_rx: &mut mpsc::UnboundedReceiver<OwnedStreamEvent>,
    stream_id: P2pStreamId,
    board: &str,
) -> Result<(), String> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            let event = event_rx.recv().await?;
            if event.stream_id == stream_id && event.peer_hostname == board {
                match event.kind {
                    P2pStreamEventKind::Connected => return Some(Ok(())),
                    P2pStreamEventKind::Closed | P2pStreamEventKind::Reset => {
                        return Some(Err("OTA stream closed while connecting".to_string()));
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .map_err(|_| format!("timed out connecting to OTA service on {board}"))?
    .ok_or_else(|| "OTA event channel closed while connecting".to_string())?
}

async fn wait_for_response(
    event_rx: &mut mpsc::UnboundedReceiver<OwnedStreamEvent>,
    stream_id: P2pStreamId,
    board: &str,
    opcode: u8,
) -> Result<OtaResponse, String> {
    tokio::time::timeout(RESPONSE_TIMEOUT, async {
        loop {
            let event = event_rx
                .recv()
                .await
                .ok_or_else(|| "OTA event channel closed".to_string())?;
            if event.stream_id != stream_id || event.peer_hostname != board {
                continue;
            }
            match event.kind {
                P2pStreamEventKind::Data => {
                    let response = parse_response(&event.payload)?;
                    if response.opcode == opcode | OTA_RESPONSE_FLAG {
                        return Ok(response);
                    }
                }
                P2pStreamEventKind::Closed | P2pStreamEventKind::Reset => {
                    return Err(format!("OTA stream to {board} closed unexpectedly"));
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for OTA response from {board}"))?
}

fn parse_response(payload: &[u8]) -> Result<OtaResponse, String> {
    let u32_at = |o: usize| u32::from_le_bytes(payload[o..o + 4].try_into().expect("four bytes"));
    match payload.len() {
        // Delta receivers: u8 op, u32 status, u32 expected offset, u32 max patch size.
        13 => Ok(OtaResponse {
            opcode: payload[0],
            status: u32_at(1),
            expected_offset: u32_at(5),
            max_patch_size: u32_at(9),
            slots: None,
        }),
        // Slot receivers (H7-Prototype docs/protocol.md section 4): u8 op,
        // u8 status, u16, u32 expected offset, u32 max chunk, slot and
        // bootloader facts.
        32 => {
            let raw: &[u8; 32] = payload.try_into().expect("32 bytes");
            Ok(OtaResponse {
                opcode: payload[0],
                status: u32::from(payload[1]),
                expected_offset: u32_at(4),
                max_patch_size: u32_at(8),
                slots: Some(SlotStatus::from_raw(raw)),
            })
        }
        n => Err(format!(
            "invalid OTA response length {n}; expected 13 or 32"
        )),
    }
}

fn ensure_ota_ok(response: OtaResponse) -> Result<(), String> {
    if response.status == 0 {
        return Ok(());
    }
    let reason = match response.status {
        1 => "bad message",
        2 => "bad state",
        3 => "bad offset",
        4 => "no space",
        5 => "storage error",
        6 => "bad image",
        7 => "internal error",
        8 => "image linked for the wrong slot",
        _ => "unknown error",
    };
    Err(format!(
        "board rejected OTA opcode 0x{:02x}: {reason} (status {})",
        response.opcode & !OTA_RESPONSE_FLAG,
        response.status
    ))
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("firmware update cancelled".to_string())
    } else {
        Ok(())
    }
}

fn sanitize_filename(filename: &str) -> String {
    let filename = filename.trim();
    let leaf = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let safe = leaf
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        .take(128)
        .collect::<String>();
    if safe.is_empty() {
        "firmware.seds".to_string()
    } else {
        safe
    }
}

/// Sanitizes an upload name and requires the SEDS firmware artifact extension.
pub fn validate_firmware_filename(filename: &str) -> Result<String, String> {
    if filename.trim().is_empty() {
        return Err("firmware filename is required".to_string());
    }
    let filename = sanitize_filename(filename);
    if !filename.to_ascii_lowercase().ends_with(".seds") {
        return Err("firmware filename must use the .seds extension".to_string());
    }
    Ok(filename)
}

/// Returns whether the checked-in firmware for a board implements the live OTA stream service.
pub fn supports_live_ota(board: Board) -> bool {
    // Audited against the sibling 2026 firmware repositories. These applications expose
    // `Core/Src/ota_stream.c` on stream port 4510. FC requires the initial wired
    // migration to its 8-KiB bootloader / 16-KiB delta-staging layout.
    matches!(
        board,
        Board::RFBoard
            | Board::PowerBoard
            | Board::ValveBoard
            | Board::GatewayBoard
            | Board::ActuatorBoard
            | Board::DaqBoard
            | Board::FlightComputer
    )
}

/// Rejects recovery/full-image `.seds` files and malformed deltas before opening a board stream.
fn validate_live_ota_artifact(firmware: &[u8]) -> Result<(), String> {
    if firmware.len() < 4 {
        return Err(".seds artifact is too small to contain a LaunchCore header".to_string());
    }
    let magic = u32::from_le_bytes(firmware[0..4].try_into().expect("four-byte magic"));
    if magic == LAUNCHCORE_IMAGE_MAGIC {
        return Err(
            "this .seds file is a full-image recovery artifact; the current board workflow requires UART bootloader recovery"
                .to_string(),
        );
    }
    if magic != LAUNCHCORE_DELTA_MAGIC {
        return Err(".seds artifact is not a LaunchCore delta".to_string());
    }
    if firmware.len() < LAUNCHCORE_DELTA_HEADER_SIZE {
        return Err("LaunchCore delta header is truncated".to_string());
    }
    let version = u16::from_le_bytes(firmware[4..6].try_into().expect("two-byte version"));
    let header_size =
        u16::from_le_bytes(firmware[6..8].try_into().expect("two-byte header size")) as usize;
    let total_size =
        u32::from_le_bytes(firmware[8..12].try_into().expect("four-byte total size")) as usize;
    let erase_size = u32::from_le_bytes(firmware[12..16].try_into().expect("four-byte erase size"));
    let record_count =
        u32::from_le_bytes(firmware[24..28].try_into().expect("four-byte record count"));
    let records_offset = u32::from_le_bytes(
        firmware[28..32]
            .try_into()
            .expect("four-byte records offset"),
    ) as usize;
    if version != LAUNCHCORE_DELTA_VERSION
        || header_size != LAUNCHCORE_DELTA_HEADER_SIZE
        || records_offset != header_size
        || total_size != firmware.len()
        || erase_size == 0
        || record_count == 0
    {
        return Err(".seds artifact has an invalid LaunchCore delta header".to_string());
    }
    let expected_crc =
        u32::from_le_bytes(firmware[96..100].try_into().expect("four-byte header CRC"));
    if crc32(&firmware[..96]) != expected_crc {
        return Err(".seds artifact has an invalid LaunchCore delta header CRC".to_string());
    }
    Ok(())
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn parse_board_target(raw: &str) -> Option<Board> {
    let normalized = raw.trim().to_ascii_lowercase().replace(['-', '_', ' '], "");
    match normalized.as_str() {
        "fc" | "flightcomputer" => Some(Board::FlightComputer),
        "rf" | "rfboard" => Some(Board::RFBoard),
        "pb" | "powerboard" => Some(Board::PowerBoard),
        "vb" | "valveboard" => Some(Board::ValveBoard),
        "gb" | "gw" | "gateway" | "gatewayboard" => Some(Board::GatewayBoard),
        "ab" | "actuator" | "actuatorboard" | "actuationboard" => Some(Board::ActuatorBoard),
        "daq" | "daqb" | "daqboard" => Some(Board::DaqBoard),
        _ => None,
    }
}

#[cfg(test)]
mod gate_transfer_tests;
#[cfg(test)]
mod interlock_tests;
#[cfg(test)]
mod picofi_fake;
#[cfg(test)]
mod picofi_tests;
#[cfg(test)]
mod plan_tests;
#[cfg(test)]
mod slots_transfer_tests;
#[cfg(test)]
mod test_artifacts;
#[cfg(test)]
mod tests;

/// Never cancels an admitted firmware transfer merely to create a Clean seal.
pub(crate) fn seal_shutdown_and_is_quiescent() -> bool {
    MANAGER.seal_shutdown_and_is_quiescent()
}

#[cfg(test)]
mod shutdown_owner_tests {
    use super::*;
    #[tokio::test]
    async fn actual_async_wrapper_success_panic_and_cancellation_have_distinct_receipts() {
        let manager = FirmwareUpdateManager::new();
        let (_, _, lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        tokio::spawn(run_owned_transfer(lease, async {}))
            .await
            .unwrap();
        assert!(manager.seal_shutdown_and_is_quiescent());
        let manager = FirmwareUpdateManager::new();
        let (_, _, lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        assert!(
            tokio::spawn(run_owned_transfer(lease, async {
                panic!("mock async producer panic")
            }))
            .await
            .is_err()
        );
        assert_eq!(manager.lifecycle.in_flight.load(Ordering::Acquire), 0);
        assert!(!manager.seal_shutdown_and_is_quiescent());
        let manager = FirmwareUpdateManager::new();
        let (_, _, lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        let task = tokio::spawn(run_owned_transfer(lease, std::future::pending::<()>()));
        tokio::task::yield_now().await;
        assert!(!manager.seal_shutdown_and_is_quiescent());
        task.abort();
        assert!(task.await.is_err());
        assert_eq!(manager.lifecycle.in_flight.load(Ordering::Acquire), 0);
        assert!(!manager.seal_shutdown_and_is_quiescent());
    }

    #[test]
    fn held_job_and_late_admission_cannot_claim_quiescence() {
        let manager = FirmwareUpdateManager::new();
        let (_, _, mut lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        assert!(!manager.seal_shutdown_and_is_quiescent());
        assert!(
            manager
                .create_job(Board::DaqBoard, "late.seds".into(), 1)
                .err()
                .unwrap()
                .contains("shutting down")
        );
        lease.completed = true;
        drop(lease);
        assert!(manager.seal_shutdown_and_is_quiescent());
    }
    #[test]
    fn panicked_or_dropped_wrapper_is_poisoned_after_count_returns_zero() {
        let manager = FirmwareUpdateManager::new();
        let (_, _, lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        assert!(
            std::thread::spawn(move || {
                let _lease = lease;
                panic!("mock OTA owner panic");
            })
            .join()
            .is_err()
        );
        assert_eq!(manager.lifecycle.in_flight.load(Ordering::Acquire), 0);
        assert!(!manager.seal_shutdown_and_is_quiescent());
        let manager = FirmwareUpdateManager::new();
        let (_, _, lease) = manager
            .create_job(Board::DaqBoard, "mock.seds".into(), 1)
            .unwrap();
        drop(lease);
        assert!(!manager.seal_shutdown_and_is_quiescent());
    }
}
