//! Download jobs and their routes.

use super::*;

pub(super) async fn run_job(
    manager: &'static Manager,
    router: Arc<Router>,
    req: TransferRequest,
    gate: Gate,
    cancel: Arc<AtomicBool>,
) {
    let result = transfer(manager, router, &req, &gate, &cancel).await;
    if let Err(error) = result {
        let (phase, message) = match error {
            StreamError::Cancelled => (
                Phase::Cancelled,
                "cancelled; partial data kept for resume".to_string(),
            ),
            StreamError::Gate(reason) => (
                Phase::Paused,
                format!("paused: {reason}; resume when allowed"),
            ),
            StreamError::Other(e) => (Phase::Failed, format!("{e}; partial data kept for resume")),
        };
        manager.update(req.id, |s| {
            s.phase = phase;
            s.message = message;
        });
    }
}
pub(super) fn start_job(
    manager: &'static Manager,
    router: Arc<Router>,
    board: Board,
    dir: &str,
    name: &str,
    root: PathBuf,
    gate: Gate,
) -> Result<JobStatus, String> {
    start_job_at(
        manager,
        router,
        board,
        dir,
        name,
        root,
        gate,
        max_bytes_per_second(),
    )
}
#[expect(
    clippy::too_many_arguments,
    reason = "one job's owned transfer context"
)]
pub(super) fn start_job_at(
    manager: &'static Manager,
    router: Arc<Router>,
    board: Board,
    dir: &str,
    name: &str,
    root: PathBuf,
    gate: Gate,
    max_bps: u64,
) -> Result<JobStatus, String> {
    if !supports_sd_download(board) {
        return Err(format!("{} does not serve SD downloads", board.as_str()));
    }
    let dir_i = dir_index(board, dir).ok_or("unknown SD folder")?;
    if !valid_name(name) {
        return Err("invalid SD file name".into());
    }
    if let Some(reason) = gate() {
        return Err(reason);
    }
    let (id, cancel) = manager.create_job(board, directories(board)[dir_i as usize], name)?;
    let req = TransferRequest::new(id, board, dir_i, name, root, max_bps);
    tokio::spawn(run_job(manager, router, req, gate, cancel));
    Ok(manager.get(id).expect("new SD download job"))
}
pub(super) async fn refresh_listing(
    manager: &'static Manager,
    router: Arc<Router>,
    board: Board,
    gate: Gate,
) -> Result<Listing, String> {
    read_listing(manager, router, ListingScope::Full(board), gate).await
}

enum ListingScope {
    Full(Board),
    DaqAttempts,
}

/// A background scan needs only directory zero. A partial scan cannot replace
/// the caller-visible full directory listing or advance its timestamp. Open
/// files are included (flagged): the launch fetch reports a file still being
/// written instead of missing it.
pub(super) async fn daq_launch_entries(
    manager: &'static Manager,
    router: Arc<Router>,
    gate: Gate,
) -> Result<Vec<RemoteFile>, String> {
    let listing = read_listing(manager, router, ListingScope::DaqAttempts, gate).await?;
    Ok(listing.files)
}

async fn read_listing(
    manager: &'static Manager,
    router: Arc<Router>,
    scope: ListingScope,
    gate: Gate,
) -> Result<Listing, String> {
    let (board, dirs) = match scope {
        ListingScope::Full(board) => (board, directories(board)),
        ListingScope::DaqAttempts => (Board::DaqBoard, &DIRECTORIES[..1]),
    };
    if !supports_sd_download(board) {
        return Err(format!("{} does not serve SD downloads", board.as_str()));
    }
    if let Some(reason) = gate() {
        return Err(reason);
    }
    if manager.active() {
        return Err("an SD download or listing is already active".into());
    }
    if manager
        .listing_busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("SD file listing is already active".into());
    }
    struct Busy(&'static Manager);
    impl Drop for Busy {
        fn drop(&mut self) {
            self.0.listing_busy.store(false, Ordering::Release);
        }
    }
    let _busy = Busy(manager);
    let never = AtomicBool::new(false);
    let files = async {
        let mut stream = BoardStream::open(manager, router, board, &gate, &never).await?;
        let files = list_dirs(
            &mut stream,
            dirs,
            board == Board::FlightComputer,
            // Only the DAQ firmware needs the cursor restart (see list_dir).
            if board == Board::DaqBoard {
                DIRECTORIES.len() as u8
            } else {
                0
            },
            &gate,
            &never,
        )
        .await;
        stream.finish(files.is_err());
        files
    }
    .await
    .map_err(|e| match e {
        StreamError::Gate(reason) => reason,
        StreamError::Cancelled => "cancelled".into(),
        StreamError::Other(e) => e,
    })?;
    let listing = Listing {
        board: board.sender_id().into(),
        listed_at_ms: now_ms(),
        files,
    };
    if matches!(scope, ListingScope::Full(_)) {
        manager
            .listings
            .lock()
            .expect("sd listings")
            .insert(listing.board.clone(), listing.clone());
    }
    Ok(listing)
}
// ------------------------------------------------------------------- HTTP

#[derive(Deserialize)]
pub struct StartRequest {
    pub(super) dir: String,
    pub(super) name: String,
}
pub(super) fn parse_board(raw: &str) -> Option<Board> {
    crate::firmware_update::parse_board_target(raw).filter(|b| supports_sd_download(*b))
}
#[expect(
    clippy::result_large_err,
    reason = "Axum handlers return the rejection Response directly"
)]
pub(super) async fn command_principal(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let principal = crate::web::authorize_headers(state, headers, Permission::SendCommands).await?;
    if !principal.permissions.send_commands || !principal.allows_command_name("SdDownload") {
        return Err((
            StatusCode::FORBIDDEN,
            "SD download requires command permission",
        )
            .into_response());
    }
    if state.shutdown_requested.load(Ordering::Acquire) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "ground station is shutting down",
        )
            .into_response());
    }
    Ok(())
}
pub(super) fn app_gate(state: &Arc<AppState>) -> Gate {
    let weak = Arc::downgrade(state);
    Arc::new(move || match weak.upgrade() {
        Some(state) if state.shutdown_requested.load(Ordering::Acquire) => {
            Some("ground station is shutting down".into())
        }
        Some(state) => station_gate(&state),
        None => Some("ground station stopped".into()),
    })
}
/// File listings, jobs and local copies for the SD download panel.
pub async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    let root = download_root(&state);
    let listings = MANAGER
        .listings
        .lock()
        .expect("sd listings")
        .values()
        .cloned()
        .collect::<Vec<_>>();
    let blocked = station_gate(&state);
    Json(serde_json::json!({
        "boards": Board::ALL.iter().filter(|b| supports_sd_download(**b)).map(|b| b.sender_id()).collect::<Vec<_>>(),
        "allowed": blocked.is_none(),
        "blocked_reason": blocked,
        "max_bytes_per_second": max_bytes_per_second(),
        "listings": listings,
        "jobs": MANAGER.list(),
        "local": local_files(&root),
        "fc_collect": fc::status(&state),
        "launch_fetch": launch_match::status(),
    }))
    .into_response()
}
pub async fn list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
) -> Response {
    if let Err(e) = command_principal(&state, &headers).await {
        return e;
    }
    let Some(board) = parse_board(&board) else {
        return (StatusCode::BAD_REQUEST, "board does not serve SD downloads").into_response();
    };
    if let Some(reason) = station_gate(&state) {
        return (StatusCode::CONFLICT, reason).into_response();
    }
    let Some(router) = state.topology_router.get().cloned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "router unavailable").into_response();
    };
    match refresh_listing(&MANAGER, router, board, app_gate(&state)).await {
        Ok(listing) => Json(listing).into_response(),
        Err(e) if e.contains("already active") => (StatusCode::CONFLICT, e).into_response(),
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
    }
}
pub async fn start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
    Json(body): Json<StartRequest>,
) -> Response {
    if let Err(e) = command_principal(&state, &headers).await {
        return e;
    }
    let Some(board) = parse_board(&board) else {
        return (StatusCode::BAD_REQUEST, "board does not serve SD downloads").into_response();
    };
    if let Some(reason) = station_gate(&state) {
        return (StatusCode::CONFLICT, reason).into_response();
    }
    let Some(router) = state.topology_router.get().cloned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "router unavailable").into_response();
    };
    let root = download_root(&state);
    if let Err(e) = std::fs::create_dir_all(&root)
        .map_err(|e| e.to_string())
        .and_then(|_| disk_ok(&root, 64 * 1024 * 1024))
    {
        return (StatusCode::INSUFFICIENT_STORAGE, e).into_response();
    }
    match start_job_at(
        &MANAGER,
        router,
        board,
        &body.dir,
        &body.name,
        root,
        app_gate(&state),
        max_bytes_per_second_for(&state, board),
    ) {
        Ok(job) => (StatusCode::ACCEPTED, Json(job)).into_response(),
        Err(e) if e.contains("already active") => (StatusCode::CONFLICT, e).into_response(),
        Err(e) if e.starts_with("SD downloads") => (StatusCode::CONFLICT, e).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}
pub async fn cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Response {
    if let Err(e) = command_principal(&state, &headers).await {
        return e;
    }
    match MANAGER.cancel(id) {
        Ok(job) => Json(job).into_response(),
        Err(e) if e.contains("not found") => (StatusCode::NOT_FOUND, e).into_response(),
        Err(e) => (StatusCode::CONFLICT, e).into_response(),
    }
}
#[derive(Deserialize)]
pub struct ImportSource {
    pub(super) board: String,
    pub(super) dir: String,
    pub(super) name: String,
}
/// Feeds a completed download into the unchanged SD import (same admin rule,
/// limits, staging, worker and merge) instead of a browser file upload.
pub async fn import_downloaded(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, token)): Path<(String, String)>,
    Json(source): Json<ImportSource>,
) -> Response {
    if let Err(e) = crate::recording_sd::admin(&state, &headers).await {
        return e;
    }
    let root = download_root(&state);
    let Some(path) = completed_file(&root, &source.board, &source.dir, &source.name) else {
        return (
            StatusCode::NOT_FOUND,
            "downloaded SD file not found or incomplete",
        )
            .into_response();
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let body = futures::stream::try_unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0_u8; 64 * 1024];
        let n = file.read(&mut buffer).await?;
        if n == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        buffer.truncate(n);
        Ok(Some((axum::body::Bytes::from(buffer), file)))
    });
    crate::recording_sd::upload(
        State(state),
        headers,
        Path((id, token)),
        axum::body::Body::from_stream(body),
    )
    .await
}
pub fn routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/sd_download", get(status))
        .route("/api/sd_download/{board}/list", post(list))
        .route("/api/sd_download/{board}/start", post(start))
        .route("/api/sd_download/jobs/{id}/cancel", post(cancel))
        .route("/api/sd_download/fc", get(fc::status_route))
        .route("/api/sd_download/fc/stop", post(fc::stop_route))
        .route("/api/sd_download/fc/resume", post(fc::resume_route))
        .route(
            "/api/recordings/{id}/sd/imports/{token}/download",
            post(import_downloaded),
        )
}
