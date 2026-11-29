//! Settings a running phase takes without restarting: tile concurrency (up
//! to the value the phase started with, which sized its file limits), the
//! bandwidth cap and the route (crate::network::set_route_override). The
//! session's settings screen sends them (crate::events).
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::{Semaphore, SemaphorePermit};

struct Gate {
    permits: Semaphore,
    cap: usize,
    current: AtomicUsize,
}

static GATE: OnceLock<Gate> = OnceLock::new();

/// Sets the phase's concurrency (its ceiling for live changes).
pub(crate) fn init_concurrency(n: usize) {
    let n = n.max(1);
    let _ = GATE.set(Gate {
        permits: Semaphore::new(n),
        cap: n,
        current: AtomicUsize::new(n),
    });
}

/// One download slot; None (no limit here) before init_concurrency.
pub(crate) async fn slot() -> Option<SemaphorePermit<'static>> {
    GATE.get()?.permits.acquire().await.ok()
}

/// Changes the concurrency; returns the value applied (clamped to 1..=cap).
pub(crate) fn set_concurrency(n: usize) -> Option<usize> {
    let gate = GATE.get()?;
    let n = n.clamp(1, gate.cap);
    let old = gate.current.swap(n, Ordering::Relaxed);
    if n > old {
        gate.permits.add_permits(n - old);
    } else if n < old {
        let mut owed = (old - n) - gate.permits.forget_permits(old - n);
        // Slots in use are retired as their tiles finish.
        if owed > 0
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                while owed > 0 {
                    match gate.permits.acquire().await {
                        Ok(permit) => permit.forget(),
                        Err(_) => break,
                    }
                    owed -= 1;
                }
            });
        }
    }
    Some(n)
}

#[cfg(test)]
pub(crate) fn concurrency() -> Option<(usize, usize)> {
    GATE.get()
        .map(|g| (g.current.load(Ordering::Relaxed), g.cap))
}

fn bandwidth() -> &'static Mutex<Option<f64>> {
    static BANDWIDTH: OnceLock<Mutex<Option<f64>>> = OnceLock::new();
    BANDWIDTH.get_or_init(|| Mutex::new(None))
}

/// The live bandwidth cap in MiB/s if one was set (<= 0: no cap).
pub(crate) fn bandwidth_override() -> Option<f64> {
    *bandwidth().lock().unwrap()
}

/// Applies a live setting from the session; returns what happened.
pub(crate) fn apply(key: &str, value: &str) -> String {
    match key {
        "concurrency" => match value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 1.0)
        {
            Some(n) => match set_concurrency(n as usize) {
                Some(applied) if applied < n as usize => {
                    format!(
                        "Concurrency {applied} now (this phase started at {applied}; {} applies from the next phase).",
                        n as usize
                    )
                }
                Some(applied) => format!("Concurrency {applied} now."),
                None => format!("Concurrency {} applies from the next phase.", n as usize),
            },
            None => format!("Ignored concurrency {value:?}."),
        },
        "bandwidth" => match value.trim().parse::<f64>().ok().filter(|v| v.is_finite()) {
            Some(cap) => {
                *bandwidth().lock().unwrap() = Some(cap);
                if cap > 0.0 {
                    format!("Bandwidth cap {cap} MiB/s now.")
                } else {
                    "Bandwidth cap off now.".to_owned()
                }
            }
            None => format!("Ignored bandwidth {value:?}."),
        },
        "interface" => match crate::network::set_route_override(
            crate::session::protocol::RouteChoice::parse(value),
        ) {
            Ok(label) => format!("Downloads now use {label}."),
            Err(error) => format!("Route unchanged: {error:#}"),
        },
        other => format!("Setting {other} applies from the next phase."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrency_changes_live_within_the_starting_ceiling() {
        assert_eq!(set_concurrency(4), None);
        init_concurrency(8);
        assert_eq!(concurrency(), Some((8, 8)));
        let held = slot().await.unwrap();
        assert_eq!(set_concurrency(100), Some(8));
        assert_eq!(set_concurrency(2), Some(2));
        // One slot is held: one permit is free now, the held one retires later.
        assert_eq!(GATE.get().unwrap().permits.available_permits(), 1);
        drop(held);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(GATE.get().unwrap().permits.available_permits(), 2);
        assert_eq!(set_concurrency(5), Some(5));
        assert_eq!(GATE.get().unwrap().permits.available_permits(), 5);
        assert!(apply("concurrency", "3").starts_with("Concurrency 3 now"));
        assert!(apply("bandwidth", "0").contains("off"));
        assert_eq!(bandwidth_override(), Some(0.0));
        assert!(apply("bandwidth", "1.5").contains("1.5 MiB/s"));
        assert!(apply("prune", "off").contains("next phase"));
    }
}
