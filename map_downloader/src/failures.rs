//! What happens to a tile or buildings chunk that used up its normal retry
//! budget (40 attempts per tile, 8 per chunk).
//!
//! In the terminal UI (crate::events) the item pauses (other work goes on) and
//! the operator picks: retry now, retry later (requeued at the end of the
//! level), switch the run to another interface or the normal route and retry,
//! skip it, skip every similar failure this run, or quit cleanly.
//!
//! Without the UI, `MAP_ON_FAILURE` (`download_map.py --on-failure`) decides:
//! - `quit` (default, the downloader's long-standing behaviour): requeue the
//!   item once at the end of its level; if it fails again the phase fails
//!   after the level and the run stops (committed data is kept);
//! - `skip`: requeue once, then skip it; the phase completes without it,
//!   skips pruning and the run exits with EXIT_INCOMPLETE;
//! - `retry`: requeue it up to RETRY_POLICY_ROUNDS times, then as `quit`.
use crate::session::protocol::{Action, FailureEvent};
use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Exit status of a phase (and a run) that finished with skipped items.
pub(crate) const EXIT_INCOMPLETE: i32 = 3;
/// Requeue rounds of the `retry` policy.
pub(crate) const RETRY_POLICY_ROUNDS: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Policy {
    Quit,
    Skip,
    Retry,
}

impl Policy {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        Ok(match raw.trim().to_ascii_lowercase().as_str() {
            "" | "quit" => Self::Quit,
            "skip" => Self::Skip,
            "retry" => Self::Retry,
            other => bail!("MAP_ON_FAILURE must be quit, skip or retry (got {other:?})"),
        })
    }
    pub(crate) fn configured() -> Self {
        std::env::var("MAP_ON_FAILURE")
            .ok()
            .and_then(|v| Self::parse(&v).ok())
            .unwrap_or(Self::Quit)
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Skip => "skip",
            Self::Retry => "retry",
        }
    }
}

/// What the caller does with the item next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum After {
    /// Fetch it again now with a fresh budget.
    Retry,
    /// Put it at the end of the level's queue.
    Requeue,
    /// Leave it out of this run; the phase completes without it.
    Skip,
    /// Give up on it; the phase fails (the long-standing behaviour).
    Fail,
    /// The operator stopped the run (already requested).
    Quit,
}

/// The non-interactive decision for an item that used up its budget for the
/// `round`-th time.
pub(crate) fn policy_after(policy: Policy, round: u32) -> After {
    match policy {
        Policy::Quit if round <= 1 => After::Requeue,
        Policy::Quit => After::Fail,
        Policy::Skip if round <= 1 => After::Requeue,
        Policy::Skip => After::Skip,
        Policy::Retry if round <= RETRY_POLICY_ROUNDS => After::Requeue,
        Policy::Retry => After::Fail,
    }
}

/// A short class of failure: "HTTP 502", "timeout", "connection", "DNS",
/// "invalid response" or "error". Same phase and class are "similar".
pub(crate) fn category(reason: &str) -> String {
    let lower = reason.to_ascii_lowercase();
    if let Some(at) = lower.find("http ") {
        let code: String = lower[at + 5..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if code.len() == 3 {
            return format!("HTTP {code}");
        }
    }
    let class = if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("no answer within")
    {
        "timeout"
    } else if lower.contains("dns") || lower.contains("resolve") || lower.contains("lookup") {
        "DNS"
    } else if lower.contains("connect")
        || lower.contains("reset")
        || lower.contains("unreachable")
        || lower.contains("no such device")
    {
        "connection"
    } else if lower.contains("invalid") || lower.contains("decode") || lower.contains("json") {
        "invalid response"
    } else {
        "error"
    };
    class.to_owned()
}

fn reasons() -> &'static Mutex<HashMap<String, String>> {
    static REASONS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    REASONS.get_or_init(Mutex::default)
}

fn similar() -> &'static Mutex<HashSet<String>> {
    static SIMILAR: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SIMILAR.get_or_init(Mutex::default)
}

static SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Remembers why `item` last failed, for its prompt.
pub(crate) fn note_reason(item: &str, reason: &str) {
    reasons()
        .lock()
        .unwrap()
        .insert(item.to_owned(), reason.to_owned());
}

/// Items skipped this run (the phase is incomplete when nonzero).
pub(crate) fn skipped() -> u64 {
    SKIPPED.load(Ordering::Relaxed)
}

fn similar_key(phase: &str, category: &str) -> String {
    format!("{phase}: {category}")
}

fn describe(after: After) -> &'static str {
    match after {
        After::Retry => "retrying it now",
        After::Requeue => "requeued at the end of this level",
        After::Skip => "skipped for this run",
        After::Fail => "giving up on it; the phase fails after this level",
        After::Quit => "stopping the run",
    }
}

/// Decides what happens to `item` (e.g. "tile 12/1180/1517") of `phase`
/// after it used up its budget of `attempts` for the `round`-th time.
pub(crate) async fn after_exhausted(phase: &str, item: &str, attempts: u32, round: u32) -> After {
    let reason = reasons()
        .lock()
        .unwrap()
        .remove(item)
        .unwrap_or_else(|| "retry budget used up".to_owned());
    let class = category(&reason);
    let key = similar_key(phase, &class);
    let (after, how) = if similar().lock().unwrap().contains(&key) {
        (
            After::Skip,
            "similar failures are skipped this run".to_owned(),
        )
    } else if crate::events::enabled() {
        let event = FailureEvent {
            id: 0,
            phase: phase.to_owned(),
            item: item.to_owned(),
            reason: reason.clone(),
            attempts,
            round,
            category: class,
        };
        let after = match crate::events::ask_failure(event).await {
            Action::RetryNow => After::Retry,
            Action::RetryLater => After::Requeue,
            Action::Route(choice) => match crate::network::set_route_override(choice) {
                Ok(label) => {
                    crate::progress::log_line(format!(
                        "Downloads now use {label} (chosen for {phase} {item})."
                    ));
                    After::Retry
                }
                Err(error) => {
                    crate::progress::log_line(format!(
                        "Cannot switch route: {error:#}; {phase} {item} requeued."
                    ));
                    After::Requeue
                }
            },
            Action::Skip => After::Skip,
            Action::SkipSimilar => {
                similar().lock().unwrap().insert(key);
                After::Skip
            }
            Action::Quit => {
                crate::progress::request_stop();
                After::Quit
            }
        };
        (after, "operator".to_owned())
    } else {
        let policy = Policy::configured();
        (
            policy_after(policy, round),
            format!("--on-failure {}", policy.name()),
        )
    };
    if after == After::Skip {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
    }
    crate::progress::log_line(format!(
        "{phase} {item} failed {attempts} attempts{} ({reason}): {} ({how}).",
        if round > 1 {
            format!(" for the {} time", ordinal(round))
        } else {
            String::new()
        },
        describe(after)
    ));
    after
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// Ends a phase that skipped items: says so and exits EXIT_INCOMPLETE
/// (pruning is left for a complete run).
pub(crate) fn exit_if_incomplete(phase: &str) {
    let n = skipped();
    if n > 0 {
        crate::progress::log_line(format!(
            "{phase}: {n} item(s) skipped this run; everything else is saved. Pruning is left for a complete run; run again to fetch them."
        ));
        std::process::exit(EXIT_INCOMPLETE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_keep_the_old_two_pass_behaviour_by_default() {
        assert_eq!(policy_after(Policy::Quit, 1), After::Requeue);
        assert_eq!(policy_after(Policy::Quit, 2), After::Fail);
        assert_eq!(policy_after(Policy::Skip, 1), After::Requeue);
        assert_eq!(policy_after(Policy::Skip, 2), After::Skip);
        for round in 1..=RETRY_POLICY_ROUNDS {
            assert_eq!(policy_after(Policy::Retry, round), After::Requeue);
        }
        assert_eq!(
            policy_after(Policy::Retry, RETRY_POLICY_ROUNDS + 1),
            After::Fail
        );
        assert_eq!(Policy::parse("SKIP").unwrap(), Policy::Skip);
        assert_eq!(Policy::parse("").unwrap(), Policy::Quit);
        assert!(Policy::parse("later").is_err());
    }

    #[test]
    fn failures_are_classed_for_skip_similar() {
        assert_eq!(category("HTTP 502 Bad Gateway"), "HTTP 502");
        assert_eq!(category("Overpass HTTP 429 Too Many Requests"), "HTTP 429");
        assert_eq!(
            category("request or response body: operation timed out"),
            "timeout"
        );
        assert_eq!(
            category("error trying to connect: Connection refused"),
            "connection"
        );
        assert_eq!(category("dns error: failed to lookup address"), "DNS");
        assert_eq!(
            category("invalid PNG/JPEG tile response"),
            "invalid response"
        );
        assert_eq!(category("weird"), "error");
        assert_eq!(ordinal(2), "2nd");
        assert_eq!(ordinal(11), "11th");
    }

    #[tokio::test]
    async fn without_the_ui_the_policy_decides_and_the_reason_is_consumed() {
        note_reason("tile 1/0/0", "HTTP 503 Service Unavailable");
        assert_eq!(
            after_exhausted("imagery", "tile 1/0/0", 40, 1).await,
            After::Requeue
        );
        assert!(!reasons().lock().unwrap().contains_key("tile 1/0/0"));
        assert_eq!(
            after_exhausted("imagery", "tile 1/0/0", 40, 2).await,
            After::Fail
        );
    }
}
