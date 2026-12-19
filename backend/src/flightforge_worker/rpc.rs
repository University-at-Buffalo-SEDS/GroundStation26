//! The connection to one FlightForge worker: JSON-RPC 2.0, one message per
//! line over its standard input and output (FlightForge docs/station-api.md,
//! "The worker"). Replies go to their caller by id; `event` messages (from
//! `task.watch`) go to the task's watcher.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest line read from the worker (a refine result is well under it).
const MAX_LINE: usize = 16 << 20;

/// A refused call: FlightForge's problem `code` and its text for the user.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Problem {
    pub code: String,
    pub text: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Problem {
    pub(crate) fn new(code: &str, text: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            text: text.into(),
        }
    }
}

type Reply = Result<Value, Problem>;

pub(crate) struct Connection {
    writer: Mutex<Box<dyn Write + Send>>,
    pending: Mutex<HashMap<u64, Sender<Reply>>>,
    /// Events by FlightForge task id.
    watchers: Mutex<HashMap<String, Sender<Value>>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
}

impl Connection {
    /// Starts reading `reader` on its own thread. `on_event` sees every event
    /// first (the progress registry), then the task's watcher gets it.
    pub(crate) fn new(
        writer: Box<dyn Write + Send>,
        reader: Box<dyn BufRead + Send>,
        on_event: impl Fn(&Value) + Send + 'static,
    ) -> Arc<Self> {
        let conn = Arc::new(Self {
            writer: Mutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            alive: Arc::new(AtomicBool::new(true)),
        });
        let weak = Arc::downgrade(&conn);
        let alive = conn.alive.clone();
        std::thread::Builder::new()
            .name("flightforge-worker-read".into())
            .spawn(move || {
                let mut reader = reader;
                let mut line = String::new();
                loop {
                    line.clear();
                    match (&mut reader).take(MAX_LINE as u64).read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    let Some(conn) = weak.upgrade() else { break };
                    conn.dispatch(msg, &on_event);
                }
                alive.store(false, Ordering::SeqCst);
                if let Some(conn) = weak.upgrade() {
                    // Every caller still waiting learns the worker is gone.
                    for (_, tx) in conn
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain()
                    {
                        let _ = tx.send(Err(Problem::new(
                            "worker_gone",
                            "FlightForge's worker stopped.",
                        )));
                    }
                    conn.watchers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                }
            })
            .expect("spawn the worker reader");
        conn
    }

    fn dispatch(&self, msg: Value, on_event: &impl Fn(&Value)) {
        if msg["method"] == "event" {
            let params = &msg["params"];
            on_event(params);
            if let Some(task) = params["task"].as_str() {
                let watchers = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(tx) = watchers.get(task) {
                    let _ = tx.send(params.clone());
                }
            }
            return;
        }
        let Some(id) = msg["id"].as_u64() else { return };
        let Some(tx) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        else {
            return;
        };
        let reply = if msg.get("error").is_some_and(|e| !e.is_null()) {
            let e = &msg["error"];
            Err(Problem::new(
                e["data"]["code"]
                    .as_str()
                    .or(e["message"].as_str())
                    .unwrap_or("error"),
                e["data"]["text"]
                    .as_str()
                    .or(e["message"].as_str())
                    .unwrap_or("FlightForge refused the call."),
            ))
        } else {
            Ok(msg["result"].clone())
        };
        let _ = tx.send(reply);
    }

    pub(crate) fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// One call and its reply, within `timeout`.
    pub(crate) fn call(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        if !self.alive() {
            return Err(Problem::new("worker_gone", "FlightForge's worker stopped."));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let line =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        let written = {
            let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            writeln!(w, "{line}").and_then(|_| w.flush())
        };
        if written.is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            self.alive.store(false, Ordering::SeqCst);
            return Err(Problem::new("worker_gone", "FlightForge's worker stopped."));
        }
        match rx.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(Problem::new(
                    "timeout",
                    format!(
                        "FlightForge did not answer {method} within {} s.",
                        timeout.as_secs()
                    ),
                ))
            }
        }
    }

    /// The events of FlightForge task `task` from now on (until [`Self::unwatch`]).
    pub(crate) fn watch(&self, task: &str) -> Receiver<Value> {
        let (tx, rx) = channel();
        self.watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(task.to_owned(), tx);
        rx
    }

    pub(crate) fn unwatch(&self, task: &str) {
        self.watchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(task);
    }

    /// Stops the worker the polite way: its input closes.
    pub(crate) fn close(&self) {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        *w = Box::new(std::io::sink());
        self.alive.store(false, Ordering::SeqCst);
    }
}
