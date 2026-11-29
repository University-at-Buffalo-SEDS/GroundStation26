//! Lead-up step, completion, the periodic tick, status and the stop/resume routes.

use super::*;

pub(super) async fn leadup_step(env: &Env, job: &FcJob) -> Step {
    let Some(name) = job.launch_file.clone() else {
        return Step::Failed("no launch file".into());
    };
    let Some(lead) = leadup::load_board(&env.root, "FC")
        .into_iter()
        .find(|j| j.launch_file == name)
    else {
        complete(
            env,
            job.id,
            "complete",
            "launch file attached (no lead-up job)",
        );
        return Step::Progress;
    };
    if !lead.done {
        update_job(&env.root, job.id, |j| {
            j.phase = "lead_up".into();
            j.message = format!("lead-up: {}", lead.message);
        });
        let params = leadup::Params {
            rate: env.rate,
            whole_file_bytes: 0,
            bytes_per_ms: FC_PAD_BYTES_PER_MS,
            profile: profile(env.link),
        };
        if let Err(error) = leadup::step_with(
            env.manager,
            &env.root,
            env.router.clone(),
            &lead,
            &env.gate(Stage::LeadUp),
            params,
        )
        .await
        {
            return error.into();
        }
    }
    let lead = leadup::load_board(&env.root, "FC")
        .into_iter()
        .find(|j| j.launch_file == name)
        .unwrap_or_default();
    if !lead.done {
        return Step::Waiting(format!("lead-up: {}", lead.message));
    }
    let rows = job
        .capture
        .as_ref()
        .and_then(|c| crate::recording_store::read_manifest(&env.root.join(c)))
        .and_then(|m| {
            m.board_sd
                .into_iter()
                .find(|e| e.board == "FC" && e.file == name)
        })
        .map_or(0, |e| e.lead_up_rows);
    update_job(&env.root, job.id, |j| j.lead_up_rows = rows);
    if env.outbox {
        let lead_name = format!(
            "{}.leadup.csv",
            name.trim_end_matches(".csv").trim_end_matches(".CSV")
        );
        let lead_path = job.capture.as_ref().map(|c| {
            env.root
                .join(c)
                .join(board_sd::BOARD_SD_DIR)
                .join("FC")
                .join(&lead_name)
        });
        if let Some(path) = lead_path.filter(|p| p.exists())
            && let Err(error) =
                relay::register(&env.root, &path, &lead_name, "lead_up", &name, 0, true)
        {
            return Step::Failed(format!("could not keep the lead-up for the GS: {error}"));
        }
        relay::resolve_lead_up(&env.root, &name);
    }
    let message = format!("{name} attached; lead-up {}", lead.message);
    complete(env, job.id, "complete", &message);
    (env.notify)(format!("FC SD collection complete: {message}."));
    Step::Progress
}
/// Shows a pause of the open transfer in the job (the stream stays open).
pub(super) fn pause_hook(env: &Env, id: u64) -> PauseHook {
    let root = env.root.clone();
    let manager = env.manager;
    Arc::new(move |reason: Option<&str>| {
        update_job(&root, id, |j| match reason {
            Some(reason) => {
                j.phase = "paused".into();
                j.message = format!("paused: {reason}");
                j.paused_reason = Some(reason.into());
            }
            None => {
                j.phase = "transferring".into();
                j.message = "transferring".into();
                j.paused_reason = None;
            }
        });
        if let Some(job) = load(&root)
            .jobs
            .iter()
            .find(|j| j.id == id)
            .and_then(|j| j.manager_job)
        {
            manager.update(job, |s| {
                s.message = reason.map_or_else(|| "transferring".into(), |r| format!("paused: {r}"))
            });
        }
    })
}
pub(super) fn complete(env: &Env, id: u64, phase: &str, message: &str) {
    update_job(&env.root, id, |j| {
        j.done = true;
        j.stage = Stage::Done;
        j.phase = phase.into();
        j.message = message.into();
        j.paused_reason = None;
        j.completed_at_ms = Some(now_ms());
    });
}
// -------------------------------------------------------------- production

pub(super) fn production_env(state: &Arc<AppState>, root: &FsPath, router: Arc<Router>) -> Env {
    let link = link(state);
    let weak = Arc::downgrade(state);
    let pause_root = root.to_path_buf();
    let pause: PauseFn = Arc::new(move |stage| {
        let Some(state) = weak.upgrade() else {
            return Some("ground station stopped".into());
        };
        if state.shutdown_requested.load(Ordering::Acquire) {
            return Some("ground station is shutting down".into());
        }
        if !state.recording_store.settings().fc_sd_auto_collect {
            return Some("automatic FC SD collection is turned off (administrator setting)".into());
        }
        if let Some(reason) = station_gate(&state) {
            return Some(reason);
        }
        if launch_fetch_owed() {
            return Some("the DAQ launch file fetch goes first".into());
        }
        if stage == Stage::LeadUp {
            if MANAGER.active() {
                return Some("another SD transfer is running".into());
            }
            if leadup::transferring(&pause_root) {
                return Some("the DAQ lead-up fetch goes first".into());
            }
        }
        if let Some(reason) = SIGNALS.reason(now_ms()) {
            return Some(reason);
        }
        if crate::rrls::is_rrls() {
            // A standby RRLS keeps its radio silent; it fetches only while it
            // owns the AV bay, and only over a clean link.
            let quality = crate::comms::link_quality::snapshot();
            let hears = state
                .network_health
                .lock()
                .ok()
                .and_then(|t| t.connected_for("FC", Instant::now()))
                .is_some();
            let metrics = relay::PathMetrics {
                gs_direct_age_ms: None,
                rrls_online: true,
                rrls_hears_av_bay: hears,
                rrls_good: quality.good_frames_last_minute,
                rrls_crc: quality.crc_failures_last_minute,
                rrls_can_transmit: crate::rrls::takeover_active(),
                ..Default::default()
            };
            if let (relay::Path::Direct, why) = relay::choose_path(&metrics) {
                return Some(format!("RRLS does not fetch now: {why}"));
            }
        } else if relay::rrls_holds_launch(&pause_root) {
            return Some("the RRLS holds the FC launch file; it is forwarded from there".into());
        }
        if link == Link::Radio {
            return radio_reason();
        }
        None
    });
    let rate_fn: Option<RateFn> = (link == Link::Radio).then(|| {
        let adaptive = Mutex::new(AdaptiveRate::new(rate(link), radio_ceiling()));
        let weak = Arc::downgrade(state);
        Arc::new(move |losses: u32| {
            let now = now_ms();
            let landed = weak.upgrade().is_some_and(|s| {
                s.fc_phase
                    .snapshot()
                    .is_some_and(|o| matches!(o.phase, FlightState::Landed | FlightState::Recovery))
            });
            let budget = crate::telemetry_task::radio_tx_budget_diagnostics();
            let queue_quiet = budget.as_ref().is_none_or(|b| {
                b["pending_bytes"].as_u64().unwrap_or(0) < 512
                    && b["parked_frames"].as_u64().unwrap_or(0) == 0
            });
            let calm = landed && SIGNALS.calm(now) && radio_reason().is_none() && queue_quiet;
            adaptive
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .update(now, calm, losses)
        }) as RateFn
    });
    let captures = Arc::downgrade(state);
    let notifier = Arc::downgrade(state);
    let health = Arc::downgrade(state);
    let alive = Arc::downgrade(state);
    Env {
        manager: &MANAGER,
        router,
        root: root.to_path_buf(),
        link,
        rate: rate(link),
        leadup: state.recording_store.settings().fc_sd_leadup,
        pause,
        capture_pending: Arc::new(move || {
            captures.upgrade().is_some_and(|s| {
                s.recording_store.briefs().iter().any(|b| {
                    matches!(
                        b.kind,
                        crate::recording_store::EventKind::Launch
                            | crate::recording_store::EventKind::Hitl
                            | crate::recording_store::EventKind::GroundTest
                    )
                })
            })
        }),
        notify: Arc::new(move |message| {
            if let Some(state) = notifier.upgrade() {
                log::info!("{message}");
                state.add_notification_with_persistence(message, true);
            }
        }),
        alive: Arc::new(move || {
            alive
                .upgrade()
                .is_some_and(|s| !s.shutdown_requested.load(Ordering::Acquire))
        }),
        rate_fn,
        poll: Duration::from_secs(1),
        backoff_unit_ms: 1000,
        capture_wait_ms: 120_000,
        igt: crate::runtime_mode::is_igt(),
        igt_sets: crate::firmware_sim_mode::igt_data_dir(),
        service: Arc::new(move || {
            health
                .upgrade()
                .and_then(|s| crate::igt::fc_sd::service(&s))
        }),
        no_service_list_timeout: Duration::from_secs(30),
        outbox: crate::rrls::is_rrls(),
    }
}
pub(super) fn flight_from(state: &AppState) -> Option<i64> {
    state
        .recording_store
        .briefs()
        .iter()
        .filter(|b| {
            matches!(
                b.kind,
                crate::recording_store::EventKind::Launch
                    | crate::recording_store::EventKind::Hitl
                    | crate::recording_store::EventKind::GroundTest
            )
        })
        .map(|b| b.event_start_ms)
        .min()
}
/// Once a second from the capture task: confirm the trigger and keep a
/// worker running while a job is unfinished (also after a restart).
pub(crate) fn tick(state: &Arc<AppState>, root: &FsPath) {
    let settings = state.recording_store.settings();
    if evaluate_at(
        root,
        settings.fc_sd_auto_collect,
        flight_from(state),
        link(state),
        now_ms(),
    )
    .is_some()
    {
        state.add_temporary_notification(
            "FC landed: collecting its SD launch file in the background (lowest priority).",
        );
    }
    let Some(router) = state.topology_router.get().cloned() else {
        return;
    };
    let settings_leadup = settings.fc_sd_leadup;
    if crate::rrls::is_rrls() {
        static SERVING: AtomicBool = AtomicBool::new(false);
        if !SERVING.swap(true, Ordering::AcqRel)
            && let Err(error) = relay::serve(&router, root.to_path_buf(), None)
        {
            log::warn!("RRLS FC SD relay outbox not served: {error}");
            SERVING.store(false, Ordering::Release);
        }
    } else if router.resolve_hostname(relay::RRLS_HOST).is_some() {
        relay::spawn_pull_loop(state, root, router.clone());
    }
    let store = load(root);
    let power = relay::power_off_for(store.jobs.last(), settings_leadup, &relay::load_state(root));
    if power.ready
        && let Some(job) = store.jobs.last()
        && store.power_off_notified != Some(job.id)
    {
        modify(root, |s| s.power_off_notified = Some(job.id));
        state.add_notification_with_persistence(format!("{}.", power.message), true);
    }
    if worker_running(root) || !store.jobs.iter().any(|j| !j.done) {
        return;
    }
    tokio::spawn(run(production_env(state, root, router)));
}
/// The production pull environment (shares the direct path's pause rules).
pub(crate) fn pull_env(
    state: &Arc<AppState>,
    root: &FsPath,
    router: Arc<Router>,
) -> relay::PullEnv {
    let env = production_env(state, root, router.clone());
    relay::PullEnv {
        manager: env.manager,
        router,
        root: root.to_path_buf(),
        rate: env.rate,
        rate_fn: env.rate_fn.clone(),
        gate: {
            let env = env.clone();
            Arc::new(move || {
                env.reason(Stage::Launch)
                    .filter(|r| !r.starts_with("the RRLS holds"))
            })
        },
        notify: env.notify.clone(),
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub enabled: bool,
    pub lead_up_enabled: bool,
    pub stopped: bool,
    pub stopped_by: Option<String>,
    pub link: Link,
    pub rate_bytes_per_sec: u64,
    pub active: Option<ActiveStatus>,
    pub jobs: Vec<FcJob>,
    /// "AV bay can be powered off" readiness (GS or RRLS verified copy).
    pub power_off: relay::PowerOff,
    /// RRLS -> GS forward progress: (file, bytes done, total), message.
    pub forward: Option<(String, u64, u64)>,
    pub forward_message: String,
    /// Files waiting in the RRLS outbox (as last listed).
    pub rrls_outbox: Vec<relay::OutboxEntry>,
}
#[derive(Debug, Clone, Serialize)]
pub struct ActiveStatus {
    pub id: u64,
    pub state: String,
    pub file: Option<String>,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub bytes_per_second: u64,
    pub paused_reason: Option<String>,
    pub eta_seconds: Option<u64>,
    pub link: String,
    pub crc_errors: u64,
    pub message: String,
}
pub(crate) fn status_at(
    root: &FsPath,
    manager: &Manager,
    enabled: bool,
    lead_up_enabled: bool,
    link: Link,
) -> Status {
    let store = load(root);
    let rate = rate(link);
    let active = store.jobs.iter().rev().find(|j| !j.done).map(|job| {
        let live = job
            .manager_job
            .and_then(|id| manager.get(id))
            .filter(|s| s.phase.is_active());
        let (mut done, mut total) = (0, job.launch_size);
        let mut measured = 0;
        if let Some(name) = &job.launch_file {
            let (fin, part) = local_paths(
                &root.join("sd-downloads"),
                Board::FlightComputer,
                "ROOT",
                name,
            );
            done = std::fs::metadata(&part)
                .or_else(|_| std::fs::metadata(&fin))
                .map_or(0, |m| m.len());
        }
        if job.stage == Stage::LeadUp
            && let Some(lead) = job.launch_file.as_ref().and_then(|n| {
                leadup::load_board(root, "FC")
                    .into_iter()
                    .find(|l| &l.launch_file == n)
            })
        {
            done = lead.fetched;
            total = ((lead.to_ms - lead.from_ms).max(0) as u64) * FC_PAD_BYTES_PER_MS;
        }
        if let Some(live) = &live {
            done = live.bytes_done;
            total = live.total_bytes.max(total);
            measured = live.bytes_per_second;
        }
        let paused = job.paused_reason.clone();
        // `rate` counts DATA bytes; SDX carries about 5 CSV bytes per DATA
        // byte, so that is the estimate until a rate is measured.
        let eta = (paused.is_none() && total > done)
            .then(|| (total - done) / if measured > 0 { measured } else { rate * 5 }.max(1));
        ActiveStatus {
            id: job.id,
            state: job.phase.clone(),
            file: job.launch_file.clone(),
            bytes_done: done,
            total_bytes: total,
            bytes_per_second: measured,
            paused_reason: paused,
            eta_seconds: eta,
            link: job.link.clone(),
            crc_errors: job.crc_errors + live.map_or(0, |l| l.crc_errors),
            message: job.message.clone(),
        }
    });
    let relay_state = relay::load_state(root);
    let power_off = relay::power_off_for(store.jobs.last(), lead_up_enabled, &relay_state);
    Status {
        enabled,
        lead_up_enabled,
        stopped: store.stopped,
        stopped_by: store.stopped_by,
        link,
        rate_bytes_per_sec: rate,
        active,
        jobs: store.jobs.into_iter().rev().take(5).collect(),
        power_off,
        forward: relay_state.forwarding,
        forward_message: relay_state.message,
        rrls_outbox: if crate::rrls::is_rrls() {
            relay::load_outbox(root)
        } else {
            relay_state.rrls_outbox
        },
    }
}
pub(crate) fn status(state: &AppState) -> Status {
    let settings = state.recording_store.settings();
    status_at(
        &crate::recording_export::directory(state),
        &MANAGER,
        settings.fc_sd_auto_collect,
        settings.fc_sd_leadup,
        link(state),
    )
}
pub(crate) async fn status_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    Json(status(&state)).into_response()
}
pub(super) async fn set_stop_route(
    state: Arc<AppState>,
    headers: HeaderMap,
    stopped: bool,
) -> Response {
    if let Err(e) = command_principal(&state, &headers).await {
        return e;
    }
    let who = crate::web::authorize_headers(&state, &headers, Permission::SendCommands)
        .await
        .ok()
        .and_then(|p| p.username.clone());
    let root = crate::recording_export::directory(&state);
    set_stopped(&root, stopped, who.clone());
    log::warn!(
        "FC SD collection {} by {}",
        if stopped { "stopped" } else { "resumed" },
        who.as_deref().unwrap_or("?")
    );
    Json(status(&state)).into_response()
}
pub(crate) async fn stop_route(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    set_stop_route(state, headers, true).await
}
pub(crate) async fn resume_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    set_stop_route(state, headers, false).await
}
