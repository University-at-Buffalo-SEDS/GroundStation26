//! Which DAQ launch file belongs to which launch capture.
//!
//! The DAQ opens a launch file when the station accepts Launch and names it
//! after the network UTC of that moment (`DAQ_LAUNCH_<ms>_<n>.CSV`); the
//! station's launch capture starts at the same acceptance. The automatic
//! fetch downloads only files whose name time falls in a capture's span, so
//! an earlier attempt's file (the 13:53 file of the 2026-12-13 fire) is never
//! fetched as a later launch's file. A capture without a matching file is
//! told so in its manifest (`details.daq_launch_file`), and the card is
//! listed again later: the DAQ may still be writing the file.
use super::*;
use crate::recording_store::board_sd;

/// The name time may precede the capture's start by this much (the DAQ
/// names the file at the clock's arrival; network clocks differ a little).
pub(crate) const NAME_LEAD_MS: i64 = 60_000;
/// A capture saved longer ago than this is not owed a launch file any more.
pub(crate) const OWED_MAX_AGE_MS: i64 = 24 * 3_600_000;
/// The manifest detail with the automatic fetch's verdict.
pub(crate) const DETAIL: &str = "daq_launch_file";

/// The network-UTC time in a DAQ launch file name, if it carries one.
pub(crate) fn launch_name_ms(name: &str) -> Option<i64> {
    let upper = name.to_ascii_uppercase();
    let rest = upper.strip_prefix("DAQ_LAUNCH_")?.strip_suffix(".CSV")?;
    let (ms, seq) = rest.split_once('_')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(ms) || !digits(seq) {
        return None;
    }
    // The DAQ's bounds of a valid network time (1980 to 2108).
    let ms = ms.parse::<i64>().ok()?;
    (315_532_800_000..4_354_819_200_000)
        .contains(&ms)
        .then_some(ms)
}

/// A launch-type capture still without a DAQ launch file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwedCapture {
    pub folder: PathBuf,
    pub id: String,
    /// Span a matching file's name time lies in.
    pub from_ms: i64,
    pub to_ms: i64,
}

/// Launch, HITL and ground-test captures that started in the last
/// [`OWED_MAX_AGE_MS`] and hold no DAQ launch file.
pub(crate) fn owed_captures(data_root: &FsPath, now_ms: i64) -> Vec<OwedCapture> {
    let mut out: Vec<OwedCapture> = board_sd::daq_launch_folders(data_root)
        .into_iter()
        .filter_map(|folder| {
            let m = crate::recording_store::read_manifest(&folder)?;
            let has_launch_file = m.board_sd.iter().any(|e| {
                e.board == "DAQ" && board_sd::classify_name(&e.file).is_some_and(|(_, l)| l)
            });
            if has_launch_file || m.event_start_ms < now_ms - OWED_MAX_AGE_MS {
                return None;
            }
            Some(OwedCapture {
                folder,
                id: m.id,
                from_ms: m.event_start_ms - NAME_LEAD_MS,
                to_ms: m.event_end_ms.max(m.event_start_ms) + board_sd::MATCH_SLACK_MS,
            })
        })
        .collect();
    out.sort_by(|a, b| a.folder.cmp(&b.folder));
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Closed files whose name time matches: fetched.
    Fetch(Vec<String>),
    /// Only files still being written match: listed again later.
    StillOpen(Vec<String>),
    /// No launch file on the card matches.
    NoneMatching,
}

/// What to download for the owed captures from a `/LAUNCH` listing.
pub(crate) fn plan(files: &[RemoteFile], owed: &[OwedCapture]) -> (Vec<RemoteFile>, Vec<Verdict>) {
    let mut fetch: Vec<RemoteFile> = Vec::new();
    let verdicts = owed
        .iter()
        .map(|capture| {
            let matching: Vec<&RemoteFile> = files
                .iter()
                .filter(|f| f.dir == DIRECTORIES[0])
                .filter(|f| {
                    launch_name_ms(&f.name)
                        .is_some_and(|ms| (capture.from_ms..=capture.to_ms).contains(&ms))
                })
                .collect();
            let closed: Vec<&RemoteFile> = matching.iter().copied().filter(|f| !f.open).collect();
            if closed.is_empty() {
                return if matching.is_empty() {
                    Verdict::NoneMatching
                } else {
                    Verdict::StillOpen(matching.iter().map(|f| f.name.clone()).collect())
                };
            }
            for file in &closed {
                if !fetch.iter().any(|f| f.name == file.name) {
                    fetch.push((*file).clone());
                }
            }
            Verdict::Fetch(closed.iter().map(|f| f.name.clone()).collect())
        })
        .collect();
    (fetch, verdicts)
}

/// "2026-12-13 21:22:24 UTC".
fn utc(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map(|t| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                t.year(),
                u8::from(t.month()),
                t.day(),
                t.hour(),
                t.minute(),
                t.second()
            )
        })
        .unwrap_or_else(|_| format!("{ms} ms"))
}

/// The plain-language verdict of one capture after a fetch round, and its
/// manifest state (`attached`, `still_open`, `not_attached`, `none_matching`).
pub(crate) fn describe(
    capture: &OwedCapture,
    verdict: &Verdict,
    attached: bool,
    listed: &[String],
    final_round: bool,
) -> (&'static str, String) {
    let later = if final_round {
        "The station stops looking; fetch the file from the SD download panel if the card has it."
    } else {
        "The station lists the card again shortly."
    };
    let span = format!("{} to {}", utc(capture.from_ms), utc(capture.to_ms));
    match (attached, verdict) {
        (true, Verdict::Fetch(names)) => (
            "attached",
            format!("DAQ launch file {} attached.", names.join(", ")),
        ),
        (true, _) => ("attached", "DAQ launch file attached.".into()),
        (false, Verdict::Fetch(names)) => (
            "not_attached",
            format!(
                "DAQ launch file {} was fetched but not attached: its rows do not cover this \
                 capture's window, or the download did not finish. {later}",
                names.join(", ")
            ),
        ),
        (false, Verdict::StillOpen(names)) => (
            "still_open",
            format!(
                "DAQ launch file {} is still being written on the card. {later}",
                names.join(", ")
            ),
        ),
        (false, Verdict::NoneMatching) => (
            "none_matching",
            format!(
                "No DAQ launch file for this launch: no file in the DAQ's /LAUNCH folder is named \
                 for {span} (the card lists {}). The high-rate data may be in the DAQ's ordinary \
                 file (UTC or NO_UTC folder). {later}",
                if listed.is_empty() {
                    "no launch files".to_string()
                } else {
                    listed.join(", ")
                }
            ),
        ),
    }
}

/// One fetch round: plans from `files` (the DAQ's `/LAUNCH` listing, open
/// files included), downloads the matching closed files one at a time (each
/// attaches itself, see `transfer`), and records every owed capture's verdict.
/// Returns whether a capture is still owed (list again later).
pub(crate) async fn fetch_round(
    manager: &'static Manager,
    router: Arc<Router>,
    data_root: &FsPath,
    files: &[RemoteFile],
    gate: Gate,
    now: i64,
    final_round: bool,
) -> bool {
    let owed = owed_captures(data_root, now);
    if owed.is_empty() {
        set_status("done", "no launch capture is waiting for a DAQ launch file");
        return false;
    }
    let (fetch, verdicts) = plan(files, &owed);
    let root = data_root.join("sd-downloads");
    if std::fs::create_dir_all(&root).is_err() {
        return true;
    }
    for file in fetch {
        if has_completed_copy(&root, "DAQ", &file) {
            // Downloaded earlier: offer it again (its capture is still owed).
            let path = root.join("DAQ").join(&file.dir).join(&file.name);
            let (data, name) = (data_root.to_path_buf(), file.name.clone());
            let _ = tokio::task::spawn_blocking(move || {
                board_sd::offer_file(&data, &path, &name, "network_download")
            })
            .await;
            continue;
        }
        if disk_ok(&root, file.size.saturating_add(64 * 1024 * 1024)).is_err() {
            log::warn!("DAQ launch files: not enough free disk for {}", file.name);
            set_status("failed", &format!("not enough free disk for {}", file.name));
            return false;
        }
        let job = match start_job(
            manager,
            router.clone(),
            Board::DaqBoard,
            DIRECTORIES[0],
            &file.name,
            root.clone(),
            gate.clone(),
        ) {
            Ok(job) => job,
            Err(error) => {
                log::warn!("DAQ launch file {}: {error}", file.name);
                break;
            }
        };
        set_status(
            "fetching",
            &format!("fetching DAQ launch file {}", file.name),
        );
        log::info!(
            "fetching DAQ launch file {} for its launch capture",
            file.name
        );
        while manager.get(job.id).is_some_and(|s| s.phase.is_active()) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let still = owed_captures(data_root, now);
    let listed: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
    let mut summary = Vec::new();
    for (capture, verdict) in owed.iter().zip(&verdicts) {
        let attached = !still.iter().any(|c| c.folder == capture.folder);
        let (state, message) = describe(capture, verdict, attached, &listed, final_round);
        if attached {
            log::info!("capture {}: {message}", capture.id);
        } else {
            log::warn!("capture {}: {message}", capture.id);
        }
        let detail = serde_json::json!({
            "state": state,
            "message": message,
            "checked_at_ms": now_ms(),
            "listed": listed,
        });
        if let Err(error) = board_sd::set_detail(&capture.folder, DETAIL, detail) {
            log::warn!(
                "capture {}: cannot record the DAQ launch file verdict: {error}",
                capture.id
            );
        }
        summary.push(format!("{}: {message}", capture.id));
    }
    let owed_now = !still.is_empty();
    set_status(
        if owed_now && !final_round {
            "waiting"
        } else {
            "done"
        },
        &summary.join(" "),
    );
    owed_now
}

/// The automatic launch-file fetch's last state for `GET /api/sd_download`.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct LaunchFetchStatus {
    pub state: String,
    pub message: String,
    pub updated_at_ms: u64,
}

static STATUS: Mutex<Option<LaunchFetchStatus>> = Mutex::new(None);

pub(crate) fn set_status(state: &str, message: &str) {
    *STATUS.lock().expect("launch fetch status") = Some(LaunchFetchStatus {
        state: state.into(),
        message: message.into(),
        updated_at_ms: now_ms(),
    });
}

pub(crate) fn status() -> Option<LaunchFetchStatus> {
    STATUS.lock().expect("launch fetch status").clone()
}
