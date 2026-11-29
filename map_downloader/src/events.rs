//! The worker side of the session protocol (crate::session::protocol).
//!
//! With `MAP_EVENTS=1` (set by the session for every phase it runs in its
//! terminal UI) this process draws nothing itself: progress, scan counts and
//! log lines go to stdout as `MAP_EVENT` lines, and questions (a tile or chunk
//! that used up its retries, migrating older data, pruning) wait for the
//! operator's answer on stdin. Without it nothing here does anything and the
//! downloader prints as it always has.
use crate::session::protocol::{Action, AskEvent, Command, Event, FailureEvent};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::oneshot;

pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("MAP_EVENTS").is_ok_and(|v| v.trim() == "1"))
}

pub(crate) fn emit(event: &Event) {
    if enabled() {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", event.to_line());
        let _ = out.flush();
    }
}

/// Sends a log line to the session; false when events are off (print it).
pub(crate) fn log(warn: bool, text: &str) -> bool {
    if !enabled() {
        return false;
    }
    emit(&Event::Log {
        warn,
        text: text.to_owned(),
    });
    true
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Command>>>;

fn pending() -> &'static Pending {
    static PENDING: OnceLock<Pending> = OnceLock::new();
    PENDING.get_or_init(Pending::default)
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Starts reading the session's commands from stdin (events mode only).
pub(crate) fn start() {
    if !enabled() {
        return;
    }
    std::thread::spawn(|| {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            match Command::parse(&line) {
                Some(command @ (Command::Decide { .. } | Command::Answer { .. })) => {
                    let id = match &command {
                        Command::Decide { id, .. } | Command::Answer { id, .. } => *id,
                        _ => unreachable!(),
                    };
                    if let Some(reply) = pending().lock().unwrap().remove(&id) {
                        let _ = reply.send(command);
                    }
                }
                Some(Command::Stop) => {
                    crate::progress::request_stop();
                    log(
                        false,
                        "Stopping: finishing the work in flight and committing it.",
                    );
                }
                Some(Command::Abort) => std::process::exit(130),
                Some(Command::Set { key, value }) => {
                    let message = crate::live::apply(&key, &value);
                    log(false, &message);
                }
                None => {}
            }
        }
        // The session went away: stop cleanly (everything committed is kept).
        crate::progress::request_stop();
    });
}

async fn wait_for(id: u64, event: Event) -> Option<Command> {
    let (tx, rx) = oneshot::channel();
    pending().lock().unwrap().insert(id, tx);
    emit(&event);
    tokio::select! {
        biased;
        reply = rx => reply.ok(),
        () = crate::progress::stopped() => {
            pending().lock().unwrap().remove(&id);
            None
        }
    }
}

/// Asks the operator what to do with an item that used up its retries.
/// A stop request while waiting counts as Quit.
pub(crate) async fn ask_failure(mut failure: FailureEvent) -> Action {
    let id = next_id();
    failure.id = id;
    match wait_for(id, Event::Failure(failure)).await {
        Some(Command::Decide { action, .. }) => action,
        _ => Action::Quit,
    }
}

/// Asks a question with `options`; `default` without the session (or on stop).
pub(crate) async fn ask(title: &str, text: &str, options: &[&str], default: usize) -> usize {
    if !enabled() {
        return default;
    }
    let id = next_id();
    let event = Event::Ask(AskEvent {
        id,
        title: title.to_owned(),
        text: text.to_owned(),
        options: options.iter().map(|o| (*o).to_owned()).collect(),
        default,
    });
    match wait_for(id, event).await {
        Some(Command::Answer { choice, .. }) if choice < options.len() => choice,
        _ => default,
    }
}
