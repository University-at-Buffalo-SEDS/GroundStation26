//! One live progress display for a whole download run.
//!
//! Every tile (or buildings chunk) the run plans is counted up front, so the
//! overall bar covers every zoom level and, when `download_map.py` passes
//! `MAP_PROGRESS_PLAN`, every phase (imagery, terrain, buildings). It only ever
//! grows: tiles already in the bundle count as done from the start, fetched
//! tiles add to it as they commit, and it never resets between levels. The
//! current level's bar sits underneath as secondary detail, followed by the
//! rate, bytes written, skipped/failed/retrying counts, route and disk space.
//!
//! ETAs are based on what is left to fetch: skipped tiles cost nothing, the
//! per-unit time comes from tiles actually fetched in this run, and phases not
//! yet started use the rate measured for the same unit earlier (or, for
//! buildings chunks, a conservative default).
//!
//! On a terminal the display redraws in place a few times a second; otherwise
//! (CI, logs, pipes) it prints one plain line with the same numbers every
//! `MAP_PROGRESS_INTERVAL_S` seconds (default 15) and at each level's end.
//! Ctrl-C asks the run to stop admitting work, lets the batches in flight
//! commit and clears the display; a second Ctrl-C exits at once (committed
//! data is always kept: every batch is its own SQLite transaction).
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde_json::Value;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Seconds per buildings chunk before any has been measured: the 1.5 s gap
/// between Overpass requests plus a typical few-second reply.
pub(crate) const DEFAULT_CHUNK_SECONDS: f64 = 6.0;
const TICK: Duration = Duration::from_millis(250);
const DEFAULT_PLAIN_INTERVAL: Duration = Duration::from_secs(15);

// ------------------------------------------------------------ global counters

/// Counters the fetch loops update without threading a handle through every
/// call (one run per process).
#[derive(Default)]
pub(crate) struct Counters {
    downloaded: AtomicU64,
    written: AtomicU64,
    retrying: AtomicU64,
    retries: AtomicU64,
    failed: AtomicU64,
    route: AtomicU8,
    direct: Mutex<DirectStatus>,
    /// The server answering now (the buildings' active Overpass host).
    source: Mutex<String>,
}

/// The direct interface and, while its requests are paused, why and until when.
#[derive(Default)]
struct DirectStatus {
    interface: Option<String>,
    paused: Option<(String, Instant)>,
}

pub(crate) fn counters() -> &'static Counters {
    static COUNTERS: OnceLock<Counters> = OnceLock::new();
    COUNTERS.get_or_init(Counters::default)
}

impl Counters {
    pub(crate) fn add_downloaded(&self, bytes: usize) {
        self.downloaded.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub(crate) fn add_written(&self, bytes: usize) {
        self.written.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    /// A tile is waiting out a retry backoff; drop the guard when it resumes.
    pub(crate) fn retrying(&self) -> RetryGuard {
        self.retrying.fetch_add(1, Ordering::Relaxed);
        self.retries.fetch_add(1, Ordering::Relaxed);
        RetryGuard
    }
    pub(crate) fn add_failed(&self, n: u64) {
        self.failed.fetch_add(n, Ordering::Relaxed);
    }
    pub(crate) fn set_route(&self, route: crate::network::Route) {
        let code = match route {
            crate::network::Route::Normal => 1,
            crate::network::Route::Direct => 2,
            crate::network::Route::NormalFallback => 3,
        };
        self.route.store(code, Ordering::Relaxed);
    }
    pub(crate) fn set_direct_interface(&self, interface: &str) {
        self.direct.lock().unwrap().interface = Some(interface.to_owned());
    }
    pub(crate) fn clear_direct_interface(&self) {
        *self.direct.lock().unwrap() = DirectStatus::default();
    }
    /// Direct requests paused (reason, until) or running again (None).
    pub(crate) fn set_direct_pause(&self, paused: Option<(String, Instant)>) {
        self.direct.lock().unwrap().paused = paused;
    }
    /// The server the phase is asking now (empty: not shown).
    pub(crate) fn set_source(&self, source: &str) {
        *self.source.lock().unwrap() = source.to_owned();
    }
    fn route_label(&self) -> String {
        let route = match self.route.load(Ordering::Relaxed) {
            1 => "normal",
            2 => "direct",
            3 => "fallback",
            _ => "-",
        };
        let direct = self.direct.lock().unwrap();
        let Some(interface) = &direct.interface else {
            return route.to_owned();
        };
        match &direct.paused {
            Some((reason, until)) => format!(
                "direct via {interface}: {reason}, retrying in {} s",
                until.saturating_duration_since(Instant::now()).as_secs()
            ),
            None if route == "fallback" => format!("normal (fallback from {interface})"),
            None => format!("direct via {interface}"),
        }
    }
}

pub(crate) struct RetryGuard;
impl Drop for RetryGuard {
    fn drop(&mut self) {
        counters().retrying.fetch_sub(1, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------ stop (Ctrl-C)

/// A stop request that async waiters can await.
pub(crate) struct StopFlag {
    flag: AtomicBool,
    notify: Notify,
}

impl StopFlag {
    pub(crate) fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
    pub(crate) fn requested(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
    pub(crate) fn request(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }
    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.requested() {
                return;
            }
            notified.await;
        }
    }
}

fn stop_flag() -> &'static StopFlag {
    static STOP: OnceLock<StopFlag> = OnceLock::new();
    STOP.get_or_init(StopFlag::new)
}

pub(crate) fn stop_requested() -> bool {
    stop_flag().requested()
}

pub(crate) fn request_stop() {
    stop_flag().request();
}

/// Resolves once the operator asked the run to stop.
pub(crate) async fn stopped() {
    stop_flag().wait().await
}

/// The error a level returns when the operator stopped the run.
#[derive(Debug)]
pub(crate) struct Stopped;
impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped by Ctrl-C; committed data is kept, run again to resume")
    }
}
impl std::error::Error for Stopped {}

// ------------------------------------------------------------ the run plan

/// One phase of a `download_map.py` run, as the wrapper planned it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PhasePlan {
    pub name: String,
    pub unit: String,
    pub planned: u64,
    pub pending: u64,
    /// Measured by the wrapper for a completed phase.
    pub seconds_per_unit: Option<f64>,
}

/// `MAP_PROGRESS_PLAN`: the phases of the whole run and which one this is.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunPlan {
    pub index: usize,
    pub phases: Vec<PhasePlan>,
}

impl RunPlan {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let doc: Value = serde_json::from_str(raw).ok()?;
        let index = usize::try_from(doc.get("index")?.as_u64()?).ok()?;
        let phases = doc
            .get("phases")?
            .as_array()?
            .iter()
            .map(|p| {
                Some(PhasePlan {
                    name: p.get("name")?.as_str()?.to_owned(),
                    unit: p.get("unit")?.as_str()?.to_owned(),
                    planned: p.get("planned")?.as_u64()?,
                    pending: p.get("pending")?.as_u64()?,
                    seconds_per_unit: p
                        .get("seconds_per_unit")
                        .and_then(Value::as_f64)
                        .filter(|s| s.is_finite() && *s >= 0.0),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        (index < phases.len()).then_some(Self { index, phases })
    }

    fn from_env() -> Option<Self> {
        Self::parse(&std::env::var("MAP_PROGRESS_PLAN").ok()?)
    }
}

/// What the other phases contribute to the overall bar.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Overall {
    /// 1-based phase number and phase count for the label.
    pub phase: (usize, usize),
    /// Units of the other phases (all of them, done or not).
    pub other_total: u64,
    /// Units of the other phases already done: earlier phases completely,
    /// later phases' tiles already present.
    pub other_done: u64,
    /// Later phases' remaining work: (unit, pending, measured seconds per unit).
    pub later: Vec<(String, u64, Option<f64>)>,
    /// Seconds per unit measured in earlier phases, by unit.
    pub measured: Vec<(String, f64)>,
}

impl Overall {
    pub(crate) fn from_plan(plan: Option<&RunPlan>) -> Self {
        let Some(plan) = plan else {
            return Self {
                phase: (1, 1),
                ..Self::default()
            };
        };
        let mut out = Self {
            phase: (plan.index + 1, plan.phases.len()),
            ..Self::default()
        };
        for (i, p) in plan.phases.iter().enumerate() {
            if i == plan.index {
                continue;
            }
            out.other_total += p.planned;
            if i < plan.index {
                out.other_done += p.planned;
                if let Some(s) = p.seconds_per_unit {
                    out.measured.push((p.unit.clone(), s));
                }
            } else {
                out.other_done += p.planned.saturating_sub(p.pending);
                out.later
                    .push((p.unit.clone(), p.pending.min(p.planned), p.seconds_per_unit));
            }
        }
        out
    }
}

// ------------------------------------------------------------ accounting

/// A level (zoom or buildings chunk set) of the current phase.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Level {
    pub label: String,
    pub planned: u64,
    /// Not yet in the bundle when the run started (planned - pending were skipped).
    pub pending: u64,
}

/// A consistent copy of the counters; everything shown derives from it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub phase: String,
    pub unit: String,
    pub overall: Overall,
    pub levels: Vec<Level>,
    pub current: usize,
    /// Units fetched (or confirmed unavailable) per level so far.
    pub fetched: Vec<u64>,
    pub failed: u64,
    pub retrying: u64,
    pub downloaded: u64,
    pub written: u64,
    pub elapsed_s: f64,
    pub route: String,
    /// The server the phase is asking now (empty for tile phases).
    pub source: String,
    pub disk_free: Option<u64>,
    pub reserve: u64,
}

impl Snapshot {
    pub(crate) fn phase_planned(&self) -> u64 {
        self.levels.iter().map(|l| l.planned).sum()
    }
    pub(crate) fn skipped(&self) -> u64 {
        self.levels
            .iter()
            .map(|l| l.planned.saturating_sub(l.pending))
            .sum()
    }
    fn phase_fetched(&self) -> u64 {
        self.fetched.iter().sum()
    }
    pub(crate) fn overall_total(&self) -> u64 {
        self.overall.other_total + self.phase_planned()
    }
    pub(crate) fn overall_done(&self) -> u64 {
        (self.overall.other_done + self.skipped() + self.phase_fetched()).min(self.overall_total())
    }
    pub(crate) fn level_done_total(&self) -> (u64, u64) {
        match self.levels.get(self.current) {
            Some(l) => {
                let fetched = self.fetched.get(self.current).copied().unwrap_or(0);
                (
                    (l.planned.saturating_sub(l.pending) + fetched).min(l.planned),
                    l.planned,
                )
            }
            None => (0, 0),
        }
    }
    /// Seconds per fetched unit in this phase, once something was fetched.
    pub(crate) fn seconds_per_unit(&self) -> Option<f64> {
        let fetched = self.phase_fetched();
        (fetched > 0 && self.elapsed_s > 0.0).then(|| self.elapsed_s / fetched as f64)
    }
    fn phase_remaining(&self) -> u64 {
        let pending: u64 = self.levels.iter().map(|l| l.pending).sum();
        pending.saturating_sub(self.phase_fetched() + self.failed)
    }
    pub(crate) fn level_eta_s(&self) -> Option<f64> {
        let l = self.levels.get(self.current)?;
        let fetched = self.fetched.get(self.current).copied().unwrap_or(0);
        let remaining = l.pending.saturating_sub(fetched);
        if remaining == 0 {
            return Some(0.0);
        }
        Some(remaining as f64 * self.seconds_per_unit()?)
    }
    /// Seconds for a unit kind: measured here, else measured in an earlier
    /// phase, else (chunks only) the default.
    fn unit_seconds(&self, unit: &str, own: Option<f64>) -> Option<f64> {
        own.or_else(|| {
            (unit == self.unit)
                .then(|| self.seconds_per_unit())
                .flatten()
        })
        .or_else(|| {
            self.overall
                .measured
                .iter()
                .rev()
                .find(|(u, _)| u == unit)
                .map(|(_, s)| *s)
        })
        .or_else(|| (unit == "chunks").then_some(DEFAULT_CHUNK_SECONDS))
    }
    pub(crate) fn overall_eta_s(&self) -> Option<f64> {
        let mut seconds = 0.0;
        let here = self.phase_remaining();
        if here > 0 {
            seconds += here as f64 * self.unit_seconds(&self.unit, None)?;
        }
        for (unit, pending, own) in &self.overall.later {
            if *pending > 0 {
                seconds += *pending as f64 * self.unit_seconds(unit, *own)?;
            }
        }
        Some(seconds)
    }
    pub(crate) fn rate(&self) -> f64 {
        if self.elapsed_s > 0.0 {
            self.phase_fetched() as f64 / self.elapsed_s
        } else {
            0.0
        }
    }
    pub(crate) fn mib_per_s(&self) -> f64 {
        if self.elapsed_s > 0.0 {
            self.downloaded as f64 / self.elapsed_s / MIB
        } else {
            0.0
        }
    }
}

const MIB: f64 = 1024.0 * 1024.0;

pub(crate) fn eta_text(seconds: Option<f64>) -> String {
    match seconds {
        Some(s) if s.is_finite() && (0.0..=366.0 * 86400.0).contains(&s) => {
            let s = s.ceil() as u64;
            format!("{}h{:02}m{:02}s", s / 3600, (s / 60) % 60, s % 60)
        }
        _ => "--".to_owned(),
    }
}

pub(crate) fn bytes_text(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * MIB {
        format!("{:.1} GiB", b / (1024.0 * MIB))
    } else {
        format!("{:.1} MiB", b / MIB)
    }
}

/// 12345 -> "12,345".
pub(crate) fn count_text(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn percent(done: u64, total: u64) -> f64 {
    if total == 0 {
        100.0
    } else {
        done as f64 * 100.0 / total as f64
    }
}

impl Snapshot {
    pub(crate) fn overall_text(&self) -> String {
        let (done, total) = (self.overall_done(), self.overall_total());
        format!(
            "{}/{} {:5.1}%  ETA {}",
            count_text(done),
            count_text(total),
            percent(done, total),
            eta_text(self.overall_eta_s()),
        )
    }
    pub(crate) fn level_label(&self) -> String {
        self.levels
            .get(self.current)
            .map(|l| l.label.clone())
            .unwrap_or_default()
    }
    /// "2/3 terrain z12": phase number, phase and level.
    pub(crate) fn phase_label(&self) -> String {
        format!(
            "{}/{} {} {}",
            self.overall.phase.0,
            self.overall.phase.1,
            self.phase,
            self.level_label()
        )
    }
    pub(crate) fn level_text(&self) -> String {
        let (done, total) = self.level_done_total();
        format!(
            "{}/{} {:5.1}%  ETA {}",
            count_text(done),
            count_text(total),
            percent(done, total),
            eta_text(self.level_eta_s())
        )
    }
    pub(crate) fn stats_text(&self) -> String {
        format!(
            "{:.1} {}/s  {:.2} MiB/s  written {}  skipped {}  failed {}  retrying {}",
            self.rate(),
            self.unit,
            self.mib_per_s(),
            bytes_text(self.written),
            count_text(self.skipped()),
            count_text(self.failed),
            count_text(self.retrying)
        )
    }
    pub(crate) fn route_text(&self) -> String {
        let disk = match self.disk_free {
            Some(free) => format!(
                "{} free (reserve {})",
                bytes_text(free),
                bytes_text(self.reserve)
            ),
            None => format!("free space unknown (reserve {})", bytes_text(self.reserve)),
        };
        let source = match self.source.as_str() {
            "" => String::new(),
            s => format!("  source {s}"),
        };
        format!("route {}{source}  disk {disk}", self.route)
    }
    /// The non-terminal line: the same numbers, overall first.
    pub(crate) fn plain_line(&self) -> String {
        format!(
            "progress: overall {} | {} {} | {} | {}",
            self.overall_text(),
            self.phase_label(),
            self.level_text(),
            self.stats_text(),
            self.route_text()
        )
    }
}

// ------------------------------------------------------------ the live display

fn active() -> &'static Mutex<Option<MultiProgress>> {
    static ACTIVE: OnceLock<Mutex<Option<MultiProgress>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// Prints a message line to stderr above the live display (if one is drawn),
/// so log lines from anywhere never tear the bars.
pub(crate) fn log_line(line: impl AsRef<str>) {
    if crate::events::log(false, line.as_ref()) {
        return;
    }
    match active().lock().unwrap().as_ref() {
        Some(multi) => {
            let _ = multi.println(line.as_ref());
        }
        None => eprintln!("{}", line.as_ref()),
    }
}

struct Inner {
    phase: String,
    unit: String,
    overall: Overall,
    levels: Mutex<Vec<Level>>,
    fetched: Mutex<Vec<u64>>,
    current: AtomicUsize,
    failed: AtomicU64,
    base: Baseline,
    start: Instant,
    disk: Option<PathBuf>,
    reserve: u64,
    disk_free: Mutex<Option<u64>>,
}

/// Global counters at phase start, so a snapshot shows this phase only.
#[derive(Default)]
struct Baseline {
    downloaded: u64,
    written: u64,
}

/// What the phase plans to do.
pub(crate) struct Phase {
    pub name: &'static str,
    pub unit: &'static str,
    pub levels: Vec<Level>,
    /// Directory whose free space is shown against the reserve.
    pub disk: Option<PathBuf>,
    pub reserve: u64,
}

pub(crate) struct Progress {
    inner: Arc<Inner>,
    multi: Option<MultiProgress>,
    level_bar: Option<ProgressBar>,
    done: Arc<AtomicBool>,
    ticker: Option<tokio::task::JoinHandle<()>>,
}

fn bar(template: &str) -> ProgressBar {
    let pb = ProgressBar::new(1);
    pb.set_style(
        ProgressStyle::with_template(template)
            .expect("valid progress template")
            .progress_chars("=> "),
    );
    pb
}

impl Progress {
    /// Starts the display (a terminal) or periodic plain lines (otherwise).
    pub(crate) fn start(phase: Phase) -> Self {
        let tty =
            std::io::stdout().is_terminal() && std::env::var_os("MAP_PROGRESS_PLAIN").is_none();
        Self::start_with(phase, tty, RunPlan::from_env().as_ref())
    }

    pub(crate) fn start_with(phase: Phase, tty: bool, plan: Option<&RunPlan>) -> Self {
        let c = counters();
        let fetched = vec![0; phase.levels.len()];
        let inner = Arc::new(Inner {
            phase: phase.name.to_owned(),
            unit: phase.unit.to_owned(),
            overall: Overall::from_plan(plan),
            levels: Mutex::new(phase.levels),
            fetched: Mutex::new(fetched),
            current: AtomicUsize::new(0),
            failed: AtomicU64::new(0),
            base: Baseline {
                downloaded: c.downloaded.load(Ordering::Relaxed),
                written: c.written.load(Ordering::Relaxed),
            },
            start: Instant::now(),
            disk_free: Mutex::new(phase.disk.as_deref().and_then(crate::storage::free_bytes)),
            disk: phase.disk,
            reserve: phase.reserve,
        });
        let done = Arc::new(AtomicBool::new(false));
        let (multi, bars) = if tty {
            let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stdout_with_hz(4));
            let overall = multi.add(bar("{prefix:<15} [{bar:28.green/blue}] {wide_msg}"));
            overall.set_prefix("overall");
            let level = multi.add(bar("{prefix:<15} [{bar:28.cyan/blue}] {wide_msg}"));
            let stats = multi.add(bar("  {wide_msg}"));
            let route = multi.add(bar("  {wide_msg}"));
            *active().lock().unwrap() = Some(multi.clone());
            (Some(multi), Some([overall, level, stats, route]))
        } else {
            (None, None)
        };
        let level_bar = bars.as_ref().map(|b| b[1].clone());
        let ticker = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let inner = inner.clone();
            let done = done.clone();
            handle.spawn(async move {
                let interval = std::env::var("MAP_PROGRESS_INTERVAL_S")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|s| *s > 0)
                    .map(Duration::from_secs)
                    .unwrap_or(DEFAULT_PLAIN_INTERVAL);
                let mut last_plain = Instant::now();
                let mut last_disk = Instant::now();
                while !done.load(Ordering::Relaxed) {
                    if last_disk.elapsed() >= Duration::from_secs(2) {
                        let free = inner.disk.as_deref().and_then(crate::storage::free_bytes);
                        *inner.disk_free.lock().unwrap() = free;
                        last_disk = Instant::now();
                    }
                    let snap = snapshot(&inner);
                    if crate::events::enabled() {
                        crate::events::emit(&crate::session::protocol::Event::Progress(
                            (&snap).into(),
                        ));
                        tokio::time::sleep(TICK).await;
                        continue;
                    }
                    match &bars {
                        Some(bars) => draw(bars, &snap),
                        None if last_plain.elapsed() >= interval => {
                            println!("{}", snap.plain_line());
                            last_plain = Instant::now();
                        }
                        None => {}
                    }
                    tokio::time::sleep(TICK).await;
                }
                if let Some(bars) = &bars {
                    draw(bars, &snapshot(&inner));
                }
                if crate::events::enabled() {
                    crate::events::emit(&crate::session::protocol::Event::Progress(
                        (&snapshot(&inner)).into(),
                    ));
                }
            })
        });
        Self {
            inner,
            multi,
            level_bar,
            done,
            ticker,
        }
    }

    /// The current level's bar, for printing log lines above the display.
    pub(crate) fn bar(&self) -> Option<&ProgressBar> {
        self.level_bar.as_ref()
    }

    pub(crate) fn println(&self, line: impl AsRef<str>) {
        if crate::events::log(false, line.as_ref()) {
            return;
        }
        match &self.multi {
            Some(multi) => {
                let _ = multi.println(line.as_ref());
            }
            None => println!("{}", line.as_ref()),
        }
    }

    pub(crate) fn begin_level(&self, index: usize) {
        self.inner.current.store(index, Ordering::Relaxed);
    }

    /// One unit of the current level fetched (or confirmed unavailable).
    pub(crate) fn unit_done(&self) {
        let i = self.inner.current.load(Ordering::Relaxed);
        if let Some(n) = self.inner.fetched.lock().unwrap().get_mut(i) {
            *n += 1;
        }
    }

    /// Units that will not complete this run (exhausted or permanent).
    pub(crate) fn failed(&self, n: u64) {
        self.inner.failed.fetch_add(n, Ordering::Relaxed);
        counters().add_failed(n);
    }

    /// More work appeared in the current level (a buildings chunk split).
    pub(crate) fn add_pending(&self, n: u64) {
        let i = self.inner.current.load(Ordering::Relaxed);
        if let Some(l) = self.inner.levels.lock().unwrap().get_mut(i) {
            l.planned += n;
            l.pending += n;
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        snapshot(&self.inner)
    }

    /// Prints the plain summary of the current level (non-terminal output).
    pub(crate) fn level_finished(&self) {
        if self.multi.is_none() && !crate::events::enabled() {
            println!("{}", self.snapshot().plain_line());
        }
    }

    /// Stops the display and leaves the terminal clean; returns the last numbers.
    pub(crate) async fn finish(mut self) -> Snapshot {
        self.done.store(true, Ordering::Relaxed);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.await;
        }
        if let Some(multi) = &self.multi {
            active().lock().unwrap().take();
            let _ = multi.clear();
        }
        self.snapshot()
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(multi) = &self.multi {
            active().lock().unwrap().take();
            let _ = multi.clear();
        }
    }
}

fn snapshot(inner: &Inner) -> Snapshot {
    let c = counters();
    Snapshot {
        phase: inner.phase.clone(),
        unit: inner.unit.clone(),
        overall: inner.overall.clone(),
        levels: inner.levels.lock().unwrap().clone(),
        current: inner.current.load(Ordering::Relaxed),
        fetched: inner.fetched.lock().unwrap().clone(),
        failed: inner.failed.load(Ordering::Relaxed),
        retrying: c.retrying.load(Ordering::Relaxed),
        downloaded: c
            .downloaded
            .load(Ordering::Relaxed)
            .saturating_sub(inner.base.downloaded),
        written: c
            .written
            .load(Ordering::Relaxed)
            .saturating_sub(inner.base.written),
        elapsed_s: inner.start.elapsed().as_secs_f64(),
        route: c.route_label(),
        source: c.source.lock().unwrap().clone(),
        disk_free: *inner.disk_free.lock().unwrap(),
        reserve: inner.reserve,
    }
}

fn draw(bars: &[ProgressBar; 4], snap: &Snapshot) {
    let [overall, level, stats, route] = bars;
    overall.set_length(snap.overall_total().max(1));
    overall.set_position(snap.overall_done());
    overall.set_message(snap.overall_text());
    let (done, total) = snap.level_done_total();
    level.set_prefix(snap.phase_label());
    level.set_length(total.max(1));
    level.set_position(done);
    level.set_message(snap.level_text());
    stats.set_message(snap.stats_text());
    route.set_message(snap.route_text());
}

/// Installs the Ctrl-C handler: the first press stops admitting work and lets
/// committed batches finish; the second exits immediately.
pub(crate) fn install_ctrl_c() {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        request_stop();
        log_line("Stopping: finishing the tiles in flight and committing them (Ctrl-C again to quit now).");
        if tokio::signal::ctrl_c().await.is_ok() {
            if let Some(multi) = active().lock().unwrap().take() {
                let _ = multi.clear();
            }
            eprintln!("\nStopped. Every committed batch is kept; run again to resume.");
            std::process::exit(130);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level(label: &str, planned: u64, pending: u64) -> Level {
        Level {
            label: label.into(),
            planned,
            pending,
        }
    }

    fn snap(levels: Vec<Level>, fetched: Vec<u64>, elapsed_s: f64, overall: Overall) -> Snapshot {
        Snapshot {
            phase: "imagery".into(),
            unit: "tiles".into(),
            overall,
            current: 0,
            fetched,
            levels,
            failed: 0,
            retrying: 0,
            downloaded: 0,
            written: 0,
            elapsed_s,
            route: "-".into(),
            source: String::new(),
            disk_free: None,
            reserve: 0,
        }
    }

    #[test]
    fn overall_spans_every_level_and_skipped_tiles_count_as_done_up_front() {
        let s = snap(
            vec![level("z0", 1, 0), level("z1", 4, 4), level("z2", 16, 10)],
            vec![0, 0, 0],
            0.0,
            Overall::default(),
        );
        assert_eq!(s.overall_total(), 21);
        assert_eq!(s.skipped(), 7);
        assert_eq!(s.overall_done(), 7);
        assert_eq!(s.level_done_total(), (1, 1));
        // Nothing fetched yet: no rate, so no ETA rather than a made-up one.
        assert_eq!(s.overall_eta_s(), None);
        assert_eq!(eta_text(s.overall_eta_s()), "--");
    }

    #[test]
    fn eta_counts_only_the_tiles_left_to_fetch() {
        // 10 fetched in 5 s: 0.5 s per tile. 4 + 10 pending, 10 done.
        let mut s = snap(
            vec![level("z1", 4, 4), level("z2", 16, 10)],
            vec![4, 6],
            5.0,
            Overall::default(),
        );
        s.current = 1;
        assert_eq!(s.seconds_per_unit(), Some(0.5));
        assert_eq!(s.level_done_total(), (12, 16));
        assert_eq!(s.level_eta_s(), Some(2.0));
        assert_eq!(s.overall_eta_s(), Some(2.0));
        assert_eq!(s.overall_done(), 16);
        // A failed tile is no longer remaining work.
        s.failed = 2;
        assert_eq!(s.overall_eta_s(), Some(1.0));
        assert_eq!(eta_text(Some(3725.2)), "1h02m06s");
    }

    #[test]
    fn the_overall_bar_never_resets_between_levels() {
        let mut s = snap(
            vec![level("z0", 2, 2), level("z1", 8, 8)],
            vec![2, 0],
            1.0,
            Overall::default(),
        );
        let after_first = s.overall_done();
        s.current = 1;
        assert_eq!(s.overall_done(), after_first);
        assert_eq!(s.level_done_total(), (0, 8));
        s.fetched[1] = 3;
        assert!(s.overall_done() > after_first);
    }

    fn plan(index: usize) -> RunPlan {
        RunPlan {
            index,
            phases: vec![
                PhasePlan {
                    name: "imagery".into(),
                    unit: "tiles".into(),
                    planned: 100,
                    pending: 40,
                    seconds_per_unit: Some(0.1),
                },
                PhasePlan {
                    name: "terrain".into(),
                    unit: "tiles".into(),
                    planned: 50,
                    pending: 50,
                    seconds_per_unit: None,
                },
                PhasePlan {
                    name: "buildings".into(),
                    unit: "chunks".into(),
                    planned: 10,
                    pending: 3,
                    seconds_per_unit: None,
                },
            ],
        }
    }

    #[test]
    fn the_wrapper_plan_parses_and_rejects_nonsense() {
        let raw = r#"{"index":1,"phases":[{"name":"imagery","unit":"tiles","planned":100,"pending":40,"seconds_per_unit":0.1},{"name":"terrain","unit":"tiles","planned":50,"pending":50,"seconds_per_unit":null},{"name":"buildings","unit":"chunks","planned":10,"pending":3}]}"#;
        assert_eq!(RunPlan::parse(raw), Some(plan(1)));
        assert_eq!(RunPlan::parse(r#"{"index":3,"phases":[]}"#), None);
        assert_eq!(RunPlan::parse("not json"), None);
    }

    #[test]
    fn overall_covers_every_phase_with_earlier_phases_done_and_later_presence_counted() {
        let p = plan(1);
        let overall = Overall::from_plan(Some(&p));
        assert_eq!(overall.phase, (2, 3));
        assert_eq!(overall.other_total, 110);
        // Imagery done (100) + buildings already present (7).
        assert_eq!(overall.other_done, 107);
        // Terrain itself: 50 planned, 20 present, 10 fetched in 2 s.
        let s = Snapshot {
            phase: "terrain".into(),
            ..snap(vec![level("z7", 50, 30)], vec![10], 2.0, overall)
        };
        assert_eq!(s.overall_total(), 160);
        assert_eq!(s.overall_done(), 107 + 20 + 10);
        // 20 terrain tiles at the measured 0.2 s, then 3 chunks at the default.
        let eta = s.overall_eta_s().unwrap();
        assert!(
            (eta - (20.0 * 0.2 + 3.0 * DEFAULT_CHUNK_SECONDS)).abs() < 1e-9,
            "{eta}"
        );
    }

    #[test]
    fn later_tile_phases_use_the_rate_measured_earlier() {
        let mut p = plan(0);
        p.phases[2].pending = 0;
        let overall = Overall::from_plan(Some(&p));
        // Imagery has fetched nothing yet: unknown, never a guess.
        let s = snap(vec![level("z0", 100, 40)], vec![0], 0.0, overall.clone());
        assert_eq!(s.overall_eta_s(), None);
        // 10 imagery tiles in 1 s: terrain borrows the 0.1 s per tile.
        let s = snap(vec![level("z0", 100, 40)], vec![10], 1.0, overall);
        assert!((s.overall_eta_s().unwrap() - (30.0 * 0.1 + 50.0 * 0.1)).abs() < 1e-9);
        // A buildings phase after a measured imagery phase does not borrow the tile rate.
        let p = plan(2);
        let overall = Overall::from_plan(Some(&p));
        assert_eq!(overall.measured, vec![("tiles".to_string(), 0.1)]);
        let s = Snapshot {
            unit: "chunks".into(),
            ..snap(vec![level("chunks", 10, 3)], vec![0], 0.0, overall)
        };
        assert_eq!(s.overall_eta_s(), Some(3.0 * DEFAULT_CHUNK_SECONDS));
    }

    #[test]
    fn text_is_compact_and_plain_lines_carry_the_overall_numbers() {
        let mut s = snap(
            vec![level("z12", 2400, 1200)],
            vec![4],
            2.0,
            Overall {
                phase: (1, 3),
                ..Overall::default()
            },
        );
        s.downloaded = 3 * 1024 * 1024;
        s.written = 3 * 1024 * 1024;
        s.disk_free = Some(5 * 1024 * 1024 * 1024);
        s.reserve = 2048 * 1024 * 1024;
        s.route = "direct via eth1".into();
        let line = s.plain_line();
        assert!(
            line.starts_with(
                "progress: overall 1,204/2,400  50.2%  ETA 0h09m58s | 1/3 imagery z12 1,204/2,400 "
            ),
            "{line}"
        );
        assert!(line.contains("2.0 tiles/s"), "{line}");
        assert!(line.contains("1.50 MiB/s"), "{line}");
        assert!(line.contains("written 3.0 MiB"), "{line}");
        assert!(line.contains("skipped 1,200"), "{line}");
        assert!(line.contains("route direct via eth1"), "{line}");
        assert!(
            line.contains("disk 5.0 GiB free (reserve 2.0 GiB)"),
            "{line}"
        );
        assert_eq!(count_text(0), "0");
        assert_eq!(count_text(999), "999");
        assert_eq!(count_text(1_000), "1,000");
        assert_eq!(count_text(52_118_000), "52,118,000");
    }

    #[test]
    fn route_shows_the_interface_and_why_direct_is_paused() {
        let c = Counters::default();
        c.set_route(crate::network::Route::Direct);
        assert_eq!(c.route_label(), "direct");
        c.set_direct_interface("eth1");
        assert_eq!(c.route_label(), "direct via eth1");
        c.set_direct_pause(Some((
            "connect timeout".into(),
            Instant::now() + Duration::from_secs(30),
        )));
        let label = c.route_label();
        assert!(
            label.starts_with("direct via eth1: connect timeout, retrying in "),
            "{label}"
        );
        c.set_direct_pause(None);
        c.set_route(crate::network::Route::NormalFallback);
        assert_eq!(c.route_label(), "normal (fallback from eth1)");
    }

    #[tokio::test]
    async fn live_counters_feed_the_snapshot_and_splits_add_work() {
        let progress = Progress::start_with(
            Phase {
                name: "buildings",
                unit: "chunks",
                levels: vec![level("z12", 4, 2)],
                disk: None,
                reserve: 0,
            },
            false,
            None,
        );
        progress.unit_done();
        progress.add_pending(4);
        let s = progress.snapshot();
        assert_eq!(s.level_done_total(), (3, 8));
        assert_eq!(s.overall_total(), 8);
        progress.failed(1);
        let s = progress.finish().await;
        assert_eq!(s.failed, 1);
        assert_eq!(s.phase_remaining(), 4);
    }

    #[tokio::test]
    async fn a_stop_request_wakes_waiters() {
        // A private flag: the global one would stop concurrently running tests.
        let flag = Arc::new(StopFlag::new());
        let waiter = tokio::spawn({
            let flag = flag.clone();
            async move { flag.wait().await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!flag.requested());
        flag.request();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .unwrap()
            .unwrap();
        // An already requested stop resolves at once.
        tokio::time::timeout(Duration::from_secs(1), flag.wait())
            .await
            .unwrap();
    }
}
