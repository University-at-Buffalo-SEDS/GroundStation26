//! File transfer and launch-file fetches.

use super::*;

pub(super) async fn transfer(
    manager: &Manager,
    router: Arc<Router>,
    req: &TransferRequest,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<(), StreamError> {
    let dir_name = match req.local_dir {
        Some(dir) => dir,
        None => directories(req.board)
            .get(req.dir as usize)
            .copied()
            .ok_or_else(|| "unknown SD folder".to_string())?,
    };
    let (final_path, part_path) = local_paths(&req.root, req.board, dir_name, &req.name);
    tokio::fs::create_dir_all(part_path.parent().expect("download folder"))
        .await
        .map_err(|e| format!("cannot create download folder: {e}"))?;
    // A finished copy of a file that was still being written is refreshed by
    // resuming after its last byte (the tail check below still applies).
    if tokio::fs::metadata(&part_path).await.is_err()
        && tokio::fs::metadata(&final_path).await.is_ok()
    {
        tokio::fs::rename(&final_path, &part_path)
            .await
            .map_err(|e| format!("cannot reopen finished copy: {e}"))?;
    }
    let mut have = match tokio::fs::metadata(&part_path).await {
        Ok(meta) => meta.len(),
        Err(_) => 0,
    };
    manager.update(req.id, |s| {
        s.phase = Phase::Connecting;
        s.message = format!(
            "connecting to {}",
            req.peer.map_or(req.board.sender_id(), |p| p.0)
        );
    });
    let (host, service_port) = req
        .peer
        .unwrap_or((req.board.sender_id(), SD_FILE_STREAM_PORT));
    let mut stream =
        BoardStream::open_peer(manager, router, host, service_port, gate, cancel).await?;

    // Resume check: our last bytes must still match the card, else the card
    // was replaced or rewritten and we restart from zero.
    if have > 0 {
        let check = have.saturating_sub(RESUME_CHECK_BYTES);
        let (remote, _) = read_range(&mut stream, req, check, have - check, gate).await?;
        let mut local = vec![0_u8; (have - check) as usize];
        {
            use tokio::io::{AsyncReadExt, AsyncSeekExt};
            let mut file = tokio::fs::File::open(&part_path)
                .await
                .map_err(|e| format!("cannot reopen partial file: {e}"))?;
            file.seek(std::io::SeekFrom::Start(check))
                .await
                .map_err(|e| e.to_string())?;
            file.read_exact(&mut local)
                .await
                .map_err(|e| e.to_string())?;
        }
        if remote != local {
            have = 0;
            let _ = tokio::fs::remove_file(&part_path).await;
        }
    }
    let resumed_from = have;
    manager.update(req.id, |s| {
        s.phase = Phase::Transferring;
        s.resumed_from = resumed_from;
        s.bytes_done = resumed_from;
        s.message = if resumed_from > 0 {
            format!("resuming at {resumed_from} bytes")
        } else {
            "transferring".into()
        };
    });
    let started = Instant::now();
    let mut received = 0_u64;
    let mut last_disk_check = have;
    let mut hash_mismatches = 0;
    loop {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_path)
            .await
            .map_err(|e| format!("cannot open partial file: {e}"))?;
        let mut fetch = Fetch::open(&mut stream, req, have, 0, gate, cancel).await?;
        if let Some(fetch) = fetch.as_mut() {
            let total = fetch.size;
            loop {
                let next = fetch.next().await;
                let bytes = match next {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => break,
                    Err(error) => {
                        file.flush().await.map_err(|e| e.to_string())?;
                        return Err(error);
                    }
                };
                file.write_all(&bytes)
                    .await
                    .map_err(|e| format!("cannot write download: {e}"))?;
                have += bytes.len() as u64;
                received += bytes.len() as u64;
                let elapsed = started.elapsed().as_secs_f64().max(0.001);
                let crc_errors = req.crc_errors.load(Ordering::Relaxed);
                manager.update(req.id, |s| {
                    s.bytes_done = have;
                    s.total_bytes = total.max(have);
                    s.bytes_per_second = (received as f64 / elapsed) as u64;
                    s.crc_errors = crc_errors;
                    if s.message.starts_with("paused") || s.message.starts_with("resuming") {
                        s.message = "transferring".into();
                    }
                });
                if have - last_disk_check >= 4 * 1024 * 1024 {
                    last_disk_check = have;
                    disk_ok(&req.root, 64 * 1024 * 1024)?;
                }
            }
        }
        if let Some(fetch) = fetch {
            fetch.close();
        }
        file.flush().await.map_err(|e| e.to_string())?;
        file.sync_all().await.map_err(|e| e.to_string())?;
        drop(file);
        // End to end: the board's SHA-256 of the file against our copy's.
        let hash = board_hash(&mut stream, req, gate, cancel).await?;
        let size = u64::from(hash.size);
        if size > have {
            // Still being written: fetch what was added.
            continue;
        }
        let path = part_path.clone();
        let local = tokio::task::spawn_blocking(move || sha256_file(&path))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        if size == have && local == hash.sha256 {
            break;
        }
        hash_mismatches += 1;
        log::warn!(
            "{} SD {}: SHA-256 differs from the card ({have} of {size} bytes); fetching it again",
            req.board.sender_id(),
            req.name
        );
        let _ = tokio::fs::remove_file(&part_path).await;
        have = 0;
        if hash_mismatches >= 2 {
            return Err(StreamError::Other(format!(
                "{}: the copy's SHA-256 differs from the card's",
                req.name
            )));
        }
    }
    stream.finish(false);
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("cannot finalize download: {e}"))?;
    // A board launch file follows its GS launch capture; an ordinary file can
    // supply the lead-up of one already attached. This runs before the job
    // reads Complete: the launch fetch waits for the job to leave its active
    // phase and then checks whether the capture is still owed, so a Complete
    // published before the attach made it report an attached file as missing.
    if req.attach
        && let Some(data_root) = req.root.parent().map(FsPath::to_path_buf)
    {
        let name = req.name.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Err(error) = crate::recording_store::board_sd::offer_file(
                &data_root,
                &final_path,
                &name,
                "network_download",
            ) {
                log::warn!("board SD {name}: could not attach to its launch capture: {error}");
            }
        })
        .await;
    }
    manager.update(req.id, |s| {
        s.phase = Phase::Complete;
        s.bytes_done = have;
        s.total_bytes = have;
        s.message = "downloaded and SHA-256 verified; ready to import".into();
    });
    Ok(())
}
pub(super) static LAUNCH_FETCH: AtomicBool = AtomicBool::new(false);
/// The launch fetch is running (waiting for a safe state or transferring).
pub(super) static LAUNCH_FETCH_RUNNING: AtomicBool = AtomicBool::new(false);
/// A launch capture was saved: fetch the DAQ's launch files once allowed.
pub(crate) fn schedule_launch_fetch() {
    LAUNCH_FETCH.store(true, Ordering::Release);
}
/// A DAQ launch-file fetch is scheduled or running: the low-priority lead-up
/// fetch yields the link to it.
pub(crate) fn launch_fetch_owed() -> bool {
    LAUNCH_FETCH.load(Ordering::Acquire) || LAUNCH_FETCH_RUNNING.load(Ordering::Acquire)
}
pub(crate) fn take_launch_fetch() -> bool {
    LAUNCH_FETCH.swap(false, Ordering::AcqRel)
}
/// Wait between DAQ launch-file listing attempts.
pub(super) const LAUNCH_LIST_RETRY: Duration = Duration::from_secs(15);
/// DAQ launch-file listing attempts before the fetch gives up.
pub(super) const LAUNCH_LIST_ATTEMPTS: u32 = 4;
/// Wait before the card is listed again while a capture is still owed its
/// launch file (the DAQ still writing it, a listing that missed it).
pub(super) const LAUNCH_RELIST_WAIT: Duration = Duration::from_secs(60);
/// Fetch rounds (listing, downloads, verdicts) before the fetch gives up.
pub(super) const LAUNCH_ROUNDS: u32 = 5;

/// Waits until downloads are allowed and the SD link is free; false after
/// `deadline`.
async fn wait_allowed(state: &AppState, deadline: Instant) -> bool {
    while station_gate(state).is_some() || MANAGER.active() {
        if Instant::now() >= deadline {
            log::warn!(
                "DAQ launch files were not fetched: downloads stayed unavailable for an hour"
            );
            launch_match::set_status(
                "failed",
                "DAQ launch files were not fetched: downloads stayed unavailable for an hour",
            );
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    true
}

/// Fetches the DAQ launch file of each launch capture that has none yet, as
/// soon as downloads are allowed (Idle, Landed or Recovery, no sequence, no
/// other transfer). Each round lists the DAQ's `/LAUNCH` folder, downloads
/// only the closed files whose name time matches an owed capture
/// ([`launch_match`]; each attaches itself, see `transfer`) and records each
/// capture's verdict. While a capture is still owed, the card is listed again
/// after [`LAUNCH_RELIST_WAIT`], at most [`LAUNCH_ROUNDS`] rounds and an hour.
pub(crate) async fn fetch_launch_files(state: Arc<AppState>) {
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            LAUNCH_FETCH_RUNNING.store(false, Ordering::Release);
        }
    }
    LAUNCH_FETCH_RUNNING.store(true, Ordering::Release);
    let _running = Running;
    let deadline = Instant::now() + Duration::from_secs(3600);
    let data_root = crate::recording_export::directory(&state);
    for round in 1..=LAUNCH_ROUNDS {
        launch_match::set_status("waiting", "waiting until SD downloads are allowed");
        // Start as soon as the station is safe (the burn report waits on it).
        if !wait_allowed(&state, deadline).await {
            return;
        }
        let Some(router) = state.topology_router.get().cloned() else {
            return;
        };
        // A listing that times out (the DAQ busy closing its launch file, a lost answer) is retried a few times: the
        // burn report's final version depends on it. Not indefinitely: the FC SD collection waits behind this fetch,
        // and a DAQ that refuses its SD stream (its flight state not Idle, Landed or Recovery) never answers.
        launch_match::set_status("listing", "listing the DAQ's launch files");
        let mut attempts = 0;
        let files = loop {
            attempts += 1;
            match daq_launch_entries(&MANAGER, router.clone(), app_gate(&state)).await {
                Ok(files) => break files,
                Err(error)
                    if attempts < LAUNCH_LIST_ATTEMPTS
                        && Instant::now() + LAUNCH_LIST_RETRY < deadline =>
                {
                    log::warn!(
                        "DAQ launch files: listing failed: {error}; retrying in {} s",
                        LAUNCH_LIST_RETRY.as_secs()
                    );
                    tokio::time::sleep(LAUNCH_LIST_RETRY).await;
                    if !wait_allowed(&state, deadline).await {
                        return;
                    }
                }
                Err(error) => {
                    log::warn!("DAQ launch files: listing failed: {error}");
                    launch_match::set_status(
                        "failed",
                        &format!("listing the DAQ's launch files failed: {error}"),
                    );
                    return;
                }
            }
        };
        let last = round == LAUNCH_ROUNDS || Instant::now() + LAUNCH_RELIST_WAIT >= deadline;
        let owed = launch_match::fetch_round(
            &MANAGER,
            router,
            &data_root,
            &files,
            app_gate(&state),
            now_ms() as i64,
            last,
        )
        .await;
        if !owed || last {
            return;
        }
        tokio::time::sleep(LAUNCH_RELIST_WAIT).await;
    }
}
