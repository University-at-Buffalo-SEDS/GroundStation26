//! The download worker: evaluation, environment and the list/launch/dataset/attach steps.

use super::*;

/// Applies the trigger: creates a job when Landed is confirmed or Recovery is
/// reported, the setting is on and the latch is armed. Returns the new job.
pub(crate) fn evaluate_at(
    root: &FsPath,
    enabled: bool,
    flight_from_ms: Option<i64>,
    link: Link,
    now: u64,
) -> Option<FcJob> {
    let (fired, saw_flight) = {
        let mut triggers = TRIGGERS.lock().unwrap_or_else(|e| e.into_inner());
        let trigger = triggers.entry(root.to_path_buf()).or_default();
        let saw = std::mem::take(&mut trigger.saw_flight);
        (trigger.poll(now), saw)
    };
    if !saw_flight && fired.is_none() {
        return None;
    }
    modify(root, |s| {
        if saw_flight {
            s.armed = true;
        }
        let kind = fired?;
        if !enabled || !s.armed {
            return None;
        }
        s.armed = false;
        if s.jobs.iter().any(|j| !j.done) {
            return None;
        }
        let id = s.next_id.max(1);
        s.next_id = id + 1;
        let job = FcJob {
            id,
            trigger: kind.into(),
            triggered_at_ms: now,
            flight_from_ms,
            phase: "waiting".into(),
            message: format!(
                "FC {} confirmed: collecting its SD launch file",
                if kind == "recovery" {
                    "Recovery"
                } else {
                    "Landed"
                }
            ),
            link: link.as_str().into(),
            ..FcJob::default()
        };
        // Bounded history.
        if s.jobs.len() >= 20 {
            s.jobs.remove(0);
        }
        s.jobs.push(job.clone());
        log::info!("FC SD collection queued ({kind})");
        Some(job)
    })
}
// ------------------------------------------------------------------ worker

pub(super) type PauseFn = Arc<dyn Fn(Stage) -> Option<String> + Send + Sync>;
/// Everything the worker needs; production builds it from `AppState`, tests
/// from fakes.
#[derive(Clone)]
pub(crate) struct Env {
    pub manager: &'static Manager,
    pub router: Arc<Router>,
    pub root: PathBuf,
    pub link: Link,
    pub rate: u64,
    pub leadup: bool,
    /// Why the collection must not use the link now (all rules but the stop).
    pub pause: PauseFn,
    /// A launch, HITL or ground-test capture is open or being saved.
    pub capture_pending: Arc<dyn Fn() -> bool + Send + Sync>,
    pub notify: Arc<dyn Fn(String) + Send + Sync>,
    pub alive: Arc<dyn Fn() -> bool + Send + Sync>,
    /// The pacing rate, read about every 500 ms (adaptive on the radio).
    pub rate_fn: Option<RateFn>,
    /// Worker poll period while waiting or paused.
    pub poll: Duration,
    /// Backoff unit: retry n waits min(5 * 2^(n-1) units, 60 s worth).
    pub backoff_unit_ms: u64,
    /// A downloaded file without a matching capture waits this long for one.
    pub capture_wait_ms: u64,
    /// Integrated ground test (the FC runs its `--ground-test` image): the
    /// collection also records the card's `/IGT` replay dataset.
    pub igt: bool,
    /// The committed IGT datasets the card's is matched against.
    pub igt_sets: PathBuf,
    /// Whether the FC's image serves the SD read service, from its last fresh
    /// BOARD_HEALTH (word 6 bit 29); `None` without one.
    pub service: Arc<dyn Fn() -> Option<bool> + Send + Sync>,
    /// For an FC reporting no service, a listing that has not answered within
    /// this long ends the job "unavailable" (a silent stream would otherwise
    /// retry for minutes).
    pub no_service_list_timeout: Duration,
    /// RRLS role: keep each verified file in the relay outbox for the GS.
    pub outbox: bool,
}
impl Env {
    pub(super) fn reason(&self, stage: Stage) -> Option<String> {
        if stop_flag(&self.root).load(Ordering::Acquire) {
            return Some("stopped by the operator".into());
        }
        (self.pause)(stage)
    }
    pub(super) fn gate(&self, stage: Stage) -> Gate {
        let env = self.clone();
        Arc::new(move || env.reason(stage))
    }
    pub(super) fn downloads(&self) -> PathBuf {
        self.root.join("sd-downloads")
    }
}
pub(super) enum Step {
    Progress,
    Waiting(String),
    Paused(String),
    Failed(String),
}
impl From<StreamError> for Step {
    fn from(error: StreamError) -> Self {
        match error {
            StreamError::Gate(reason) => Self::Paused(reason),
            StreamError::Cancelled => Self::Paused("cancelled".into()),
            StreamError::Other(e) => Self::Failed(e),
        }
    }
}
pub(super) static RUNNING: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
pub(crate) fn worker_running(root: &FsPath) -> bool {
    RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(root)
}
/// Works the unfinished jobs to completion, one worker per data root.
pub(crate) async fn run(env: Env) {
    if !RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(env.root.clone())
    {
        return;
    }
    struct Running(PathBuf);
    impl Drop for Running {
        fn drop(&mut self) {
            RUNNING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.0);
        }
    }
    let _running = Running(env.root.clone());
    let root = env.root.clone();
    while (env.alive)() {
        let Some(job) = load(&root).jobs.into_iter().find(|j| !j.done) else {
            return;
        };
        let now = now_ms();
        if now < job.next_attempt_ms {
            tokio::time::sleep(
                env.poll
                    .min(Duration::from_millis(job.next_attempt_ms - now)),
            )
            .await;
            continue;
        }
        let blocked = env.reason(job.stage).or_else(|| {
            (job.stage != Stage::LeadUp && env.manager.active())
                .then(|| "another SD transfer is running".to_string())
        });
        let step = match blocked {
            Some(reason) => Step::Paused(reason),
            None => match job.stage {
                Stage::List => list_step(&env, &job).await,
                Stage::Launch => launch_step(&env, &job).await,
                Stage::Dataset => dataset_step(&env, &job).await,
                Stage::Attach => attach_step(&env, &job).await,
                Stage::LeadUp => leadup_step(&env, &job).await,
                Stage::Done => {
                    update_job(&root, job.id, |j| j.done = true);
                    Step::Progress
                }
            },
        };
        match step {
            Step::Progress => update_job(&root, job.id, |j| {
                j.retries = 0;
                j.paused_reason = None;
            }),
            Step::Waiting(message) => {
                update_job(&root, job.id, |j| {
                    j.paused_reason = None;
                    j.message = message;
                });
                tokio::time::sleep(env.poll).await;
            }
            Step::Paused(reason) => {
                update_job(&root, job.id, |j| {
                    if j.phase != "paused" || j.paused_reason.as_deref() != Some(reason.as_str()) {
                        j.phase = "paused".into();
                        j.message = format!("paused: {reason}");
                        j.paused_reason = Some(reason);
                    }
                });
                tokio::time::sleep(env.poll).await;
            }
            Step::Failed(error) => {
                let unit = env.backoff_unit_ms;
                update_job(&root, job.id, |j| {
                    j.retries = j.retries.saturating_add(1);
                    let wait = (5 * unit)
                        .saturating_mul(1 << (j.retries - 1).min(8))
                        .min(MAX_BACKOFF_MS * unit / 1000);
                    j.next_attempt_ms = now_ms() + wait;
                    j.phase = "retrying".into();
                    j.paused_reason = None;
                    j.message = format!("{error}; retrying in {} s", wait.div_ceil(1000));
                });
                log::warn!("FC SD collection: {error}");
            }
        }
    }
}
pub(super) async fn list_step(env: &Env, job: &FcJob) -> Step {
    update_job(&env.root, job.id, |j| {
        j.phase = "listing".into();
        j.message = "listing the FC SD card".into();
    });
    let listing = refresh_listing(
        env.manager,
        env.router.clone(),
        Board::FlightComputer,
        env.gate(Stage::List),
    );
    // Only an FC that reports no SD read service gets a bounded try and the
    // notice; without a fresh report (or with the service) failures retry.
    let no_service = (env.service)() == Some(false);
    let listing = if no_service {
        tokio::time::timeout(env.no_service_list_timeout, listing)
            .await
            .unwrap_or_else(|_| Err("no answer on the SD stream".into()))
    } else {
        listing.await
    };
    let listing = match listing {
        Ok(listing) => listing,
        Err(error) if env.reason(Stage::List).is_some() => return Step::Paused(error),
        Err(error) if no_service => {
            let message = format!(
                "FC SD service not available in this FC image ({error}); import the card by hand"
            );
            complete(env, job.id, "unavailable", &message);
            (env.notify)(format!("FC SD collection: {message}."));
            return Step::Progress;
        }
        Err(error) => return Step::Failed(format!("FC SD listing failed: {error}")),
    };
    let Some(file) = choose_launch_file(
        &listing.files,
        job.flight_from_ms,
        job.triggered_at_ms as i64,
    ) else {
        let attempts = job.list_attempts + 1;
        if attempts >= 3 {
            let message = "no irec_LAUNCH file on the FC SD card (listed 3 times)".to_string();
            complete(env, job.id, "unavailable", &message);
            (env.notify)(format!("FC SD collection: {message}."));
            return Step::Progress;
        }
        update_job(&env.root, job.id, |j| j.list_attempts = attempts);
        return Step::Failed("no FC launch file on the card yet".into());
    };
    let now = now_ms();
    update_job(&env.root, job.id, |j| {
        j.launch_file = Some(file.name.clone());
        j.launch_size = file.size;
        j.launch_open = file.open;
        j.open_seen_ms = file.open.then_some(now);
        j.listed_ms = now;
        j.stage = Stage::Launch;
        j.phase = "transferring".into();
        j.message = format!("found {} ({} bytes)", file.name, file.size);
    });
    Step::Progress
}
pub(super) async fn launch_step(env: &Env, job: &FcJob) -> Step {
    let Some(name) = job.launch_file.clone() else {
        update_job(&env.root, job.id, |j| j.stage = Stage::List);
        return Step::Progress;
    };
    let now = now_ms();
    if job.launch_open && now.saturating_sub(job.open_seen_ms.unwrap_or(now)) < OPEN_FILE_WAIT_MS {
        if now.saturating_sub(job.listed_ms) >= 10_000 {
            let listing = refresh_listing(
                env.manager,
                env.router.clone(),
                Board::FlightComputer,
                env.gate(Stage::Launch),
            )
            .await;
            match listing {
                Ok(listing) => {
                    let entry = listing.files.iter().find(|f| f.name == name).cloned();
                    update_job(&env.root, job.id, |j| {
                        j.listed_ms = now;
                        if let Some(f) = entry {
                            j.launch_open = f.open;
                            j.launch_size = f.size;
                        }
                    });
                }
                Err(error) => return Step::Failed(format!("FC SD listing failed: {error}")),
            }
        }
        update_job(&env.root, job.id, |j| j.phase = "waiting".into());
        return Step::Waiting(format!(
            "the FC is still writing {name}; waiting for it to close the file"
        ));
    }
    let (id, cancel) = match env.manager.create_job(Board::FlightComputer, "ROOT", &name) {
        Ok(created) => created,
        Err(error) => return Step::Paused(error),
    };
    update_job(&env.root, job.id, |j| {
        j.manager_job = Some(id);
        j.phase = "transferring".into();
        j.message = format!("collecting {name} over the {} link", env.link.as_str());
    });
    let mut req = TransferRequest::new(
        id,
        Board::FlightComputer,
        0,
        &name,
        env.downloads(),
        env.rate,
    );
    req.attach = false;
    req.profile = profile(env.link);
    req.rate_fn = env.rate_fn.clone();
    req.on_pause = Some(pause_hook(env, job.id));
    let result = transfer(
        env.manager,
        env.router.clone(),
        &req,
        &env.gate(Stage::Launch),
        &cancel,
    )
    .await;
    let crc = req.crc_errors.load(Ordering::Relaxed);
    if result.is_err() {
        env.manager.update(id, |s| {
            if s.phase.is_active() {
                s.phase = Phase::Paused;
                s.message = "paused; resumes automatically".into();
            }
        });
    }
    update_job(&env.root, job.id, |j| j.crc_errors += crc);
    match result {
        Ok(()) => {
            let size = completed_file(&env.downloads(), "FC", "ROOT", &name)
                .and_then(|p| std::fs::metadata(p).ok())
                .map_or(0, |m| m.len());
            update_job(&env.root, job.id, |j| {
                j.stage = if env.igt {
                    Stage::Dataset
                } else {
                    Stage::Attach
                };
                j.downloaded_at_ms = Some(now_ms());
                j.launch_size = size;
                j.phase = if env.igt { "dataset" } else { "attaching" }.into();
                j.message = format!("{name} received ({size} bytes)");
            });
            Step::Progress
        }
        Err(error) => error.into(),
    }
}
/// The committed set (`<sets>/<set>/IGT/*.CSV`) whose files are exactly
/// `files`: the same names (case-insensitive) and SHA-256.
pub(crate) fn match_igt_dataset(files: &[IgtDatasetFile], sets: &FsPath) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut card: Vec<(String, String)> = files
        .iter()
        .map(|f| (f.name.to_ascii_uppercase(), f.sha256.clone()))
        .collect();
    card.sort();
    let mut names: Vec<String> = std::fs::read_dir(sets)
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names.into_iter().find(|set| {
        let Ok(entries) = std::fs::read_dir(sets.join(set).join("IGT")) else {
            return false;
        };
        let mut local: Vec<(String, String)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                igt_dataset_name(&name).then_some(())?;
                Some((
                    name.to_ascii_uppercase(),
                    board_sd::sha256_hex(&e.path()).ok()?,
                ))
            })
            .collect();
        local.sort();
        local == card
    })
}
pub(super) fn describe_dataset(dataset: Option<&IgtDatasetProvenance>) -> String {
    match dataset {
        None => "IGT dataset not recorded".into(),
        Some(d) if d.files.is_empty() => "no IGT dataset on the card".into(),
        Some(d) => {
            let names = d
                .files
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            match &d.matched {
                Some(set) => format!("IGT dataset {set} ({names})"),
                None => format!("IGT dataset ({names}; not a committed set)"),
            }
        }
    }
}
/// Integrated ground test: which `/IGT` replay dataset was on the card, as
/// the FC reports it (FC directory 1: names, sizes, SHA-256; nothing is
/// downloaded). Best effort: an image without the directory, or three
/// failed attempts, attach the launch file without it.
pub(super) async fn dataset_step(env: &Env, job: &FcJob) -> Step {
    update_job(&env.root, job.id, |j| {
        j.phase = "dataset".into();
        j.message = "reading the FC's IGT dataset (names and SHA-256)".into();
    });
    let dataset = match fc_igt_dataset(env.manager, env.router.clone(), env.gate(Stage::Dataset))
        .await
    {
        Ok(Some(files)) => {
            let (sets, lookup) = (env.igt_sets.clone(), files.clone());
            let matched = tokio::task::spawn_blocking(move || match_igt_dataset(&lookup, &sets))
                .await
                .ok()
                .flatten();
            Some(IgtDatasetProvenance { matched, files })
        }
        Ok(None) => None,
        Err(StreamError::Gate(reason)) => return Step::Paused(reason),
        Err(StreamError::Cancelled) => return Step::Paused("cancelled".into()),
        Err(StreamError::Other(error)) => {
            let attempts = job.dataset_attempts + 1;
            update_job(&env.root, job.id, |j| j.dataset_attempts = attempts);
            if attempts < 3 {
                return Step::Failed(format!("FC IGT dataset not read: {error}"));
            }
            log::warn!("FC IGT dataset not recorded after {attempts} attempts: {error}");
            None
        }
    };
    let message = describe_dataset(dataset.as_ref());
    update_job(&env.root, job.id, |j| {
        j.igt_dataset = dataset;
        j.stage = Stage::Attach;
        j.phase = "attaching".into();
        j.message = message;
    });
    Step::Progress
}
pub(super) async fn attach_step(env: &Env, job: &FcJob) -> Step {
    let Some(name) = job.launch_file.clone() else {
        return Step::Failed("no launch file".into());
    };
    let Some(path) = completed_file(&env.downloads(), "FC", "ROOT", &name) else {
        update_job(&env.root, job.id, |j| j.stage = Stage::Launch);
        return Step::Failed("the downloaded FC file is missing; fetching it again".into());
    };
    if env.outbox && !relay::load_outbox(&env.root).iter().any(|e| e.name == name) {
        if let Err(error) = relay::register(
            &env.root,
            &path,
            &name,
            "launch",
            &name,
            job.crc_errors,
            !env.leadup,
        ) {
            return Step::Failed(format!("could not keep {name} for the GS: {error}"));
        }
        (env.notify)(format!(
            "FC SD launch file {name} received by the RRLS, checksums verified; forwarding it to the GS when the link allows."
        ));
    }
    let root = env.root.clone();
    let provenance = board_sd::Provenance {
        source: "network_download".into(),
        link: Some(env.link.as_str().into()),
        relay: None,
        igt_dataset: job.igt_dataset.clone(),
    };
    let (offer_name, offer_path) = (name.clone(), path.clone());
    let outcome = tokio::task::spawn_blocking(move || {
        board_sd::offer_file_with(&root, &offer_path, &offer_name, &provenance)
    })
    .await;
    let outcomes = match outcome {
        Ok(Ok(outcomes)) => outcomes,
        Ok(Err(error)) => return Step::Failed(format!("could not attach {name}: {error}")),
        Err(error) => return Step::Failed(format!("could not attach {name}: {error}")),
    };
    let size = job.launch_size;
    if let Some(folder) = outcomes.iter().find_map(|o| match o {
        board_sd::Outcome::Attached(folder) => Some(folder.clone()),
        _ => None,
    }) {
        let manifest = crate::recording_store::read_manifest(&folder);
        let entry = manifest.as_ref().and_then(|m| {
            m.board_sd
                .iter()
                .find(|e| e.board == "FC" && e.file == name)
                .cloned()
        });
        let capture = folder
            .strip_prefix(&env.root)
            .unwrap_or(&folder)
            .to_string_lossy()
            .into_owned();
        let label = manifest
            .as_ref()
            .map_or_else(|| capture.clone(), |m| m.label.clone());
        let has_lead_up = entry.as_ref().is_some_and(|e| e.lead_up_file.is_some());
        let dataset = if env.igt {
            format!(" ({})", describe_dataset(job.igt_dataset.as_ref()))
        } else {
            String::new()
        };
        (env.notify)(format!(
            "FC SD launch file {name} ({size} bytes) collected over the {} link and attached to the {label} capture{dataset}{}.",
            env.link.as_str(),
            if env.leadup && !has_lead_up {
                "; fetching its 60 s lead-up next"
            } else {
                ""
            }
        ));
        let next_lead_up = env.leadup && !has_lead_up && entry.is_some();
        if let (true, Some(entry)) = (next_lead_up, entry.as_ref()) {
            leadup::enqueue_board(&env.root, "FC", &folder, &name, entry.data_from_ms);
        }
        update_job(&env.root, job.id, |j| {
            j.capture = Some(capture.clone());
            j.sha256 = entry.as_ref().map(|e| e.sha256.clone());
            j.lead_up_rows = entry.as_ref().map_or(0, |e| e.lead_up_rows);
        });
        if next_lead_up {
            update_job(&env.root, job.id, |j| {
                j.stage = Stage::LeadUp;
                j.phase = "lead_up".into();
                j.message = "launch file attached; fetching the 60 s lead-up".into();
            });
        } else {
            if env.outbox {
                relay::resolve_lead_up(&env.root, &name);
            }
            complete(
                env,
                job.id,
                "complete",
                &format!("{name} attached to {label}"),
            );
        }
        return Step::Progress;
    }
    if outcomes.contains(&board_sd::Outcome::Ignored) {
        let message = format!(
            "{name} has no network-UTC rows; kept in sd-downloads/FC/ROOT (import it by hand)"
        );
        complete(env, job.id, "complete", &message);
        (env.notify)(format!("FC SD launch file collected: {message}."));
        return Step::Progress;
    }
    let waited = now_ms().saturating_sub(job.downloaded_at_ms.unwrap_or(0));
    if (env.capture_pending)() || waited < env.capture_wait_ms {
        update_job(&env.root, job.id, |j| j.phase = "waiting_capture".into());
        return Step::Waiting(format!(
            "{name} received; waiting for the flight capture to be saved"
        ));
    }
    let message = format!(
        "{name} received; no capture covers it (kept in sd-downloads/FC/ROOT, attached when one is saved)"
    );
    if env.outbox {
        relay::resolve_lead_up(&env.root, &name);
    }
    complete(env, job.id, "complete", &message);
    (env.notify)(format!("FC SD launch file collected: {message}."));
    Step::Progress
}
