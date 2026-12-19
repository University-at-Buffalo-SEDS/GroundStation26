//! Directory listings, FC IGT datasets and download locations.

use super::*;

/// One answer to a LIST request.
enum Entry {
    File {
        name: String,
        size: u64,
        open: bool,
    },
    End,
    /// The board does not serve this directory.
    BadMessage,
}

/// Asks for entry `index` of `dir`; retries lost answers and BUSY.
async fn ask(
    stream: &mut BoardStream,
    dir: u8,
    index: u16,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<Entry, StreamError> {
    let mut attempts = 0_u32;
    loop {
        stream.send(&encode_list(dir, index))?;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let frame = loop {
            match stream.next_frame(deadline, gate, cancel).await {
                Ok(Frame::List(frame))
                    if frame.status != STATUS_OK || (frame.dir == dir && frame.index == index) =>
                {
                    break Ok(frame);
                }
                Ok(_) => {}
                Err(StreamError::Other(e)) if e.starts_with("timed out") => break Err(e),
                Err(e) => return Err(e),
            }
        };
        let frame = match frame {
            Ok(frame) => frame,
            Err(e) => {
                attempts += 1;
                if attempts > MAX_RETRIES {
                    return Err(StreamError::Other(e));
                }
                continue;
            }
        };
        match frame.status {
            STATUS_OK => {
                return Ok(Entry::File {
                    name: frame.name,
                    size: u64::from(frame.size),
                    open: frame.flags & ENTRY_OPEN != 0,
                });
            }
            STATUS_END => return Ok(Entry::End),
            STATUS_BUSY => {
                attempts += 1;
                if attempts > 400 {
                    return Err(StreamError::Other("board stayed busy while listing".into()));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            STATUS_BAD_STATE => {
                return Err(StreamError::Gate(status_text(STATUS_BAD_STATE).into()));
            }
            STATUS_BAD_MESSAGE => return Ok(Entry::BadMessage),
            other => return Err(StreamError::Other(status_text(other).into())),
        }
    }
}

/// One directory's entries whose names `keep` accepts. `Ok(None)`: the board
/// refused the directory as a bad message (it does not serve it).
///
/// `restart_dir`: another directory of the same board. DAQ firmware of the
/// d4ac670 lineage (the 2026-12-13 test fire) loses FileX's folder count
/// between LIST requests, so a listing that continues at the board's cursor
/// reads the end after the first file. Its cursor starts over, and counts the
/// folder again, when a request names another directory. So an end after at
/// least one entry is asked once more after a request for `restart_dir`; if
/// that finds an entry, every later entry is asked the same way. A board that
/// lists correctly costs two requests per directory.
pub(super) async fn list_dir(
    stream: &mut BoardStream,
    dir: u8,
    dir_name: &str,
    keep: impl Fn(&str) -> bool,
    restart_dir: Option<u8>,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<Option<Vec<RemoteFile>>, StreamError> {
    let mut files = Vec::new();
    let mut index = 0_u16;
    let mut restart_each = false;
    while index < MAX_ENTRIES_PER_DIR {
        if restart_each && let Some(other) = restart_dir {
            ask(stream, other, 0, gate, cancel).await?;
        }
        let mut entry = ask(stream, dir, index, gate, cancel).await?;
        if matches!(entry, Entry::End)
            && index > 0
            && !restart_each
            && let Some(other) = restart_dir
        {
            ask(stream, other, 0, gate, cancel).await?;
            entry = ask(stream, dir, index, gate, cancel).await?;
            if matches!(entry, Entry::File { .. }) {
                log::warn!(
                    "SD listing of {dir_name}: the board ended the folder after {index} \
                     entries but holds more (DAQ firmware without the FileX listing fix); \
                     asking each entry separately"
                );
                restart_each = true;
            }
        }
        match entry {
            Entry::File { name, size, open } => {
                if keep(&name) && valid_name(&name) {
                    files.push(RemoteFile {
                        dir: dir_name.into(),
                        name,
                        size,
                        open,
                    });
                }
                index += 1;
            }
            Entry::End => break,
            Entry::BadMessage => return Ok(None),
        }
    }
    Ok(Some(files))
}
// ------------------------------------------------------- FC IGT dataset

/// FC directory 1: the integrated ground test's replay dataset (`/IGT`),
/// served read-only by the ground-test image only.
pub(crate) const FC_IGT_DIR: u8 = 1;
/// One file of the FC's `/IGT` replay dataset as the FC reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgtDatasetFile {
    pub name: String,
    pub size: u64,
    /// The FC's SHA-256 of the file on the card (hex).
    pub sha256: String,
}
/// The replay's file names: `IMU|BARO|GPS<digit>.CSV`.
pub(crate) fn igt_dataset_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["IMU", "BARO", "GPS"].iter().any(|stem| {
        upper
            .strip_prefix(stem)
            .and_then(|rest| rest.strip_suffix(".CSV"))
            .is_some_and(|digit| digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit())
    })
}
/// Lists the FC's `/IGT` dataset (directory 1) and asks the FC for each
/// file's SHA-256 (39-byte answers; nothing is downloaded). `Ok(None)`: the
/// FC image does not serve the directory (a flight image).
pub(crate) async fn fc_igt_dataset(
    manager: &'static Manager,
    router: Arc<Router>,
    gate: Gate,
) -> Result<Option<Vec<IgtDatasetFile>>, StreamError> {
    if let Some(reason) = gate() {
        return Err(StreamError::Gate(reason));
    }
    if manager
        .listing_busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(StreamError::Other(
            "SD file listing is already active".into(),
        ));
    }
    struct Busy(&'static Manager);
    impl Drop for Busy {
        fn drop(&mut self) {
            self.0.listing_busy.store(false, Ordering::Release);
        }
    }
    let _busy = Busy(manager);
    let never = AtomicBool::new(false);
    let mut stream =
        BoardStream::open(manager, router, Board::FlightComputer, &gate, &never).await?;
    let result = async {
        let Some(files) = list_dir(
            &mut stream,
            FC_IGT_DIR,
            "IGT",
            igt_dataset_name,
            None,
            &gate,
            &never,
        )
        .await?
        else {
            return Ok(None);
        };
        let mut dataset = Vec::with_capacity(files.len());
        for file in files {
            let req = TransferRequest::new(
                0,
                Board::FlightComputer,
                FC_IGT_DIR,
                &file.name,
                PathBuf::new(),
                xfer::RATE_UNIT,
            );
            let answer = board_hash(&mut stream, &req, &gate, &never).await?;
            dataset.push(IgtDatasetFile {
                name: file.name,
                size: u64::from(answer.size),
                sha256: answer.sha256.iter().map(|b| format!("{b:02x}")).collect(),
            });
        }
        Ok(Some(dataset))
    }
    .await;
    stream.finish(result.is_err());
    result
}
// ------------------------------------------------------------ local files

pub(crate) fn download_root(state: &AppState) -> PathBuf {
    crate::recording_export::directory(state).join("sd-downloads")
}
pub(super) fn local_paths(
    root: &FsPath,
    board: Board,
    dir: &str,
    name: &str,
) -> (PathBuf, PathBuf) {
    let folder = root.join(board.sender_id()).join(dir);
    (folder.join(name), folder.join(format!("{name}.part")))
}
/// A completed local copy; `None` if missing, partial or unsafe.
pub(crate) fn completed_file(root: &FsPath, board: &str, dir: &str, name: &str) -> Option<PathBuf> {
    completed_file_info(root, board, dir, name).map(|(path, _)| path)
}

/// A closed remote entry and a published regular local file have the same byte count.
pub(super) fn has_completed_copy(root: &FsPath, board: &str, entry: &RemoteFile) -> bool {
    !entry.open
        && completed_file_info(root, board, &entry.dir, &entry.name)
            .is_some_and(|(_, bytes)| bytes == entry.size)
}

/// Read the size and file type in the same metadata lookup.
fn completed_file_info(
    root: &FsPath,
    board: &str,
    dir: &str,
    name: &str,
) -> Option<(PathBuf, u64)> {
    let board = Board::from_sender_id(board).filter(|b| supports_sd_download(*b))?;
    let dir = directories(board)[dir_index(board, dir)? as usize];
    if !valid_name(name) {
        return None;
    }
    let (path, _) = local_paths(root, board, dir, name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    meta.is_file().then_some((path, meta.len()))
}
#[derive(Debug, Clone, Serialize)]
pub struct LocalFile {
    pub board: String,
    pub dir: String,
    pub name: String,
    pub bytes: u64,
    pub complete: bool,
}
pub(super) fn local_files(root: &FsPath) -> Vec<LocalFile> {
    let mut out = Vec::new();
    for board in Board::ALL
        .iter()
        .copied()
        .filter(|b| supports_sd_download(*b))
    {
        for dir in directories(board) {
            let Ok(entries) = std::fs::read_dir(root.join(board.sender_id()).join(dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let file = entry.file_name().to_string_lossy().into_owned();
                let (name, complete) = match file.strip_suffix(".part") {
                    Some(stem) => (stem.to_owned(), false),
                    None => (file, true),
                };
                if valid_name(&name) {
                    out.push(LocalFile {
                        board: board.sender_id().into(),
                        dir: (*dir).into(),
                        name,
                        bytes: meta.len(),
                        complete,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| (&a.dir, &a.name).cmp(&(&b.dir, &b.name)));
    out
}
pub(super) fn disk_ok(path: &FsPath, needed: u64) -> Result<(), String> {
    let free =
        crate::recording_sd::free_disk(path).map_err(|e| format!("disk check failed: {e}"))?;
    if free.saturating_sub(crate::recording_sd::reserve_bytes()) < needed {
        return Err("not enough free disk for this SD download (reserve kept)".into());
    }
    Ok(())
}
// --------------------------------------------------------------- transfer

/// DATA message size on the AV-bay radio. SEDSnet carries a DATA message in
/// one P2P packet split into 192-byte radio frames; with the P2P stream and
/// packet headers a 460-byte message fills three frames (measured by
/// `wire_bytes_per_payload_byte_on_an_instant_link`), so no frame is sent
/// half empty and one lost frame costs at most 460 bytes.
pub(crate) const RADIO_MSG_BYTES: u16 = 460;
/// Wired links (bench, umbilical, CAN, DAQ fill link): the board clamps it
/// to what it serves (FC 512, DAQ 1024).
pub(crate) const WIRED_MSG_BYTES: u16 = 1024;
/// Raw block size the GS asks for (KiB).
pub(crate) const BLOCK_KIB: u8 = 16;
/// DATA message size, window and compression for one link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Profile {
    pub msg: u16,
    pub window: u8,
    /// Ask for zstd (only the RRLS outbox has it).
    pub zstd: bool,
}
impl Profile {
    /// Radio: 6 messages in flight. P2P stream messages are ordered and
    /// reliable in SEDSnet, so each unacknowledged DATA message (~520 B with
    /// its SEDSnet overhead) stays in the FC router's 8 KiB queue budget
    /// until acknowledged; 6 keep the transfer near 3 KB of it.
    pub(crate) const RADIO: Self = Self {
        msg: RADIO_MSG_BYTES,
        window: 6,
        zstd: false,
    };
    /// FC on a wire: the FC answers at most 512-byte messages; 8 of them
    /// stay within the same queue budget.
    pub(crate) const FC_WIRED: Self = Self {
        msg: WIRED_MSG_BYTES,
        window: 8,
        zstd: false,
    };
    /// DAQ (fill link): 1 KiB messages, 16 in flight.
    pub(crate) const WIRED: Self = Self {
        msg: WIRED_MSG_BYTES,
        window: 16,
        zstd: false,
    };
}
/// A pacing rate that may change during the transfer (FC adaptive rate).
/// Called about every 500 ms with the gaps and bad blocks seen since the
/// last call; returns DATA bytes per second.
pub(crate) type RateFn = Arc<dyn Fn(u32) -> u64 + Send + Sync>;
/// Told when an open transfer pauses (`Some(reason)`) and resumes (`None`).
pub(crate) type PauseHook = Arc<dyn Fn(Option<&str>) + Send + Sync>;
pub(crate) struct TransferRequest {
    pub(super) id: u64,
    pub(super) board: Board,
    pub(super) dir: u8,
    pub(super) name: String,
    pub(super) root: PathBuf,
    /// DATA bytes per second (whole messages, headers included).
    pub(super) max_bps: u64,
    pub(super) profile: Profile,
    /// Offer the finished file to the launch captures (operator and DAQ
    /// launch downloads). The FC collection attaches it itself.
    pub(super) attach: bool,
    /// Blocks that failed their length or CRC-32 and were requested again.
    pub(super) crc_errors: AtomicU64,
    /// Another SD file service than the board itself (host, P2P port).
    pub(super) peer: Option<(&'static str, u16)>,
    /// Local folder under `<root>/<board>/` instead of the wire directory.
    pub(super) local_dir: Option<&'static str>,
    pub(super) rate_fn: Option<RateFn>,
    pub(super) on_pause: Option<PauseHook>,
}
impl TransferRequest {
    pub(super) fn new(
        id: u64,
        board: Board,
        dir: u8,
        name: &str,
        root: PathBuf,
        max_bps: u64,
    ) -> Self {
        Self {
            id,
            board,
            dir,
            name: name.into(),
            root,
            max_bps: max_bps.max(xfer::RATE_UNIT),
            profile: Profile::WIRED,
            attach: true,
            crc_errors: AtomicU64::new(0),
            peer: None,
            local_dir: None,
            rate_fn: None,
            on_pause: None,
        }
    }

    pub(super) fn rate(&self, losses: u32) -> u64 {
        self.rate_fn
            .as_ref()
            .map_or(self.max_bps, |f| f(losses))
            .max(xfer::RATE_UNIT)
    }
}
pub(super) const KEEPALIVE: Duration = Duration::from_secs(5);
pub(super) const ACK_EVERY: Duration = Duration::from_secs(1);
pub(super) const ACK_GAP_EVERY: Duration = Duration::from_millis(500);
pub(super) const RATE_CHECK: Duration = Duration::from_millis(500);
pub(super) const HASH_TIMEOUT: Duration = Duration::from_secs(180);
