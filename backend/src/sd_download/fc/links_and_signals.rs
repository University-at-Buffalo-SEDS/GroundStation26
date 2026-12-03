//! Link rates, adaptive radio pacing, launch-file choice and flight signals.

use super::*;

/// The FC Landed report must hold this long before the fetch starts.
pub(crate) const LANDED_CONFIRM_MS: u64 = 5_000;
/// Recovery GPS counts as degraded once it was arriving and then stopped
/// for this long...
pub(super) const GPS_GAP_MS: u64 = 3_000;
/// ...until it has been silent this long (then the GPS source itself is gone
/// and waiting for it would only stall the collection).
pub(super) const GPS_GONE_MS: u64 = 60_000;
/// The FC closes its launch file about 5 s after Landed (`sd_conclude`); an
/// open file is waited for at most this long, then fetched as it is.
pub(super) const OPEN_FILE_WAIT_MS: u64 = 120_000;
pub(super) const MAX_BACKOFF_MS: u64 = 60_000;
pub(super) const JOBS_FILE: &str = "jobs.json";
/// DATA bytes per second (SDX-encoded, headers included; about 6x as many
/// CSV bytes on an FC launch file).
pub(super) const RADIO_DEFAULT_BPS: u64 = 768;
pub(super) const WIRED_DEFAULT_BPS: u64 = 64 * 1024;
/// FC rows per millisecond on the pad (FC docs section 7.5: ~65 KB/s).
pub(super) const FC_PAD_BYTES_PER_MS: u64 = 65;
/// How the station reaches the FC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// The AV-bay RFD radio (shared with recovery GPS and commands).
    Radio,
    /// Bench, umbilical, USB or CAN: no radio in the path.
    Wired,
}
impl Link {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Radio => "radio",
            Self::Wired => "wired",
        }
    }
}
/// The FC link. `GS_FC_SD_LINK=radio|wired` overrides. Otherwise the radio
/// is assumed whenever the AV-bay link is an RFD modem (raw-UART serial or a
/// configured RFD profile), unless the FC has been heard only on the
/// umbilical side. Without an RFD modem the FC is reached by wire.
pub(crate) fn link(state: &AppState) -> Link {
    match std::env::var("GS_FC_SD_LINK")
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("radio") => return Link::Radio,
        Some("wired") => return Link::Wired,
        _ => {}
    }
    if crate::comms::rfd_profile::active().is_none() {
        return Link::Wired;
    }
    let sides = state
        .network_health
        .lock()
        .map(|t| t.sides("FC"))
        .unwrap_or(None);
    match sides {
        Some((false, true)) => Link::Wired,
        _ => Link::Radio,
    }
}
pub(super) fn env_rate(name: &str, default: u64, range: std::ops::RangeInclusive<u64>) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| range.contains(v))
        .unwrap_or(default)
}
/// DATA message size and window for the link.
pub(crate) fn profile(link: Link) -> Profile {
    match link {
        Link::Radio => Profile::RADIO,
        Link::Wired => Profile::FC_WIRED,
    }
}
/// Starting DATA bytes per second for the link (the env names are kept from
/// protocol v1, where they counted CSV bytes).
pub(crate) fn rate(link: Link) -> u64 {
    match link {
        Link::Radio => env_rate(
            "GS_FC_SD_RADIO_MAX_BYTES_PER_SEC",
            RADIO_DEFAULT_BPS,
            64..=65_536,
        ),
        Link::Wired => env_rate(
            "GS_FC_SD_WIRED_MAX_BYTES_PER_SEC",
            WIRED_DEFAULT_BPS,
            512..=262_144,
        ),
    }
}
/// Radio ceiling for the adaptive rate (DATA B/s). The RF board's radio
/// turn (691 B per 200 ms of UART bytes, ~3.4 KB/s for all AV-bay egress)
/// carries ~1.5 KB/s of telemetry. A 460-byte DATA message goes out as three
/// 192-byte frames, about 1.35 wire bytes per DATA byte down (measured by
/// `wire_bytes_per_payload_byte_on_an_instant_link`), so the 768 B/s start
/// uses ~1.0 KB/s of the turn and the 1280 B/s ceiling ~1.73 KB/s: with
/// telemetry that is ~3.2 KB/s, about 6 % below the turn. The rate also rises
/// only while the GS radio queue stays nearly empty, and halves on any gap.
pub(crate) fn radio_ceiling() -> u64 {
    env_rate("GS_FC_SD_RADIO_CEILING_BYTES_PER_SEC", 1280, 64..=4096).max(rate(Link::Radio))
}
/// Adaptive radio rate (AIMD): starts at the base rate, rises by `STEP`
/// every `STEP_MS` while recovery traffic is light (no yield reason and no
/// command for [`CALM_AFTER_COMMAND_MS`]) up to the ceiling, halves on a gap
/// or a bad block (not below [`MIN_RATE`]), and drops back to at most the
/// base at once on any yield trigger. The same rule serves the direct and
/// the RRLS path.
#[derive(Debug, Clone)]
pub(crate) struct AdaptiveRate {
    pub base: u64,
    pub ceiling: u64,
    pub(super) current: u64,
    pub(super) calm_since: Option<u64>,
    pub(super) last_step: u64,
}
pub(crate) const CALM_AFTER_COMMAND_MS: u64 = 30_000;
pub(super) const STEP: u64 = 128;
pub(super) const STEP_MS: u64 = 2_000;
/// The halving stops here (DATA B/s): one 460-byte message every ~2 s.
pub(crate) const MIN_RATE: u64 = 256;
impl AdaptiveRate {
    pub(crate) fn new(base: u64, ceiling: u64) -> Self {
        Self {
            base,
            ceiling: ceiling.max(base),
            current: base,
            calm_since: None,
            last_step: 0,
        }
    }
    /// `calm`: Landed/Recovery, no yield reason, no recent command, GPS
    /// fresh, the radio queue (nearly) empty. `losses`: gaps or bad blocks
    /// seen since the last call.
    pub(crate) fn update(&mut self, now: u64, calm: bool, losses: u32) -> u64 {
        if losses > 0 {
            self.current = (self.current / 2).max(MIN_RATE.min(self.base));
            self.calm_since = Some(now);
            self.last_step = now;
            return self.current;
        }
        if !calm {
            self.current = self.current.min(self.base);
            self.calm_since = None;
            return self.current;
        }
        let since = *self.calm_since.get_or_insert(now);
        if now.saturating_sub(since) >= STEP_MS && now.saturating_sub(self.last_step) >= STEP_MS {
            self.current = (self.current + STEP).min(self.ceiling);
            self.last_step = now;
        }
        self.current
    }
}
impl Signals {
    /// No command for [`CALM_AFTER_COMMAND_MS`] and GPS not degraded.
    pub(crate) fn calm(&self, now: u64) -> bool {
        let last = self.last_command_ms.load(Ordering::Acquire);
        (last == 0 || now.saturating_sub(last) >= CALM_AFTER_COMMAND_MS)
            && self.gps_degraded(now).is_none()
    }
}
/// `<time>` of `irec-<time>-<nnn>.csv` / `irec_LAUNCH-<time>-<nnn>.csv` when it
/// is network UTC seconds (the FC uses boot uptime ms before UTC is known).
pub(crate) fn name_utc_seconds(name: &str) -> Option<i64> {
    let stem = name.rsplit_once('.')?.0;
    let mut parts = stem.rsplitn(3, '-');
    let _nnn = parts.next()?;
    let time = parts.next()?.parse::<i64>().ok()?;
    parts.next()?;
    (1_500_000_000..=4_000_000_000)
        .contains(&time)
        .then_some(time)
}
pub(super) fn name_sequence(name: &str) -> u32 {
    name.rsplit_once('.')
        .and_then(|(stem, _)| stem.rsplit_once('-'))
        .and_then(|(_, n)| n.parse().ok())
        .unwrap_or(0)
}
/// The FC launch file of this flight: among `irec_LAUNCH*` files, those dated
/// (by name) between 15 min before the flight capture began and 1 min after
/// the trigger, newest first; without a dated match, the newest dated launch
/// file, else the last one the card lists.
pub(crate) fn choose_launch_file(
    files: &[RemoteFile],
    flight_from_ms: Option<i64>,
    triggered_ms: i64,
) -> Option<RemoteFile> {
    let launch: Vec<(usize, &RemoteFile)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| board_sd::classify_name(&f.name) == Some(("FC", true)))
        .collect();
    let key = |(i, f): &(usize, &RemoteFile)| {
        (
            name_utc_seconds(&f.name).unwrap_or(-1),
            name_sequence(&f.name),
            *i,
        )
    };
    let from_s = flight_from_ms.unwrap_or(triggered_ms - 3 * 3_600_000) / 1000 - 15 * 60;
    let to_s = triggered_ms / 1000 + 60;
    let in_flight = launch
        .iter()
        .filter(|(_, f)| name_utc_seconds(&f.name).is_some_and(|s| s >= from_s && s <= to_s))
        .max_by_key(|e| key(e));
    in_flight
        .or_else(|| {
            launch
                .iter()
                .filter(|(_, f)| name_utc_seconds(&f.name).is_some())
                .max_by_key(|e| key(e))
        })
        .or_else(|| launch.last())
        .map(|(_, f)| (*f).clone())
}
// ------------------------------------------------------------ pause signals

/// Command traffic and recovery GPS arrivals, for the pause rules.
pub(crate) struct Signals {
    pub(super) last_command_ms: AtomicU64,
    pub(super) gps: Mutex<VecDeque<u64>>,
    pub(super) quiet_ms: u64,
}
impl Signals {
    pub(crate) const fn new(quiet_ms: u64) -> Self {
        Self {
            last_command_ms: AtomicU64::new(0),
            gps: Mutex::new(VecDeque::new()),
            quiet_ms,
        }
    }
    pub(crate) fn note_command(&self, now: u64) {
        self.last_command_ms.store(now, Ordering::Release);
    }
    pub(crate) fn note_gps(&self, now: u64) {
        let mut gps = self.gps.lock().unwrap_or_else(|e| e.into_inner());
        gps.push_back(now);
        while gps.len() > 4 {
            gps.pop_front();
        }
    }
    pub(crate) fn command_quiet(&self, now: u64) -> Option<String> {
        let last = self.last_command_ms.load(Ordering::Acquire);
        (last != 0 && now.saturating_sub(last) < self.quiet_ms)
            .then(|| "commands were sent recently".into())
    }
    /// Recovery GPS was arriving (3 fixes within 30 s) and has now been
    /// silent for more than 3 s (but less than a minute).
    pub(crate) fn gps_degraded(&self, now: u64) -> Option<String> {
        let gps = self.gps.lock().unwrap_or_else(|e| e.into_inner());
        let last = *gps.back()?;
        let arriving = gps.len() >= 3 && last - gps[gps.len() - 3] <= 30_000;
        let gap = now.saturating_sub(last);
        (arriving && gap > GPS_GAP_MS && gap < GPS_GONE_MS)
            .then(|| format!("recovery GPS has been silent for {} s", gap / 1000))
    }
    pub(crate) fn reason(&self, now: u64) -> Option<String> {
        self.command_quiet(now).or_else(|| self.gps_degraded(now))
    }
}
/// Production signals: commands from `telemetry_task::commands`, GPS from
/// every decoded `GPS_DATA` (RF board, or the FC in Recovery).
pub(crate) static SIGNALS: Signals = Signals::new(leadup::QUIET_AFTER_COMMAND.as_millis() as u64);
/// Called for every decoded `GPS_DATA` row.
pub(crate) fn note_gps() {
    SIGNALS.note_gps(now_ms());
}
/// AV-bay radio congestion or a poor link (radio only), checked once a second.
pub(super) fn radio_reason() -> Option<String> {
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, reason)) = cache.as_ref()
        && at.elapsed() < Duration::from_secs(1)
    {
        return reason.clone();
    }
    let quality = crate::comms::link_quality::snapshot();
    let budget = crate::telemetry_task::radio_tx_budget_diagnostics();
    let pending = budget
        .as_ref()
        .and_then(|b| b["pending_bytes"].as_u64())
        .unwrap_or(0);
    let parked = budget
        .as_ref()
        .and_then(|b| b["parked_frames"].as_u64())
        .unwrap_or(0);
    let reason = radio_decision(
        quality.good_frames_last_minute,
        quality.crc_failures_last_minute,
        pending,
        parked,
    );
    *cache = Some((Instant::now(), reason.clone()));
    reason
}
/// Pure radio rule: poor = at least 10 CRC rejects and 20 % of frames in the
/// last minute; congested = 1.5 KB queued for the radio or 4 parked frames.
pub(crate) fn radio_decision(
    good: u64,
    crc: u64,
    pending_bytes: u64,
    parked_frames: u64,
) -> Option<String> {
    if crc >= 10 && crc * 100 >= (good + crc) * 20 {
        return Some(format!(
            "radio link poor ({crc} of {} frames rejected in the last minute)",
            good + crc
        ));
    }
    if pending_bytes >= 1536 || parked_frames >= 4 {
        return Some("radio link congested".into());
    }
    None
}
// ------------------------------------------------------------------ trigger

/// FC Landed confirmation from the FC's own state reports.
#[derive(Debug, Default, Clone)]
pub(crate) struct Trigger {
    pub(super) last: Option<FlightState>,
    pub(super) landed_since: Option<u64>,
    /// An in-flight phase (or Armed) was seen: a new flight re-arms the job.
    pub(super) saw_flight: bool,
}
impl Trigger {
    pub(crate) fn observe(&mut self, phase: FlightState, now: u64) {
        use FlightState as F;
        match phase {
            F::Landed => {
                if self.last != Some(F::Landed) {
                    self.landed_since = Some(now);
                }
            }
            _ => self.landed_since = None,
        }
        if phase == F::Armed || phase.is_in_flight() || phase == F::Launch {
            self.saw_flight = true;
        }
        self.last = Some(phase);
    }
    /// `recovery` or `landed_confirmed` once the trigger holds.
    pub(crate) fn poll(&self, now: u64) -> Option<&'static str> {
        match (self.last, self.landed_since) {
            (Some(FlightState::Recovery), _) => Some("recovery"),
            (Some(FlightState::Landed), Some(since))
                if now.saturating_sub(since) >= LANDED_CONFIRM_MS =>
            {
                Some("landed_confirmed")
            }
            _ => None,
        }
    }
}
pub(super) static TRIGGERS: LazyLock<Mutex<HashMap<PathBuf, Trigger>>> =
    LazyLock::new(Default::default);
pub(crate) fn observe_at(root: &FsPath, phase: FlightState, now: u64) {
    TRIGGERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(root.to_path_buf())
        .or_default()
        .observe(phase, now);
}
/// Every FC state report (`fc_phase::observe`), detailed phase as recorded.
pub(crate) fn observe_phase(state: &AppState, phase: FlightState) {
    observe_at(&crate::recording_export::directory(state), phase, now_ms());
}
// --------------------------------------------------------------- job store

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    List,
    Launch,
    /// Integrated ground test: the `/IGT` dataset's names and SHA-256.
    Dataset,
    Attach,
    LeadUp,
    Done,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FcJob {
    pub id: u64,
    /// `landed_confirmed` or `recovery`.
    pub trigger: String,
    pub triggered_at_ms: u64,
    /// Start of the flight capture open at the trigger (launch file choice).
    pub flight_from_ms: Option<i64>,
    pub stage: Stage,
    /// waiting, paused, listing, transferring, dataset, attaching, waiting_capture,
    /// lead_up, retrying, complete, unavailable.
    pub phase: String,
    pub message: String,
    pub paused_reason: Option<String>,
    pub launch_file: Option<String>,
    pub launch_size: u64,
    pub launch_open: bool,
    pub open_seen_ms: Option<u64>,
    pub listed_ms: u64,
    pub list_attempts: u32,
    pub manager_job: Option<u64>,
    pub crc_errors: u64,
    pub link: String,
    pub retries: u32,
    pub next_attempt_ms: u64,
    pub downloaded_at_ms: Option<u64>,
    pub sha256: Option<String>,
    pub capture: Option<String>,
    pub lead_up_rows: u64,
    /// Integrated ground test: the card's `/IGT` replay dataset.
    pub igt_dataset: Option<IgtDatasetProvenance>,
    pub dataset_attempts: u32,
    pub done: bool,
    pub completed_at_ms: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FcState {
    /// A Landed/Recovery trigger may create a job (cleared when it does,
    /// set again when the FC reports a new flight).
    pub armed: bool,
    /// Operator stop: persists until resumed.
    pub stopped: bool,
    pub stopped_by: Option<String>,
    pub next_id: u64,
    pub jobs: Vec<FcJob>,
    /// The job whose "AV bay can be powered off" notice was given.
    pub power_off_notified: Option<u64>,
}
impl Default for FcState {
    fn default() -> Self {
        Self {
            armed: true,
            stopped: false,
            stopped_by: None,
            next_id: 1,
            jobs: Vec::new(),
            power_off_notified: None,
        }
    }
}
/// GS: the RRLS forwarded this flight's launch file (SHA-256 verified): the
/// direct job is done; a lead-up the RRLS cut follows through the relay.
pub(crate) fn relay_received(root: &FsPath, name: &str, sha: &str, capture: Option<&str>) {
    modify(root, |s| {
        let Some(job) = s
            .jobs
            .iter_mut()
            .rev()
            .find(|j| !j.done && j.launch_file.as_deref().is_none_or(|n| n == name))
        else {
            return;
        };
        job.launch_file = Some(name.into());
        job.sha256 = Some(sha.into());
        job.capture = capture.map(Into::into);
        job.done = true;
        job.stage = Stage::Done;
        job.phase = "complete".into();
        job.paused_reason = None;
        job.message = format!("{name} received through the RRLS (SHA-256 verified)");
        job.completed_at_ms = Some(now_ms());
    });
}
pub(super) static STORE_LOCK: Mutex<()> = Mutex::new(());
pub(super) fn store_dir(root: &FsPath) -> PathBuf {
    root.join("sd-downloads").join("FC")
}
pub(crate) fn load(root: &FsPath) -> FcState {
    std::fs::read(store_dir(root).join(JOBS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
pub(super) fn save(root: &FsPath, state: &FcState) {
    let dir = store_dir(root);
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(JOBS_FILE);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_vec_pretty(state).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}
pub(super) fn modify<T>(root: &FsPath, apply: impl FnOnce(&mut FcState) -> T) -> T {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load(root);
    let before = state.clone();
    let out = apply(&mut state);
    if state != before {
        save(root, &state);
    }
    out
}
pub(super) fn update_job(root: &FsPath, id: u64, apply: impl FnOnce(&mut FcJob)) {
    modify(root, |s| {
        if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
            apply(job);
        }
    });
}
/// In-memory operator stop per data root (mirrors the persisted flag so the
/// transfer gate can poll it every 100 ms without reading the file).
pub(super) fn stop_flag(root: &FsPath) -> Arc<AtomicBool> {
    static FLAGS: LazyLock<Mutex<HashMap<PathBuf, Arc<AtomicBool>>>> =
        LazyLock::new(Default::default);
    FLAGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(root.to_path_buf())
        .or_insert_with(|| Arc::new(AtomicBool::new(load(root).stopped)))
        .clone()
}
pub(crate) fn set_stopped(root: &FsPath, stopped: bool, by: Option<String>) -> FcState {
    stop_flag(root).store(stopped, Ordering::Release);
    modify(root, |s| {
        s.stopped = stopped;
        s.stopped_by = if stopped { by } else { None };
        s.clone()
    })
}
/// An FC launch file is still owed (the DAQ lead-up yields to it).
pub(crate) fn launch_file_owed(root: &FsPath) -> bool {
    let state = load(root);
    !state.stopped
        && state
            .jobs
            .iter()
            .any(|j| !j.done && matches!(j.stage, Stage::List | Stage::Launch))
}
