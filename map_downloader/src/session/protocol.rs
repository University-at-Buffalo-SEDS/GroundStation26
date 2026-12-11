//! The line protocol between the session (the one process that owns the
//! terminal, crate::session) and its phase workers (this same binary run as
//! `map_downloader [--terrain|--buildings|--plan]` with `MAP_EVENTS=1`).
//!
//! Workers print one `MAP_EVENT {json}` line per event on stdout; every other
//! stdout or stderr line is ordinary log text. The session answers on the
//! worker's stdin with one JSON command per line. Both sides are this crate,
//! so the format only has to agree with itself (the whole stack is updated
//! together).
use serde_json::{Value, json};

/// Prefix of a worker event line on stdout.
pub(crate) const EVENT_PREFIX: &str = "MAP_EVENT ";
/// Prefix of the `--plan` result line (crate::plan::print).
pub(crate) const PLAN_PREFIX: &str = "MAP_PLAN_JSON ";

/// One level (zoom, or the buildings chunk set) of a running phase.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LevelSnap {
    pub label: String,
    pub planned: u64,
    /// Not yet saved when the phase started.
    pub pending: u64,
    /// Fetched (or confirmed unavailable) so far this run.
    pub fetched: u64,
}

/// A running phase's counters, sent a few times a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ProgressSnap {
    pub phase: String,
    pub unit: String,
    pub levels: Vec<LevelSnap>,
    pub current: usize,
    pub failed: u64,
    pub retrying: u64,
    pub downloaded: u64,
    pub written: u64,
    pub elapsed_s: f64,
    pub route: String,
    pub source: String,
    pub disk_free: Option<u64>,
    pub reserve: u64,
}

impl ProgressSnap {
    pub(crate) fn planned(&self) -> u64 {
        self.levels.iter().map(|l| l.planned).sum()
    }
    pub(crate) fn pending(&self) -> u64 {
        self.levels.iter().map(|l| l.pending).sum()
    }
    pub(crate) fn fetched(&self) -> u64 {
        self.levels.iter().map(|l| l.fetched).sum()
    }
}

impl From<&crate::progress::Snapshot> for ProgressSnap {
    fn from(s: &crate::progress::Snapshot) -> Self {
        Self {
            phase: s.phase.clone(),
            unit: s.unit.clone(),
            levels: s
                .levels
                .iter()
                .enumerate()
                .map(|(i, l)| LevelSnap {
                    label: l.label.clone(),
                    planned: l.planned,
                    pending: l.pending,
                    fetched: s.fetched.get(i).copied().unwrap_or(0),
                })
                .collect(),
            current: s.current,
            failed: s.failed,
            retrying: s.retrying,
            downloaded: s.downloaded,
            written: s.written,
            elapsed_s: s.elapsed_s,
            route: s.route.clone(),
            source: s.source.clone(),
            disk_free: s.disk_free,
            reserve: s.reserve,
        }
    }
}

/// The up-front scan of saved tiles (planning and each phase's start).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ScanSnap {
    pub checked: u64,
    pub total: u64,
    pub elapsed_s: f64,
    /// (layer, found, planned)
    pub layers: Vec<(String, u64, u64)>,
}

/// A tile or chunk that used up its normal retry budget.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FailureEvent {
    pub id: u64,
    pub phase: String,
    /// e.g. "tile 12/1180/1517", "chunk 12/1150/1505".
    pub item: String,
    pub reason: String,
    /// Attempts in one retry budget.
    pub attempts: u32,
    /// How many times the item has used up its budget.
    pub round: u32,
    /// Failures with the same phase and category are "similar".
    pub category: String,
}

impl FailureEvent {
    pub(crate) fn similar_key(&self) -> String {
        format!("{}: {}", self.phase, self.category)
    }
}

/// A question with a few answers (e.g. migrate older data, prune).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AskEvent {
    pub id: u64,
    pub title: String,
    pub text: String,
    pub options: Vec<String>,
    pub default: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    Progress(ProgressSnap),
    Scan(ScanSnap),
    Log { warn: bool, text: String },
    Failure(FailureEvent),
    Ask(AskEvent),
}

fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}
fn s(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl Event {
    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Progress(p) => json!({
                "t": "progress",
                "phase": p.phase,
                "unit": p.unit,
                "levels": p.levels.iter().map(|l| json!([l.label, l.planned, l.pending, l.fetched])).collect::<Vec<_>>(),
                "current": p.current,
                "failed": p.failed,
                "retrying": p.retrying,
                "downloaded": p.downloaded,
                "written": p.written,
                "elapsed_s": p.elapsed_s,
                "route": p.route,
                "source": p.source,
                "disk_free": p.disk_free,
                "reserve": p.reserve,
            }),
            Self::Scan(s) => json!({
                "t": "scan",
                "checked": s.checked,
                "total": s.total,
                "elapsed_s": s.elapsed_s,
                "layers": s.layers.iter().map(|(n, f, p)| json!([n, f, p])).collect::<Vec<_>>(),
            }),
            Self::Log { warn, text } => json!({"t": "log", "warn": warn, "text": text}),
            Self::Failure(f) => json!({
                "t": "failure",
                "id": f.id,
                "phase": f.phase,
                "item": f.item,
                "reason": f.reason,
                "attempts": f.attempts,
                "round": f.round,
                "category": f.category,
            }),
            Self::Ask(a) => json!({
                "t": "ask",
                "id": a.id,
                "title": a.title,
                "text": a.text,
                "options": a.options,
                "default": a.default,
            }),
        }
    }

    pub(crate) fn to_line(&self) -> String {
        format!("{EVENT_PREFIX}{}", self.to_json())
    }

    /// An event line from a worker's stdout, or None for ordinary text.
    pub(crate) fn parse_line(line: &str) -> Option<Self> {
        Self::from_json(&serde_json::from_str(line.strip_prefix(EVENT_PREFIX)?).ok()?)
    }

    pub(crate) fn from_json(v: &Value) -> Option<Self> {
        Some(match v.get("t")?.as_str()? {
            "progress" => Self::Progress(ProgressSnap {
                phase: s(v, "phase"),
                unit: s(v, "unit"),
                levels: v
                    .get("levels")?
                    .as_array()?
                    .iter()
                    .map(|l| {
                        Some(LevelSnap {
                            label: l.get(0)?.as_str()?.to_owned(),
                            planned: l.get(1)?.as_u64()?,
                            pending: l.get(2)?.as_u64()?,
                            fetched: l.get(3)?.as_u64()?,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?,
                current: u(v, "current") as usize,
                failed: u(v, "failed"),
                retrying: u(v, "retrying"),
                downloaded: u(v, "downloaded"),
                written: u(v, "written"),
                elapsed_s: v.get("elapsed_s").and_then(Value::as_f64).unwrap_or(0.0),
                route: s(v, "route"),
                source: s(v, "source"),
                disk_free: v.get("disk_free").and_then(Value::as_u64),
                reserve: u(v, "reserve"),
            }),
            "scan" => Self::Scan(ScanSnap {
                checked: u(v, "checked"),
                total: u(v, "total"),
                elapsed_s: v.get("elapsed_s").and_then(Value::as_f64).unwrap_or(0.0),
                layers: v
                    .get("layers")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|l| {
                                Some((
                                    l.get(0)?.as_str()?.to_owned(),
                                    l.get(1)?.as_u64()?,
                                    l.get(2)?.as_u64()?,
                                ))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            }),
            "log" => Self::Log {
                warn: v.get("warn").and_then(Value::as_bool).unwrap_or(false),
                text: s(v, "text"),
            },
            "failure" => Self::Failure(FailureEvent {
                id: v.get("id")?.as_u64()?,
                phase: s(v, "phase"),
                item: s(v, "item"),
                reason: s(v, "reason"),
                attempts: u(v, "attempts") as u32,
                round: u(v, "round") as u32,
                category: s(v, "category"),
            }),
            "ask" => Self::Ask(AskEvent {
                id: v.get("id")?.as_u64()?,
                title: s(v, "title"),
                text: s(v, "text"),
                options: v
                    .get("options")?
                    .as_array()?
                    .iter()
                    .filter_map(|o| o.as_str().map(str::to_owned))
                    .collect(),
                default: u(v, "default") as usize,
            }),
            _ => return None,
        })
    }
}

/// Where downloads go: the normal route, the auto-detected default-route
/// interface, or one named interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RouteChoice {
    Normal,
    Auto,
    Interface(String),
}

impl RouteChoice {
    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim() {
            "" | "normal" => Self::Normal,
            "auto" => Self::Auto,
            name => Self::Interface(name.to_owned()),
        }
    }
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Normal => "normal",
            Self::Auto => "auto",
            Self::Interface(name) => name,
        }
    }
}

/// The operator's answer to a failure prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    RetryNow,
    RetryLater,
    /// Switch this run's downloads to that route, then retry now.
    Route(RouteChoice),
    Skip,
    SkipSimilar,
    Quit,
}

impl Action {
    fn name(&self) -> &'static str {
        match self {
            Self::RetryNow => "retry_now",
            Self::RetryLater => "retry_later",
            Self::Route(_) => "route",
            Self::Skip => "skip",
            Self::SkipSimilar => "skip_similar",
            Self::Quit => "quit",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Command {
    Decide {
        id: u64,
        action: Action,
    },
    Answer {
        id: u64,
        choice: usize,
    },
    /// Stop admitting work, commit what is in flight, exit 130.
    Stop,
    /// Exit at once (second Ctrl-C); committed batches are kept.
    Abort,
    /// A live setting (crate::live::apply).
    Set {
        key: String,
        value: String,
    },
}

impl Command {
    pub(crate) fn to_line(&self) -> String {
        let v = match self {
            Self::Decide { id, action } => {
                let mut v = json!({"t": "decide", "id": id, "action": action.name()});
                if let Action::Route(route) = action {
                    v["route"] = json!(route.as_str());
                }
                v
            }
            Self::Answer { id, choice } => json!({"t": "answer", "id": id, "choice": choice}),
            Self::Stop => json!({"t": "stop"}),
            Self::Abort => json!({"t": "abort"}),
            Self::Set { key, value } => json!({"t": "set", "key": key, "value": value}),
        };
        v.to_string()
    }

    pub(crate) fn parse(line: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(line.trim()).ok()?;
        Some(match v.get("t")?.as_str()? {
            "decide" => Self::Decide {
                id: v.get("id")?.as_u64()?,
                action: match v.get("action")?.as_str()? {
                    "retry_now" => Action::RetryNow,
                    "retry_later" => Action::RetryLater,
                    "route" => Action::Route(RouteChoice::parse(v.get("route")?.as_str()?)),
                    "skip" => Action::Skip,
                    "skip_similar" => Action::SkipSimilar,
                    "quit" => Action::Quit,
                    _ => return None,
                },
            },
            "answer" => Self::Answer {
                id: v.get("id")?.as_u64()?,
                choice: v.get("choice")?.as_u64()? as usize,
            },
            "stop" => Self::Stop,
            "abort" => Self::Abort,
            "set" => Self::Set {
                key: s(&v, "key"),
                value: s(&v, "value"),
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_round_trip_through_their_lines() {
        let events = vec![
            Event::Progress(ProgressSnap {
                phase: "terrain".into(),
                unit: "tiles".into(),
                levels: vec![LevelSnap {
                    label: "z3".into(),
                    planned: 64,
                    pending: 10,
                    fetched: 4,
                }],
                current: 0,
                failed: 1,
                retrying: 2,
                downloaded: 3,
                written: 4,
                elapsed_s: 1.5,
                route: "direct via eth1".into(),
                source: "lz4.overpass-api.de".into(),
                disk_free: Some(9),
                reserve: 7,
            }),
            Event::Scan(ScanSnap {
                checked: 5,
                total: 9,
                elapsed_s: 0.5,
                layers: vec![("imagery".into(), 3, 9)],
            }),
            Event::Log {
                warn: true,
                text: "HTTP 502".into(),
            },
            Event::Failure(FailureEvent {
                id: 4,
                phase: "buildings".into(),
                item: "chunk 12/1/2".into(),
                reason: "HTTP 502 Bad Gateway".into(),
                attempts: 8,
                round: 1,
                category: "HTTP 502".into(),
            }),
            Event::Ask(AskEvent {
                id: 1,
                title: "t".into(),
                text: "x".into(),
                options: vec!["Yes".into(), "No".into()],
                default: 1,
            }),
        ];
        for event in events {
            assert_eq!(
                Event::parse_line(&event.to_line()),
                Some(event.clone()),
                "{event:?}"
            );
        }
        assert_eq!(Event::parse_line("z=3: fetching"), None);
        assert_eq!(Event::parse_line("MAP_EVENT {broken"), None);
    }

    #[test]
    fn commands_round_trip() {
        for command in [
            Command::Decide {
                id: 3,
                action: Action::RetryNow,
            },
            Command::Decide {
                id: 3,
                action: Action::RetryLater,
            },
            Command::Decide {
                id: 3,
                action: Action::Route(RouteChoice::Interface("eth1".into())),
            },
            Command::Decide {
                id: 3,
                action: Action::Route(RouteChoice::Normal),
            },
            Command::Decide {
                id: 3,
                action: Action::Skip,
            },
            Command::Decide {
                id: 3,
                action: Action::SkipSimilar,
            },
            Command::Decide {
                id: 3,
                action: Action::Quit,
            },
            Command::Answer { id: 2, choice: 1 },
            Command::Stop,
            Command::Abort,
            Command::Set {
                key: "concurrency".into(),
                value: "32".into(),
            },
        ] {
            assert_eq!(
                Command::parse(&command.to_line()),
                Some(command.clone()),
                "{command:?}"
            );
        }
        assert_eq!(Command::parse("{\"t\":\"nope\"}"), None);
        assert_eq!(RouteChoice::parse(""), RouteChoice::Normal);
        assert_eq!(RouteChoice::parse("auto"), RouteChoice::Auto);
    }
}
