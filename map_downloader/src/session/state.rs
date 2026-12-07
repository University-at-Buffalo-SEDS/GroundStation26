//! The terminal UI's state machine: everything the screen shows and every
//! decision a key or a worker event leads to. It does no I/O; it returns
//! Effects (start a worker, send it a command, exit) for crate::session::app,
//! which keeps it testable without a terminal or child processes.
use super::protocol::{
    Action, AskEvent, Command, Event, FailureEvent, ProgressSnap, RouteChoice, ScanSnap,
};
use super::settings::{DEFS, Kind, Scope, Settings, Value};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value as Json;
use std::collections::{HashSet, VecDeque};

/// Seconds per buildings chunk before one is measured (crate::progress).
pub(crate) const DEFAULT_CHUNK_SECONDS: f64 = crate::progress::DEFAULT_CHUNK_SECONDS;
/// Seconds per tile used only to weight the overall bar before a tile rate is
/// measured (never shown as an ETA).
pub(crate) const WEIGHT_TILE_SECONDS: f64 = 0.05;
const LOG_CAP: usize = 2000;

pub(crate) const PHASE_NAMES: [&str; 3] = ["imagery", "terrain", "buildings"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Waiting,
    Running,
    Done,
    /// Finished with skipped items.
    Incomplete,
    Failed(i32),
    Stopped,
    /// Layer switched off.
    Off,
}

impl Status {
    fn finished(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Incomplete | Self::Failed(_) | Self::Stopped | Self::Off
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Phase {
    pub name: String,
    pub unit: String,
    pub planned: u64,
    /// Not yet saved when the phase started (or when planned).
    pub pending: u64,
    pub fetched: u64,
    pub failed: u64,
    pub elapsed_s: f64,
    pub status: Status,
    pub snap: Option<ProgressSnap>,
    pub planned_known: bool,
}

impl Phase {
    pub(crate) fn new(name: &str, on: bool) -> Self {
        Self {
            name: name.to_owned(),
            unit: if name == "buildings" {
                "chunks"
            } else {
                "tiles"
            }
            .to_owned(),
            planned: 0,
            pending: 0,
            fetched: 0,
            failed: 0,
            elapsed_s: 0.0,
            status: if on { Status::Waiting } else { Status::Off },
            snap: None,
            planned_known: false,
        }
    }

    fn apply(&mut self, s: &ProgressSnap) {
        self.unit = s.unit.clone();
        self.planned = s.planned();
        self.pending = s.pending();
        self.fetched = s.fetched();
        self.failed = s.failed;
        self.elapsed_s = s.elapsed_s;
        self.planned_known = true;
        self.snap = Some(s.clone());
    }

    /// Saved units: already there at the start plus fetched this run.
    pub(crate) fn done_units(&self) -> u64 {
        (self.planned.saturating_sub(self.pending) + self.fetched).min(self.planned)
    }

    /// Units still to fetch this run.
    pub(crate) fn remaining(&self) -> u64 {
        if matches!(self.status, Status::Done) {
            return 0;
        }
        self.pending.saturating_sub(self.fetched + self.failed)
    }

    /// Seconds per unit this phase measured itself.
    pub(crate) fn own_seconds_per_unit(&self) -> Option<f64> {
        (self.fetched > 0 && self.elapsed_s > 0.0).then(|| self.elapsed_s / self.fetched as f64)
    }

    /// Share of this run's work for the phase that is behind it.
    fn processed(&self) -> f64 {
        if self.status == Status::Done || self.pending == 0 {
            return 1.0;
        }
        ((self.fetched + self.failed) as f64 / self.pending as f64).min(1.0)
    }
}

/// Seconds per unit for phase `i`: its own measured rate; else a rate
/// measured by another phase of the same unit (never across units); else,
/// for buildings chunks, the default.
pub(crate) fn unit_seconds(phases: &[Phase], i: usize) -> Option<f64> {
    let p = &phases[i];
    p.own_seconds_per_unit()
        .or_else(|| {
            phases
                .iter()
                .rev()
                .filter(|q| q.unit == p.unit)
                .find_map(Phase::own_seconds_per_unit)
        })
        .or_else(|| (p.unit == "chunks").then_some(DEFAULT_CHUNK_SECONDS))
}

/// Phase `i`'s remaining time; None while it has no rate to go by.
pub(crate) fn phase_eta(phases: &[Phase], i: usize) -> Option<f64> {
    let p = &phases[i];
    if p.status.finished() {
        return Some(0.0);
    }
    let remaining = p.remaining();
    if remaining == 0 {
        return Some(0.0);
    }
    Some(remaining as f64 * unit_seconds(phases, i)?)
}

/// The whole run's remaining time: the sum of every phase's own ETA.
pub(crate) fn overall_eta(phases: &[Phase]) -> Option<f64> {
    (0..phases.len()).map(|i| phase_eta(phases, i)).sum()
}

/// Share of the whole run done, weighting each phase by its expected time
/// (so 1,000,000 quick tiles do not hide 300 slow buildings chunks).
pub(crate) fn overall_fraction(phases: &[Phase]) -> f64 {
    let mut weight = 0.0;
    let mut done = 0.0;
    for (i, p) in phases.iter().enumerate() {
        if p.status == Status::Off {
            continue;
        }
        let seconds = unit_seconds(phases, i).unwrap_or(WEIGHT_TILE_SECONDS);
        let w = p.pending as f64 * seconds;
        weight += w;
        done += w * p.processed();
    }
    if weight <= 0.0 {
        return if phases.iter().all(|p| p.status.finished()) {
            1.0
        } else {
            0.0
        };
    }
    (done / weight).clamp(0.0, 1.0)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Job {
    Plan,
    Phase(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Effect {
    Spawn(Job),
    Send(Command),
    /// Kill the running worker (second Ctrl-C).
    Kill,
    Exit(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    Picker,
    Main,
    Settings,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PickItem {
    pub name: String,
    pub label: String,
    pub tiles: u64,
    pub chosen: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LogLine {
    pub at: String,
    pub warn: bool,
    pub text: String,
}

pub(crate) const PROMPT_OPTIONS: [&str; 6] = [
    "Retry now",
    "Retry later (requeue at the end)",
    "Try a different interface...",
    "Skip this item",
    "Skip all similar failures this run",
    "Quit (clean stop, everything committed)",
];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Prompt {
    pub failure: FailureEvent,
    pub cursor: usize,
    /// The interface list is open at this row.
    pub route_cursor: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ask {
    pub ask: AskEvent,
    pub cursor: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct State {
    pub screen: Screen,
    pub picker: Vec<PickItem>,
    pub picker_cursor: usize,
    pub phases: Vec<Phase>,
    pub running: Option<Job>,
    pub scan: Option<ScanSnap>,
    pub log: VecDeque<LogLine>,
    /// Lines scrolled up from the newest (0: follow).
    pub log_scroll: usize,
    pub prompts: VecDeque<Prompt>,
    /// The next decision answers every waiting prompt.
    pub prompt_all: bool,
    pub asks: VecDeque<Ask>,
    pub settings: Settings,
    pub settings_cursor: usize,
    /// Text being typed into the selected setting.
    pub editing: Option<String>,
    pub message: String,
    pub similar: HashSet<String>,
    pub interfaces: Vec<String>,
    pub default_interface: Option<String>,
    pub dataset: String,
    pub route: String,
    /// The server the running phase asks now (the buildings' Overpass host).
    pub source: String,
    pub disk_free: Option<u64>,
    pub reserve: u64,
    pub stop_requested: bool,
    pub restart_requested: bool,
    pub replan_needed: bool,
    pub quit_confirm: bool,
    pub help: bool,
    pub finished: Option<i32>,
    pub plan_received: bool,
    /// Run time for log stamps, set by the app.
    pub clock: String,
    /// The overall bar never moves back.
    pub gauge: f64,
}

impl State {
    pub(crate) fn new(settings: Settings, dataset: String) -> Self {
        let layers = settings.layers();
        Self {
            screen: Screen::Main,
            picker: Vec::new(),
            picker_cursor: 0,
            phases: PHASE_NAMES
                .iter()
                .map(|n| Phase::new(n, layers.contains(n)))
                .collect(),
            running: None,
            scan: None,
            log: VecDeque::new(),
            log_scroll: 0,
            prompts: VecDeque::new(),
            prompt_all: false,
            asks: VecDeque::new(),
            settings,
            settings_cursor: 0,
            editing: None,
            message: String::new(),
            similar: HashSet::new(),
            interfaces: Vec::new(),
            default_interface: None,
            dataset,
            route: "-".into(),
            source: String::new(),
            disk_free: None,
            reserve: 0,
            stop_requested: false,
            restart_requested: false,
            replan_needed: false,
            quit_confirm: false,
            help: false,
            finished: None,
            plan_received: false,
            clock: "00:00:00".into(),
            gauge: 0.0,
        }
    }

    /// Opens the region picker before the run.
    pub(crate) fn with_picker(mut self, items: Vec<PickItem>) -> Self {
        self.picker = items;
        self.screen = Screen::Picker;
        self
    }

    /// Starts the run: count the plan, then the phases.
    pub(crate) fn start(&mut self) -> Vec<Effect> {
        self.screen = Screen::Main;
        self.running = Some(Job::Plan);
        self.log(
            false,
            "Counting what each phase still needs (scanning saved map data)...",
        );
        vec![Effect::Spawn(Job::Plan)]
    }

    pub(crate) fn log(&mut self, warn: bool, text: impl Into<String>) {
        let text = text.into();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if self.log.len() == LOG_CAP {
                self.log.pop_front();
            }
            self.log.push_back(LogLine {
                at: self.clock.clone(),
                warn,
                text: line.to_owned(),
            });
            if self.log_scroll > 0 {
                self.log_scroll += 1;
            }
        }
    }

    /// A plain output line of a worker (not an event).
    pub(crate) fn on_line(&mut self, line: &str) {
        let lower = line.to_ascii_lowercase();
        let warn = [
            "warn",
            "error",
            "fail",
            "http ",
            "retrying",
            "unavailable",
            "giving up",
            "paus",
        ]
        .iter()
        .any(|w| lower.contains(w));
        self.log(warn, line);
    }

    /// `MAP_PLAN_JSON`: planned and pending units of every phase.
    pub(crate) fn on_plan(&mut self, plan: &Json) {
        self.plan_received = true;
        for p in self
            .phases
            .iter_mut()
            .filter(|p| matches!(p.status, Status::Waiting | Status::Off))
        {
            if let Some(entry) = plan.get(&p.name) {
                p.planned = entry.get("planned").and_then(Json::as_u64).unwrap_or(0);
                p.pending = entry
                    .get("pending")
                    .and_then(Json::as_u64)
                    .unwrap_or(0)
                    .min(p.planned);
                p.planned_known = true;
                p.fetched = 0;
                p.failed = 0;
            }
        }
        let parts: Vec<String> = self
            .phases
            .iter()
            .filter(|p| p.status != Status::Off)
            .map(|p| {
                format!(
                    "{} {} {} ({} saved)",
                    p.name,
                    crate::progress::count_text(p.planned),
                    p.unit,
                    crate::progress::count_text(p.planned - p.pending)
                )
            })
            .collect();
        self.log(false, format!("Plan: {}", parts.join("; ")));
    }

    pub(crate) fn on_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            Event::Progress(snap) => {
                self.route = snap.route.clone();
                self.source = snap.source.clone();
                self.disk_free = snap.disk_free;
                self.reserve = snap.reserve;
                if let Some(p) = self.phases.iter_mut().find(|p| p.name == snap.phase) {
                    p.apply(&snap);
                }
                self.scan = None;
                self.update_gauge();
            }
            Event::Scan(scan) => self.scan = Some(scan),
            Event::Log { warn, text } => self.log(warn, text),
            Event::Failure(failure) => {
                let key = failure.similar_key();
                if self.similar.contains(&key) {
                    self.log(
                        true,
                        format!(
                            "{} {}: {} - skipped (similar failures are skipped this run)",
                            failure.phase, failure.item, failure.reason
                        ),
                    );
                    return vec![Effect::Send(Command::Decide {
                        id: failure.id,
                        action: Action::Skip,
                    })];
                }
                self.log(
                    true,
                    format!(
                        "{} {} failed {} attempts ({}); waiting for your decision",
                        failure.phase, failure.item, failure.attempts, failure.reason
                    ),
                );
                self.prompts.push_back(Prompt {
                    failure,
                    cursor: 0,
                    route_cursor: None,
                });
            }
            Event::Ask(ask) => {
                let cursor = ask.default.min(ask.options.len().saturating_sub(1));
                self.asks.push_back(Ask { ask, cursor });
            }
        }
        Vec::new()
    }

    fn update_gauge(&mut self) {
        self.gauge = self.gauge.max(overall_fraction(&self.phases));
    }

    /// A worker exited with `code` (None: killed by a signal).
    pub(crate) fn on_exit(&mut self, code: Option<i32>) -> Vec<Effect> {
        let code = code.unwrap_or(130);
        let job = self.running.take();
        self.scan = None;
        // Questions of a worker that is gone cannot be answered any more.
        self.prompts.clear();
        self.asks.clear();
        if let Some(Job::Phase(i)) = job {
            let p = &mut self.phases[i];
            p.status = match code {
                0 => Status::Done,
                crate::failures::EXIT_INCOMPLETE => Status::Incomplete,
                130 => Status::Stopped,
                other => Status::Failed(other),
            };
            let line = match p.status {
                Status::Done => format!("{} complete.", p.name),
                Status::Incomplete => format!(
                    "{} finished with skipped items (pruning left for a complete run).",
                    p.name
                ),
                Status::Stopped => format!("{} stopped; committed data is kept.", p.name),
                _ => format!(
                    "{} failed (exit {code}); committed data is kept, run again to resume.",
                    p.name
                ),
            };
            let warn = p.status != Status::Done;
            self.log(warn, line);
        } else if job == Some(Job::Plan) && !self.plan_received {
            self.log(
                true,
                "Planning failed; each phase still shows its own totals.",
            );
        }
        if self.restart_requested {
            return self.restart();
        }
        match job {
            Some(Job::Phase(i))
                if matches!(self.phases[i].status, Status::Failed(_) | Status::Stopped) =>
            {
                self.finish()
            }
            _ => self.start_next(),
        }
    }

    fn restart(&mut self) -> Vec<Effect> {
        self.restart_requested = false;
        self.stop_requested = false;
        self.settings.restart_pending = false;
        let layers = self.settings.layers();
        self.phases = PHASE_NAMES
            .iter()
            .map(|n| Phase::new(n, layers.contains(n)))
            .collect();
        self.gauge = 0.0;
        self.plan_received = false;
        self.replan_needed = false;
        self.log(false, "Restarting the run with the new settings.");
        self.running = Some(Job::Plan);
        vec![Effect::Spawn(Job::Plan)]
    }

    fn start_next(&mut self) -> Vec<Effect> {
        if self.stop_requested {
            return self.finish();
        }
        let next = self.phases.iter().position(|p| p.status == Status::Waiting);
        match next {
            Some(_) if self.replan_needed => {
                self.replan_needed = false;
                self.plan_received = false;
                self.log(
                    false,
                    "Settings changed the plan: counting again before the next phase.",
                );
                self.running = Some(Job::Plan);
                vec![Effect::Spawn(Job::Plan)]
            }
            Some(i) => {
                self.phases[i].status = Status::Running;
                self.running = Some(Job::Phase(i));
                vec![Effect::Spawn(Job::Phase(i))]
            }
            None => self.finish(),
        }
    }

    /// The exit status of the whole run.
    pub(crate) fn exit_code(&self) -> i32 {
        if let Some(code) = self.phases.iter().find_map(|p| match p.status {
            Status::Failed(code) => Some(code),
            _ => None,
        }) {
            return code;
        }
        if self.stop_requested
            || self
                .phases
                .iter()
                .any(|p| matches!(p.status, Status::Stopped))
        {
            130
        } else if self.phases.iter().any(|p| p.status == Status::Incomplete) {
            crate::failures::EXIT_INCOMPLETE
        } else {
            0
        }
    }

    fn finish(&mut self) -> Vec<Effect> {
        let code = self.exit_code();
        self.finished = Some(code);
        if code == 0 {
            self.gauge = 1.0;
        }
        self.log(code != 0, match code {
            0 => "Map download complete. Press q or Enter to exit.".to_owned(),
            130 => "Map download stopped; committed data is kept. Run again to resume. Press q to exit.".to_owned(),
            crate::failures::EXIT_INCOMPLETE => "Map download finished with skipped items; run again to fetch them. Press q to exit.".to_owned(),
            _ => "Map download failed; committed data is kept. Press q to exit.".to_owned(),
        });
        Vec::new()
    }

    /// Ctrl-C: the first stops cleanly, the second exits at once.
    pub(crate) fn interrupt(&mut self) -> Vec<Effect> {
        if let Some(code) = self.finished {
            return vec![Effect::Exit(code)];
        }
        if self.screen == Screen::Picker {
            return vec![Effect::Exit(130)];
        }
        if self.stop_requested {
            return vec![Effect::Kill, Effect::Exit(130)];
        }
        self.stop_requested = true;
        self.quit_confirm = false;
        self.prompts.clear();
        self.asks.clear();
        self.log(true, "Stopping: finishing the work in flight and committing it (Ctrl-C again to quit at once).");
        match self.running {
            Some(_) => vec![Effect::Send(Command::Stop)],
            None => self.finish(),
        }
    }

    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            return self.interrupt();
        }
        if self.help {
            self.help = false;
            return Vec::new();
        }
        if self.quit_confirm {
            self.quit_confirm = false;
            return match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.interrupt(),
                _ => Vec::new(),
            };
        }
        if self.screen == Screen::Picker {
            return self.picker_key(key);
        }
        if self.finished.is_some() && self.screen == Screen::Main {
            return match key.code {
                KeyCode::Char('q') | KeyCode::Enter | KeyCode::Esc => {
                    vec![Effect::Exit(self.finished.unwrap_or(0))]
                }
                _ => {
                    self.scroll_key(key);
                    Vec::new()
                }
            };
        }
        if self.screen == Screen::Settings {
            return self.settings_key(key);
        }
        if !self.asks.is_empty() {
            return self.ask_key(key);
        }
        if !self.prompts.is_empty() && !matches!(key.code, KeyCode::Char('s') | KeyCode::Char('?'))
        {
            return self.prompt_key(key);
        }
        match key.code {
            KeyCode::Char('q') => self.quit_confirm = true,
            KeyCode::Char('s') => {
                self.screen = Screen::Settings;
                self.message.clear();
            }
            KeyCode::Char('?') => self.help = true,
            _ => self.scroll_key(key),
        }
        Vec::new()
    }

    fn scroll_key(&mut self, key: KeyEvent) {
        let max = self.log.len().saturating_sub(1);
        self.log_scroll = match key.code {
            KeyCode::Up | KeyCode::Char('k') => (self.log_scroll + 1).min(max),
            KeyCode::Down | KeyCode::Char('j') => self.log_scroll.saturating_sub(1),
            KeyCode::PageUp => (self.log_scroll + 10).min(max),
            KeyCode::PageDown => self.log_scroll.saturating_sub(10),
            KeyCode::Home => max,
            KeyCode::End => 0,
            _ => self.log_scroll,
        };
    }

    fn picker_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let n = self.picker.len().max(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.picker_cursor = (self.picker_cursor + n - 1) % n
            }
            KeyCode::Down | KeyCode::Char('j') => self.picker_cursor = (self.picker_cursor + 1) % n,
            KeyCode::Char(' ') => {
                if let Some(item) = self.picker.get_mut(self.picker_cursor) {
                    item.chosen = !item.chosen;
                }
            }
            KeyCode::Char('a') => {
                let all = self.picker.iter().all(|i| i.chosen);
                self.picker.iter_mut().for_each(|i| i.chosen = !all);
            }
            KeyCode::Enter => {
                let chosen: Vec<String> = self
                    .picker
                    .iter()
                    .filter(|i| i.chosen)
                    .map(|i| i.name.clone())
                    .collect();
                if chosen.is_empty() {
                    self.message = "Select at least one region (space).".into();
                    return Vec::new();
                }
                let _ = self.settings.set(
                    super::settings::Settings::index("regions"),
                    Value::Text(chosen.join(",")),
                );
                self.message.clear();
                self.log(false, format!("High-detail regions: {}", chosen.join(", ")));
                return self.start();
            }
            KeyCode::Char('q') | KeyCode::Esc => return vec![Effect::Exit(0)],
            _ => {}
        }
        Vec::new()
    }

    /// The route list of the interface option: normal, auto, then each interface.
    pub(crate) fn route_choices(&self) -> Vec<(RouteChoice, String)> {
        let mut out = vec![
            (
                RouteChoice::Normal,
                "normal route (no interface binding)".to_owned(),
            ),
            (
                RouteChoice::Auto,
                match &self.default_interface {
                    Some(name) => format!("auto (default-route interface, now {name})"),
                    None => "auto (default-route interface)".to_owned(),
                },
            ),
        ];
        out.extend(
            self.interfaces
                .iter()
                .map(|i| (RouteChoice::Interface(i.clone()), i.clone())),
        );
        out
    }

    fn prompt_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let routes = self.route_choices();
        let Some(prompt) = self.prompts.front_mut() else {
            return Vec::new();
        };
        if let Some(at) = prompt.route_cursor {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    prompt.route_cursor = Some((at + routes.len() - 1) % routes.len())
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    prompt.route_cursor = Some((at + 1) % routes.len())
                }
                KeyCode::Esc | KeyCode::Left => prompt.route_cursor = None,
                KeyCode::Enter => return self.decide(Action::Route(routes[at].0.clone())),
                _ => {}
            }
            return Vec::new();
        }
        let choice = match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                prompt.cursor = (prompt.cursor + PROMPT_OPTIONS.len() - 1) % PROMPT_OPTIONS.len();
                return Vec::new();
            }
            KeyCode::Down | KeyCode::Char('j') => {
                prompt.cursor = (prompt.cursor + 1) % PROMPT_OPTIONS.len();
                return Vec::new();
            }
            KeyCode::Enter => prompt.cursor,
            KeyCode::Char(c @ '1'..='6') => c as usize - '1' as usize,
            KeyCode::Char('q') => {
                self.quit_confirm = true;
                return Vec::new();
            }
            KeyCode::Char('a') => {
                self.prompt_all = !self.prompt_all && self.prompts.len() > 1;
                return Vec::new();
            }
            _ => {
                self.scroll_key(key);
                return Vec::new();
            }
        };
        match choice {
            0 => self.decide(Action::RetryNow),
            1 => self.decide(Action::RetryLater),
            2 => {
                prompt.cursor = 2;
                prompt.route_cursor = Some(0);
                Vec::new()
            }
            3 => self.decide(Action::Skip),
            4 => self.decide(Action::SkipSimilar),
            _ => self.decide(Action::Quit),
        }
    }

    /// Answers the front prompt.
    fn decide(&mut self, action: Action) -> Vec<Effect> {
        let Some(prompt) = self.prompts.pop_front() else {
            return Vec::new();
        };
        let f = prompt.failure;
        let mut effects = vec![Effect::Send(Command::Decide {
            id: f.id,
            action: action.clone(),
        })];
        if std::mem::take(&mut self.prompt_all) && action != Action::Quit {
            // The rest get the same answer (the route switch happens once).
            let rest = match &action {
                Action::Route(_) => Action::RetryNow,
                Action::SkipSimilar => Action::Skip,
                other => other.clone(),
            };
            let n = self.prompts.len();
            effects.extend(self.prompts.drain(..).map(|p| {
                Effect::Send(Command::Decide {
                    id: p.failure.id,
                    action: rest.clone(),
                })
            }));
            self.log(
                false,
                format!("The same answer went to the {n} other waiting item(s)."),
            );
        }
        match &action {
            Action::SkipSimilar => {
                let key = f.similar_key();
                self.similar.insert(key.clone());
                self.log(
                    false,
                    format!("Skipping every similar failure ({key}) for the rest of this run."),
                );
                // Similar questions already waiting get the same answer.
                let (same, other): (Vec<Prompt>, Vec<Prompt>) = self
                    .prompts
                    .drain(..)
                    .partition(|p| p.failure.similar_key() == key);
                self.prompts = other.into();
                effects.extend(same.into_iter().map(|p| {
                    Effect::Send(Command::Decide {
                        id: p.failure.id,
                        action: Action::Skip,
                    })
                }));
            }
            Action::Route(route) => {
                let value = match route {
                    RouteChoice::Normal => "normal".to_owned(),
                    RouteChoice::Auto => "auto".to_owned(),
                    RouteChoice::Interface(name) => name.clone(),
                };
                // Later phases use it too.
                let _ = self
                    .settings
                    .set(Settings::index("interface"), Value::Text(value.clone()));
                self.log(
                    false,
                    format!(
                        "{} {}: switching downloads to {value} and retrying.",
                        f.phase, f.item
                    ),
                );
            }
            Action::Quit => {
                self.stop_requested = true;
                self.prompts.clear();
                self.log(
                    true,
                    "Stopping: finishing the work in flight and committing it.",
                );
            }
            Action::RetryNow => self.log(false, format!("{} {}: retrying now.", f.phase, f.item)),
            Action::RetryLater => self.log(
                false,
                format!("{} {}: requeued at the end of its level.", f.phase, f.item),
            ),
            Action::Skip => self.log(
                false,
                format!("{} {}: skipped for this run.", f.phase, f.item),
            ),
        }
        effects
    }

    fn ask_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let Some(ask) = self.asks.front_mut() else {
            return Vec::new();
        };
        let n = ask.ask.options.len().max(1);
        let choice = match key.code {
            KeyCode::Up | KeyCode::Left | KeyCode::Char('k') => {
                ask.cursor = (ask.cursor + n - 1) % n;
                return Vec::new();
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Char('j') | KeyCode::Tab => {
                ask.cursor = (ask.cursor + 1) % n;
                return Vec::new();
            }
            KeyCode::Enter => ask.cursor,
            KeyCode::Char(c @ '1'..='9') if (c as usize - '1' as usize) < n => {
                c as usize - '1' as usize
            }
            _ => return Vec::new(),
        };
        let ask = self.asks.pop_front().expect("front exists");
        self.log(
            false,
            format!(
                "{}: {}",
                ask.ask.title,
                ask.ask.options.get(choice).cloned().unwrap_or_default()
            ),
        );
        vec![Effect::Send(Command::Answer {
            id: ask.ask.id,
            choice,
        })]
    }

    fn settings_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let i = self.settings_cursor;
        if let Some(text) = self.editing.as_mut() {
            match key.code {
                KeyCode::Char(c) => text.push(c),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Esc => self.editing = None,
                KeyCode::Enter => {
                    let text = self.editing.take().unwrap_or_default();
                    return self.change(i, |s, _| s.set(i, Value::Text(text)));
                }
                _ => {}
            }
            return Vec::new();
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.settings_cursor = (i + DEFS.len() - 1) % DEFS.len()
            }
            KeyCode::Down | KeyCode::Char('j') => self.settings_cursor = (i + 1) % DEFS.len(),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('-') => {
                return self.change(i, |s, ifs| s.adjust(i, -1, ifs));
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('+') | KeyCode::Char(' ') => {
                return self.change(i, |s, ifs| s.adjust(i, 1, ifs));
            }
            KeyCode::Enter => match DEFS[i].kind {
                Kind::Text | Kind::Number { .. } => {
                    self.editing = Some(self.settings.values[i].display())
                }
                _ => return self.change(i, |s, ifs| s.adjust(i, 1, ifs)),
            },
            KeyCode::Char('R') => {
                if self.finished.is_some() {
                    self.message = "The run is over; start download_map.py again.".into();
                } else {
                    self.restart_requested = true;
                    self.message = "Restarting: the current phase commits and stops first.".into();
                    self.log(false, "Restart requested from the settings screen.");
                    return match self.running {
                        Some(Job::Phase(_)) => vec![Effect::Send(Command::Stop)],
                        Some(Job::Plan) => Vec::new(),
                        None => self.restart(),
                    };
                }
            }
            KeyCode::Esc | KeyCode::Char('s') | KeyCode::Char('q') => {
                self.screen = Screen::Main;
                self.message.clear();
            }
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
        Vec::new()
    }

    /// Applies a settings change and says what it means.
    fn change(
        &mut self,
        i: usize,
        f: impl FnOnce(&mut Settings, &[String]) -> Result<Option<super::settings::Change>, String>,
    ) -> Vec<Effect> {
        let interfaces = self.interfaces.clone();
        let change = match f(&mut self.settings, &interfaces) {
            Ok(Some(change)) => change,
            Ok(None) => return Vec::new(),
            Err(error) => {
                self.message = error;
                return Vec::new();
            }
        };
        let def = &DEFS[i];
        let value = self.settings.values[i].display();
        let mut effects = Vec::new();
        self.message = match change.scope {
            Scope::Live if matches!(self.running, Some(Job::Phase(_))) => {
                effects.push(Effect::Send(Command::Set {
                    key: change.key.to_owned(),
                    value: change.live_value.clone().unwrap_or_default(),
                }));
                format!("{} = {value}: applied now.", def.label)
            }
            Scope::Live | Scope::NextPhase => {
                format!("{} = {value}: applies from the next phase.", def.label)
            }
            Scope::Restart => format!(
                "{} = {value}: press R to restart the run with it.",
                def.label
            ),
        };
        if PHASE_NAMES.contains(&change.key) {
            let on = self.settings.get(change.key).as_bool();
            if let Some(p) = self.phases.iter_mut().find(|p| p.name == change.key) {
                match (on, p.status) {
                    (false, Status::Waiting) => p.status = Status::Off,
                    (true, Status::Off) => p.status = Status::Waiting,
                    (false, Status::Running) => {
                        self.message = format!(
                            "{} is running; it finishes first (Ctrl-C stops the run).",
                            def.label
                        )
                    }
                    _ => {}
                }
            }
        }
        if change.replan {
            self.replan_needed = true;
        }
        let message = self.message.clone();
        self.log(false, format!("Setting: {message}"));
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::protocol::LevelSnap;
    use std::collections::BTreeMap;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    pub(crate) fn state() -> State {
        let mut s = State::new(
            Settings::from_env(&BTreeMap::new()),
            "backend/data/maps/north_america".into(),
        );
        s.interfaces = vec!["eth0".into(), "wlan0".into()];
        s
    }

    fn snap(
        phase: &str,
        unit: &str,
        planned: u64,
        pending: u64,
        fetched: u64,
        elapsed_s: f64,
    ) -> ProgressSnap {
        ProgressSnap {
            phase: phase.into(),
            unit: unit.into(),
            levels: vec![LevelSnap {
                label: "z1".into(),
                planned,
                pending,
                fetched,
            }],
            elapsed_s,
            route: "normal".into(),
            ..ProgressSnap::default()
        }
    }

    fn failure(id: u64, category: &str) -> FailureEvent {
        FailureEvent {
            id,
            phase: "buildings".into(),
            item: format!("chunk 12/{id}/1"),
            reason: format!("{category} Bad Gateway"),
            attempts: 8,
            round: 1,
            category: category.into(),
        }
    }

    fn plan() -> Json {
        serde_json::json!({
            "imagery": {"unit": "tiles", "planned": 1000, "pending": 400},
            "terrain": {"unit": "tiles", "planned": 200, "pending": 200},
            "buildings": {"unit": "chunks", "planned": 50, "pending": 30},
        })
    }

    #[test]
    fn eta_sums_each_phase_at_its_own_rate_and_never_mixes_units() {
        let mut s = state();
        s.start();
        s.on_plan(&plan());
        // Nothing measured yet: tile phases have no ETA, so neither has the run.
        assert_eq!(overall_eta(&s.phases), None);
        assert_eq!(phase_eta(&s.phases, 2), Some(30.0 * DEFAULT_CHUNK_SECONDS));
        // Imagery fetched 100 tiles in 10 s: 0.1 s per tile.
        s.phases[0].status = Status::Running;
        s.on_event(Event::Progress(snap(
            "imagery", "tiles", 1000, 400, 100, 10.0,
        )));
        assert_eq!(phase_eta(&s.phases, 0), Some(30.0));
        // Terrain borrows the tile rate; buildings keep the chunk default.
        assert_eq!(phase_eta(&s.phases, 1), Some(20.0));
        assert_eq!(phase_eta(&s.phases, 2), Some(180.0));
        assert_eq!(overall_eta(&s.phases), Some(230.0));
        // Buildings measure their own (slow) rate once they run: 10 chunks in 300 s.
        s.phases[0].status = Status::Done;
        s.phases[1].status = Status::Done;
        s.phases[2].status = Status::Running;
        s.on_event(Event::Progress(snap(
            "buildings",
            "chunks",
            50,
            30,
            10,
            300.0,
        )));
        assert_eq!(phase_eta(&s.phases, 2), Some(600.0));
        assert_eq!(overall_eta(&s.phases), Some(600.0));
    }

    #[test]
    fn the_overall_bar_weights_phases_by_time_and_never_moves_back() {
        let mut s = state();
        s.start();
        s.on_plan(&serde_json::json!({
            "imagery": {"planned": 1_000_000, "pending": 1_000_000},
            "terrain": {"planned": 0, "pending": 0},
            "buildings": {"planned": 300, "pending": 300},
        }));
        s.phases[0].status = Status::Running;
        // All tiles fetched at 0.001 s each (1000 s); 300 chunks at 6 s (1800 s) to go.
        s.on_event(Event::Progress(snap(
            "imagery", "tiles", 1_000_000, 1_000_000, 1_000_000, 1000.0,
        )));
        let gauge = s.gauge;
        assert!((gauge - 1000.0 / 2800.0).abs() < 1e-9, "{gauge}");
        // Counted in units it would read 99.97%: the weighting keeps it honest.
        assert!(gauge < 0.4);
        // A slower measured rate later must not pull the bar back.
        s.phases[0].status = Status::Done;
        s.phases[2].status = Status::Running;
        s.on_event(Event::Progress(snap(
            "buildings",
            "chunks",
            300,
            300,
            1,
            100.0,
        )));
        assert!(s.gauge >= gauge);
    }

    #[test]
    fn phases_run_in_order_and_the_exit_codes_compose() {
        let mut s = state();
        assert_eq!(s.start(), vec![Effect::Spawn(Job::Plan)]);
        s.on_plan(&plan());
        assert_eq!(s.on_exit(Some(0)), vec![Effect::Spawn(Job::Phase(0))]);
        assert_eq!(s.phases[0].status, Status::Running);
        assert_eq!(s.on_exit(Some(0)), vec![Effect::Spawn(Job::Phase(1))]);
        // Skipped items: incomplete, the run goes on.
        assert_eq!(s.on_exit(Some(3)), vec![Effect::Spawn(Job::Phase(2))]);
        assert_eq!(s.on_exit(Some(0)), Vec::new());
        assert_eq!(s.finished, Some(3));
        assert_eq!(s.on_key(key(KeyCode::Enter)), vec![Effect::Exit(3)]);

        // A failed phase stops the run, like the wrapper always did.
        let mut s = state();
        s.start();
        s.on_exit(Some(0));
        assert_eq!(s.on_exit(Some(1)), Vec::new());
        assert_eq!(s.finished, Some(1));
        assert_eq!(s.phases[1].status, Status::Waiting);
    }

    #[test]
    fn ctrl_c_stops_cleanly_then_quits_at_once() {
        let mut s = state();
        s.start();
        s.on_exit(Some(0));
        s.on_event(Event::Failure(failure(1, "HTTP 502")));
        assert_eq!(s.on_key(ctrl_c()), vec![Effect::Send(Command::Stop)]);
        assert!(s.prompts.is_empty());
        assert_eq!(s.on_key(ctrl_c()), vec![Effect::Kill, Effect::Exit(130)]);
        // The worker stops: the run finishes as stopped.
        let mut s = state();
        s.start();
        s.on_exit(Some(0));
        s.on_key(ctrl_c());
        assert_eq!(s.on_exit(Some(130)), Vec::new());
        assert_eq!(s.finished, Some(130));
        // q asks first; n keeps going, y stops.
        let mut s = state();
        s.start();
        s.on_key(key(KeyCode::Char('q')));
        assert!(s.quit_confirm);
        assert_eq!(s.on_key(key(KeyCode::Char('n'))), Vec::new());
        assert!(!s.stop_requested);
        s.on_key(key(KeyCode::Char('q')));
        assert_eq!(
            s.on_key(key(KeyCode::Char('y'))),
            vec![Effect::Send(Command::Stop)]
        );
    }

    #[test]
    fn failure_prompts_answer_the_worker_and_shape_the_queue() {
        let mut s = state();
        s.start();
        s.on_exit(Some(0));
        s.on_event(Event::Failure(failure(1, "HTTP 502")));
        s.on_event(Event::Failure(failure(2, "HTTP 502")));
        s.on_event(Event::Failure(failure(3, "timeout")));
        assert_eq!(s.prompts.len(), 3);
        // 1: retry now (Enter on the first option).
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Send(Command::Decide {
                id: 1,
                action: Action::RetryNow
            })]
        );
        // 2: skip all similar; 3 (another class) still waits.
        assert_eq!(
            s.on_key(key(KeyCode::Char('5'))),
            vec![Effect::Send(Command::Decide {
                id: 2,
                action: Action::SkipSimilar
            })]
        );
        assert_eq!(s.prompts.len(), 1);
        // A later similar failure is answered without asking.
        assert_eq!(
            s.on_event(Event::Failure(failure(4, "HTTP 502"))),
            vec![Effect::Send(Command::Decide {
                id: 4,
                action: Action::Skip
            })]
        );
        assert_eq!(s.prompts.len(), 1);
        // 3: another interface: open the list, move to eth0, choose it.
        assert_eq!(s.on_key(key(KeyCode::Char('3'))), Vec::new());
        assert_eq!(s.prompts[0].route_cursor, Some(0));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Send(Command::Decide {
                id: 3,
                action: Action::Route(RouteChoice::Interface("eth0".into()))
            })]
        );
        // The next phases use that interface as well.
        assert_eq!(s.settings.get("interface").as_text(), "eth0");
        // Retry later, skip and quit.
        s.on_event(Event::Failure(failure(5, "timeout")));
        assert_eq!(
            s.on_key(key(KeyCode::Char('2'))),
            vec![Effect::Send(Command::Decide {
                id: 5,
                action: Action::RetryLater
            })]
        );
        s.on_event(Event::Failure(failure(6, "timeout")));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Send(Command::Decide {
                id: 6,
                action: Action::Skip
            })]
        );
        s.on_event(Event::Failure(failure(7, "timeout")));
        s.on_event(Event::Failure(failure(8, "timeout")));
        assert_eq!(
            s.on_key(key(KeyCode::Char('6'))),
            vec![Effect::Send(Command::Decide {
                id: 7,
                action: Action::Quit
            })]
        );
        assert!(s.stop_requested && s.prompts.is_empty());
        // "a": one answer for every waiting item.
        let mut s = state();
        s.on_event(Event::Failure(failure(1, "timeout")));
        s.on_key(key(KeyCode::Char('a')));
        assert!(!s.prompt_all, "nothing else waits");
        for id in 2..=3 {
            s.on_event(Event::Failure(failure(id, "HTTP 503")));
        }
        s.on_key(key(KeyCode::Char('a')));
        assert!(s.prompt_all);
        assert_eq!(
            s.on_key(key(KeyCode::Char('2'))),
            (1..=3)
                .map(|id| Effect::Send(Command::Decide {
                    id,
                    action: Action::RetryLater
                }))
                .collect::<Vec<_>>()
        );
        assert!(s.prompts.is_empty() && !s.prompt_all);
        // Settings stay reachable while a prompt waits.
        let mut s = state();
        s.on_event(Event::Failure(failure(1, "HTTP 502")));
        s.on_key(key(KeyCode::Char('s')));
        assert_eq!(s.screen, Screen::Settings);
    }

    #[test]
    fn questions_from_workers_are_answered() {
        let mut s = state();
        s.on_event(Event::Ask(AskEvent {
            id: 9,
            title: "Prune imagery?".into(),
            text: "x".into(),
            options: vec!["Remove them".into(), "Keep them".into()],
            default: 0,
        }));
        s.on_key(key(KeyCode::Down));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Send(Command::Answer { id: 9, choice: 1 })]
        );
        assert!(s.asks.is_empty());
    }

    #[test]
    fn settings_apply_live_next_phase_or_on_restart() {
        let mut s = state();
        s.start();
        s.on_exit(Some(0));
        s.on_key(key(KeyCode::Char('s')));
        // Concurrency: typed in, sent to the running phase.
        s.on_key(key(KeyCode::Enter));
        s.editing = Some(String::new());
        for c in "48".chars() {
            s.on_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Send(Command::Set {
                key: "concurrency".into(),
                value: "48".into()
            })]
        );
        // Terrain off: the waiting phase is dropped; no command now.
        s.settings_cursor = Settings::index("terrain");
        assert_eq!(s.on_key(key(KeyCode::Right)), Vec::new());
        assert_eq!(s.phases[1].status, Status::Off);
        // Terrain zoom: the plan is counted again before the next phase.
        s.settings_cursor = Settings::index("terrain_max_zoom");
        s.on_key(key(KeyCode::Left));
        assert!(s.replan_needed);
        assert_eq!(s.on_exit(Some(0)), vec![Effect::Spawn(Job::Plan)]);
        // Buildings come next (terrain is off).
        assert_eq!(s.on_exit(Some(0)), vec![Effect::Spawn(Job::Phase(2))]);
        // Profile needs a restart: R stops the phase, its exit restarts the run.
        s.screen = Screen::Settings;
        s.settings_cursor = Settings::index("profile");
        s.on_key(key(KeyCode::Right));
        assert!(s.message.contains("press R"));
        assert_eq!(
            s.on_key(key(KeyCode::Char('R'))),
            vec![Effect::Send(Command::Stop)]
        );
        assert_eq!(s.on_exit(Some(130)), vec![Effect::Spawn(Job::Plan)]);
        assert_eq!(
            s.phases
                .iter()
                .filter(|p| p.status == Status::Waiting)
                .count(),
            2
        );
        assert_eq!(s.gauge, 0.0);
        // Bad text is refused with a message.
        s.settings_cursor = Settings::index("regions");
        s.on_key(key(KeyCode::Enter));
        s.editing = Some("texas".into());
        s.on_key(key(KeyCode::Enter));
        assert!(s.message.contains("unknown region"), "{}", s.message);
        s.on_key(key(KeyCode::Esc));
        assert_eq!(s.screen, Screen::Main);
    }

    #[test]
    fn the_picker_needs_a_region_and_starts_the_run() {
        let items = vec![
            PickItem {
                name: "urrg".into(),
                label: "URRG".into(),
                tiles: 10,
                chosen: false,
            },
            PickItem {
                name: "ub".into(),
                label: "UB".into(),
                tiles: 5,
                chosen: false,
            },
        ];
        let mut s = state().with_picker(items);
        assert_eq!(s.on_key(key(KeyCode::Enter)), Vec::new());
        assert!(s.message.contains("at least one"));
        s.on_key(key(KeyCode::Down));
        s.on_key(key(KeyCode::Char(' ')));
        assert_eq!(
            s.on_key(key(KeyCode::Enter)),
            vec![Effect::Spawn(Job::Plan)]
        );
        assert_eq!(s.settings.get("regions").as_text(), "ub");
        assert_eq!(s.screen, Screen::Main);
        let mut s = state().with_picker(vec![]);
        assert_eq!(s.on_key(key(KeyCode::Char('q'))), vec![Effect::Exit(0)]);
    }

    #[test]
    fn the_log_scrolls_and_keeps_its_place() {
        let mut s = state();
        for i in 0..30 {
            s.log(false, format!("line {i}"));
        }
        s.on_key(key(KeyCode::PageUp));
        assert_eq!(s.log_scroll, 10);
        s.log(true, "new");
        assert_eq!(s.log_scroll, 11);
        s.on_key(key(KeyCode::End));
        assert_eq!(s.log_scroll, 0);
        s.on_line("Buildings chunk 12/1/2: HTTP 502 Bad Gateway; retrying in 30 s");
        assert!(s.log.back().unwrap().warn);
        s.on_line("z=3 complete: 64 fetched");
        assert!(!s.log.back().unwrap().warn);
    }
}
