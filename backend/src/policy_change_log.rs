//! A rate-limited log of command availability changes: which command went
//! locked or unlocked, and the reason before and after (the reason names the
//! input that changed: proximity, the router check, a gate). Diagnostics only;
//! it never changes a decision.
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// At most one line per command in this window; later changes in it are
/// counted and reported with the next line.
pub(crate) const WINDOW: Duration = Duration::from_secs(10);

struct Entry {
    enabled: bool,
    reason: Option<String>,
    logged_at: Option<Instant>,
    suppressed: u32,
}

static LAST: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);

fn word(enabled: bool) -> &'static str {
    if enabled { "unlocked" } else { "locked" }
}

/// The line to log for this observation, if any (`now` injected for tests).
pub(crate) fn change_line(
    command: &str,
    enabled: bool,
    reason: Option<&str>,
    now: Instant,
) -> Option<String> {
    let mut slot = LAST.lock().unwrap_or_else(|poison| poison.into_inner());
    let map = slot.get_or_insert_with(HashMap::new);
    let reason = reason.filter(|r| !r.is_empty()).map(str::to_owned);
    let Some(entry) = map.get_mut(command) else {
        map.insert(
            command.to_owned(),
            Entry {
                enabled,
                reason,
                logged_at: None,
                suppressed: 0,
            },
        );
        return None;
    };
    if entry.enabled == enabled && entry.reason == reason {
        return None;
    }
    let line = format!(
        "Command availability: {command} {} -> {} (reason: {} -> {})",
        word(entry.enabled),
        word(enabled),
        entry.reason.as_deref().unwrap_or("none"),
        reason.as_deref().unwrap_or("none"),
    );
    entry.enabled = enabled;
    entry.reason = reason;
    if entry
        .logged_at
        .is_some_and(|at| now.saturating_duration_since(at) < WINDOW)
    {
        entry.suppressed = entry.suppressed.saturating_add(1);
        return None;
    }
    let suppressed = std::mem::take(&mut entry.suppressed);
    entry.logged_at = Some(now);
    Some(if suppressed > 0 {
        format!(
            "{line}; {suppressed} more changes in the last {} s",
            WINDOW.as_secs()
        )
    } else {
        line
    })
}

/// Notes one command's availability as published.
pub(crate) fn note(command: &str, enabled: bool, reason: Option<&str>) {
    if let Some(line) = change_line(command, enabled, reason, Instant::now()) {
        log::info!("{line}");
    }
}

/// Notes every control of a published action policy.
pub(crate) fn note_policy(policy: &crate::sequences::ActionPolicyMsg) {
    for control in &policy.controls {
        note(
            &control.cmd,
            control.enabled,
            control.disabled_reason.as_deref(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_changes_with_both_reasons_and_rate_limits_flapping() {
        let t = Instant::now();
        let cmd = "TestCommandFlap";
        assert_eq!(
            change_line(cmd, true, None, t),
            None,
            "first sight is the baseline"
        );
        assert_eq!(change_line(cmd, true, None, t), None, "no change");
        assert_eq!(
            change_line(cmd, false, Some("router busy"), t).as_deref(),
            Some(
                "Command availability: TestCommandFlap unlocked -> locked (reason: none -> router busy)"
            )
        );
        // Flapping inside the window is counted, not logged.
        assert_eq!(
            change_line(cmd, true, None, t + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            change_line(cmd, false, Some("router busy"), t + Duration::from_secs(2)),
            None
        );
        let next = change_line(cmd, true, None, t + WINDOW + Duration::from_secs(1)).unwrap();
        assert!(next.contains("locked -> unlocked"), "{next}");
        assert!(next.ends_with("2 more changes in the last 10 s"), "{next}");
    }
}
