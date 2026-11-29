//! The terminal side of the session: the alternate screen, keys, signals and
//! the worker processes, driving crate::session::state and drawing it with
//! crate::session::view a few times a second (only when something changed).
use super::protocol::{Command, Event, PLAN_PREFIX};
use super::state::{Effect, Job, State};
use super::{Args, base_env, dataset_label, exe, pick_items, settings::Settings};
use anyhow::Result;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event as TermEvent};
use ratatui::crossterm::{cursor, execute, terminal};
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// Redraw at most this often (and only when something changed).
const FRAME: Duration = Duration::from_millis(150);

enum Msg {
    Term(TermEvent),
    Line {
        stderr: bool,
        line: String,
    },
    Exited(Option<i32>),
    /// SIGINT: like Ctrl-C (a second one quits at once).
    Signal,
    /// SIGTERM, SIGHUP or a vanished terminal: stop cleanly, never escalate.
    Hangup,
}

/// Puts the terminal back however the session ends (return, error, panic).
struct TerminalGuard;

fn restore() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        std::io::stdout(),
        terminal::LeaveAlternateScreen,
        cursor::Show
    );
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

struct Worker {
    stdin: tokio::process::ChildStdin,
    kill: Option<tokio::sync::oneshot::Sender<()>>,
}

fn spawn_worker(
    args: &[String],
    env: &BTreeMap<String, String>,
    tx: mpsc::UnboundedSender<Msg>,
) -> Result<Worker> {
    let mut command = tokio::process::Command::new(exe()?);
    command
        .args(args)
        .env_clear()
        .envs(env)
        .env("MAP_EVENTS", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Its own process group: a hangup or Ctrl-C from the terminal reaches
    // only the session, which stops the phase cleanly over stdin.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let mut out = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let mut err = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
    let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut out_open, mut err_open) = (true, true);
        while out_open || err_open {
            tokio::select! {
                line = out.next_line(), if out_open => match line {
                    Ok(Some(line)) => { let _ = tx.send(Msg::Line { stderr: false, line }); }
                    _ => out_open = false,
                },
                line = err.next_line(), if err_open => match line {
                    Ok(Some(line)) => { let _ = tx.send(Msg::Line { stderr: true, line }); }
                    _ => err_open = false,
                },
                _ = &mut kill_rx => { let _ = child.start_kill(); }
            }
        }
        let code = child.wait().await.ok().and_then(|s| s.code());
        let _ = tx.send(Msg::Exited(code));
    });
    Ok(Worker {
        stdin,
        kill: Some(kill_tx),
    })
}

fn clock(started: Instant) -> String {
    let s = started.elapsed().as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

pub(crate) async fn run(args: Args) -> Result<i32> {
    let base = base_env(&args);
    let settings = Settings::from_env(&base);
    let mut state = State::new(settings, dataset_label(&base));
    state.interfaces = crate::network::interfaces();
    state.default_interface = crate::network::default_interface();
    let mut effects = Vec::new();
    if args.pick_regions && base.get("MAP_REGIONS").is_none_or(|r| r.trim().is_empty()) {
        state = state.with_picker(pick_items(""));
    } else {
        effects = state.start();
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();

    // Keys and resizes: a blocking reader thread (polls so it can end).
    let input_done = Arc::new(AtomicBool::new(false));
    {
        let (tx, done) = (tx.clone(), input_done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                if event::poll(Duration::from_millis(200)).unwrap_or(false) {
                    match event::read() {
                        Ok(ev) => {
                            if tx.send(Msg::Term(ev)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            // The terminal is gone: stop cleanly.
                            let _ = tx.send(Msg::Hangup);
                            break;
                        }
                    }
                }
            }
        });
    }
    // SIGTERM, SIGHUP (the SSH session went away) and SIGINT stop cleanly.
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for (kind, hangup) in [
            (SignalKind::terminate(), true),
            (SignalKind::hangup(), true),
            (SignalKind::interrupt(), false),
        ] {
            if let Ok(mut sig) = signal(kind) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    while sig.recv().await.is_some() {
                        if tx
                            .send(if hangup { Msg::Hangup } else { Msg::Signal })
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        }
    }

    terminal::enable_raw_mode()?;
    let guard = TerminalGuard;
    execute!(
        std::io::stdout(),
        terminal::EnterAlternateScreen,
        cursor::Hide
    )?;
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        previous_hook(info);
    }));
    let mut term = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let _ = term.clear();

    let started = Instant::now();
    let mut worker: Option<Worker> = None;
    let mut dirty = true;
    let mut last_draw = Instant::now() - FRAME;
    // After a signal (or a vanished terminal) nobody may be left to press q.
    let mut exit_when_finished = false;
    let mut ticker = tokio::time::interval(FRAME);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let code = 'run: loop {
        for effect in std::mem::take(&mut effects) {
            match effect {
                Effect::Spawn(job) => {
                    let mut env = base.clone();
                    state.settings.apply_env(&mut env);
                    state.dataset = dataset_label(&env);
                    let job_args = match &job {
                        Job::Plan => vec!["--plan".to_owned()],
                        Job::Phase(i) => args.phase_args(&state.phases[*i].name),
                    };
                    match spawn_worker(&job_args, &env, tx.clone()) {
                        Ok(w) => worker = Some(w),
                        Err(error) => {
                            state.log(
                                true,
                                format!(
                                    "Cannot start map_downloader {}: {error:#}",
                                    job_args.join(" ")
                                ),
                            );
                            effects.extend(state.on_exit(Some(1)));
                        }
                    }
                }
                Effect::Send(command) => {
                    if let Some(w) = worker.as_mut() {
                        let line = format!("{}\n", command.to_line());
                        let sent = w.stdin.write_all(line.as_bytes()).await.is_ok()
                            && w.stdin.flush().await.is_ok();
                        if !sent && command != Command::Stop {
                            state.log(
                                true,
                                "The phase is no longer listening; its answer was not delivered.",
                            );
                        }
                    }
                }
                Effect::Kill => {
                    if let Some(kill) = worker.as_mut().and_then(|w| w.kill.take()) {
                        let _ = kill.send(());
                    }
                }
                Effect::Exit(code) => break 'run code,
            }
            dirty = true;
        }
        if !effects.is_empty() {
            continue;
        }
        if exit_when_finished && let Some(code) = state.finished {
            break 'run code;
        }
        if dirty && last_draw.elapsed() >= FRAME {
            state.clock = clock(started);
            // A vanished terminal (SSH hangup) must not end the run: ignore draw errors.
            let _ = term.draw(|f| super::view::draw(f, &state));
            last_draw = Instant::now();
            dirty = false;
        }
        let msg = tokio::select! {
            msg = rx.recv() => msg,
            _ = ticker.tick() => {
                // The clock and rates move every second even without events.
                if clock(started) != state.clock {
                    dirty = true;
                }
                continue;
            }
        };
        let Some(msg) = msg else {
            break 'run state.exit_code();
        };
        match msg {
            Msg::Term(TermEvent::Key(key)) => {
                effects = state.on_key(key);
                // Answer keys at once.
                last_draw = Instant::now() - FRAME;
            }
            Msg::Term(TermEvent::Resize(..)) => {
                let _ = term.autoresize();
                last_draw = Instant::now() - FRAME;
            }
            Msg::Term(_) => {}
            Msg::Line { stderr, line } => {
                if !stderr && let Some(raw) = line.strip_prefix(PLAN_PREFIX) {
                    match serde_json::from_str(raw) {
                        Ok(plan) => state.on_plan(&plan),
                        Err(_) => state.log(true, "Unreadable plan from map_downloader --plan."),
                    }
                } else if let Some(event) = (!stderr).then(|| Event::parse_line(&line)).flatten() {
                    effects = state.on_event(event);
                } else {
                    state.on_line(&line);
                }
            }
            Msg::Exited(code) => {
                worker = None;
                effects = state.on_exit(code);
            }
            Msg::Signal => {
                exit_when_finished = true;
                effects = state.interrupt();
            }
            Msg::Hangup => {
                exit_when_finished = true;
                if !state.stop_requested {
                    effects = state.interrupt();
                }
            }
        }
        dirty = true;
    };
    input_done.store(true, Ordering::Relaxed);
    if let Some(kill) = worker.as_mut().and_then(|w| w.kill.take()) {
        let _ = kill.send(());
    }
    drop(term);
    drop(guard);
    let _ = std::panic::take_hook();
    print_summary(&state, code);
    Ok(code)
}

/// After the alternate screen closes: what happened, in plain text.
fn print_summary(state: &State, code: i32) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "Map download session ({}):", state.clock);
    for p in &state.phases {
        let status = match p.status {
            super::state::Status::Done => "done".to_owned(),
            super::state::Status::Incomplete => format!("finished with {} skipped", p.failed),
            super::state::Status::Failed(c) => format!("failed (exit {c})"),
            super::state::Status::Stopped => "stopped".to_owned(),
            super::state::Status::Off => "off".to_owned(),
            super::state::Status::Waiting => "not started".to_owned(),
            super::state::Status::Running => "interrupted".to_owned(),
        };
        let _ = writeln!(
            out,
            "  {:<10} {}/{} {} saved, {} fetched this run: {status}",
            p.name,
            crate::progress::count_text(p.done_units()),
            crate::progress::count_text(p.planned),
            p.unit,
            crate::progress::count_text(p.fetched)
        );
    }
    let warnings: Vec<_> = state.log.iter().filter(|l| l.warn).collect();
    if !warnings.is_empty() {
        let _ = writeln!(out, "Last warnings ({} in all):", warnings.len());
        for line in warnings.iter().rev().take(8).rev() {
            let _ = writeln!(out, "  {} {}", line.at, line.text);
        }
    }
    let _ = writeln!(
        out,
        "{}",
        match code {
            0 => "Map download complete.",
            130 => "Map download stopped; committed data is kept. Run again to resume.",
            crate::failures::EXIT_INCOMPLETE =>
                "Map download finished with skipped items; run again to fetch them.",
            _ => "Map download failed; committed data is kept. Run again to resume.",
        }
    );
}
