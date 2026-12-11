//! Overpass host failover for the buildings download: an ordered list of
//! public instances, each chunk moved to the next host at once on a busy,
//! broken or slow answer, a short capped backoff only after every host failed
//! the chunk, and a cool-down for a host that keeps failing.
//!
//! One request is in flight at a time for the whole phase (so at most one per
//! host), each bounded by a per-request timeout, with at least the request gap
//! between two requests to the same host.
use super::*;
use std::time::Instant;

/// The default hosts, in order of preference (checked 2026-12-07 with a tiny
/// building query: both answer the same Overpass JSON, from two machines).
pub(crate) const DEFAULT_OVERPASS_URLS: &[&str] = &[
    "https://overpass-api.de/api/interpreter",
    "https://lz4.overpass-api.de/api/interpreter",
];
/// The host list (comma or whitespace separated); the settings screen and
/// `download_map.py --overpass-url` set it.
pub(crate) const URLS_ENV: &str = "MAP_BUILDINGS_OVERPASS_URLS";
/// The older single-host variable, still honoured when URLS_ENV is unset.
const URL_ENV: &str = "MAP_BUILDINGS_OVERPASS_URL";
/// Longest wait between two rounds over every host, Retry-After included.
pub(crate) const RETRY_CAP: Duration = Duration::from_secs(60);
/// Rounds over every host before the chunk waits for its decision (crate::failures).
pub(crate) const MAX_ROUNDS: u32 = 8;

/// The configured host URLs, in order (empty settings mean the defaults).
pub(crate) fn overpass_urls() -> Vec<String> {
    let get = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
    match get(URLS_ENV).or_else(|| get(URL_ENV)) {
        Some(list) => parse_urls(&list),
        None => DEFAULT_OVERPASS_URLS
            .iter()
            .map(|u| (*u).to_owned())
            .collect(),
    }
}

/// Splits a host list on commas and whitespace, dropping repeats.
pub(crate) fn parse_urls(list: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for url in list.split(|c: char| c == ',' || c.is_whitespace()) {
        let url = url.trim();
        if !url.is_empty() && !out.iter().any(|u| u == url) {
            out.push(url.to_owned());
        }
    }
    out
}

/// Checks a host list (the settings screen's validator).
pub(crate) fn validate_urls(list: &str) -> std::result::Result<(), String> {
    for url in parse_urls(list) {
        if !(url.starts_with("https://") || url.starts_with("http://"))
            || host_name(&url).is_empty()
        {
            return Err(format!("{url}: not an http(s) URL"));
        }
    }
    Ok(())
}

/// The host part of a URL, for logs and the UI ("lz4.overpass-api.de").
pub(crate) fn host_name(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?']).next().unwrap_or(rest)
}

/// The waits and limits of the failover.
#[derive(Clone, Debug)]
pub(crate) struct Policy {
    /// A request with no complete reply by then counts as a slow host.
    pub request_timeout: Duration,
    /// First wait after a round in which every host failed; doubles per round.
    pub retry_base: Duration,
    /// Longest wait between rounds (Retry-After included).
    pub retry_cap: Duration,
    /// Consecutive failures that mark a host unhealthy.
    pub unhealthy_after: u32,
    /// How long an unhealthy host is passed over.
    pub cooldown: Duration,
    /// Smallest gap between two requests to the same host.
    pub gap: Duration,
    pub max_rounds: u32,
}

impl Policy {
    /// The defaults with `MAP_BUILDINGS_REQUEST_TIMEOUT_S` (90),
    /// `MAP_BUILDINGS_RETRY_BASE_S` (5) and `MAP_BUILDINGS_HOST_COOLDOWN_S` (300).
    pub(crate) fn from_env() -> Self {
        let secs = |key: &str, default: f64, max: f64| {
            let v = std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default);
            Duration::from_secs_f64(v.min(max))
        };
        Self {
            request_timeout: secs("MAP_BUILDINGS_REQUEST_TIMEOUT_S", 90.0, 600.0)
                .max(Duration::from_secs(1)),
            retry_base: secs("MAP_BUILDINGS_RETRY_BASE_S", 5.0, 60.0),
            retry_cap: RETRY_CAP,
            unhealthy_after: 3,
            cooldown: secs("MAP_BUILDINGS_HOST_COOLDOWN_S", 300.0, 3600.0),
            gap: REQUEST_GAP,
            max_rounds: MAX_ROUNDS,
        }
    }

    /// The wait after round `round` (1-based) failed on every host: the base
    /// doubling per round, at least the shortest Retry-After, never above the cap.
    pub(crate) fn round_wait(&self, round: u32, retry_after: Option<Duration>) -> Duration {
        let doubled = self
            .retry_base
            .saturating_mul(1u32 << round.saturating_sub(1).min(16));
        doubled
            .max(retry_after.unwrap_or_default())
            .min(self.retry_cap)
    }
}

/// One host's health.
#[derive(Clone, Debug, Default)]
struct Health {
    failures: u32,
    /// Passed over until then (cool-down or Retry-After).
    resting_until: Option<Instant>,
    last_request: Option<Instant>,
}

/// The hosts in order of preference and their health (one run).
pub(crate) struct Hosts {
    urls: Vec<String>,
    health: Vec<Health>,
}

impl Hosts {
    pub(crate) fn new(urls: Vec<String>) -> Self {
        let health = vec![Health::default(); urls.len()];
        Self { urls, health }
    }
    pub(crate) fn url(&self, i: usize) -> &str {
        &self.urls[i]
    }
    pub(crate) fn name(&self, i: usize) -> &str {
        host_name(&self.urls[i])
    }
    pub(crate) fn len(&self) -> usize {
        self.urls.len()
    }
    pub(crate) fn resting(&self, i: usize, now: Instant) -> bool {
        self.health[i].resting_until.is_some_and(|t| t > now)
    }
    /// "a, b" for the start-of-phase line.
    pub(crate) fn names(&self) -> String {
        (0..self.len())
            .map(|i| self.name(i))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The next host for this round: the first untried one that is not
    /// resting; when every host rests and none was tried, the one back soonest.
    fn pick(&self, tried: &[bool], now: Instant) -> Option<usize> {
        if let Some(i) = (0..self.len()).find(|&i| !tried[i] && !self.resting(i, now)) {
            return Some(i);
        }
        if tried.iter().any(|t| *t) {
            return None;
        }
        (0..self.len()).min_by_key(|&i| self.health[i].resting_until)
    }

    fn succeeded(&mut self, i: usize) {
        self.health[i].failures = 0;
        self.health[i].resting_until = None;
    }

    /// Records a failure; returns the cool-down when the host just became unhealthy.
    fn failed(
        &mut self,
        i: usize,
        retry_after: Option<Duration>,
        policy: &Policy,
        now: Instant,
    ) -> Option<Duration> {
        let h = &mut self.health[i];
        if let Some(wait) = retry_after {
            let until = now + wait.min(policy.cooldown);
            h.resting_until = Some(h.resting_until.map_or(until, |t| t.max(until)));
        }
        h.failures += 1;
        if h.failures < policy.unhealthy_after.max(1) {
            return None;
        }
        h.failures = 0;
        let until = now + policy.cooldown;
        h.resting_until = Some(h.resting_until.map_or(until, |t| t.max(until)));
        Some(policy.cooldown)
    }
}

/// What fetching one chunk came to.
pub(crate) enum Fetch {
    /// The footprints and the host that answered.
    Fetched(Vec<Footprint>, usize),
    /// Too big for one answer (or every host too slow for it): split it.
    Split(String),
    /// Every round failed; the last reason.
    Exhausted(String),
}

/// One host's failed answer: why, its Retry-After, whether it says "too slow
/// or too big" (a chunk that only gets those splits) and whether it is the
/// host's fault (counts toward its cool-down).
struct Failure {
    reason: String,
    retry_after: Option<Duration>,
    slow: bool,
    host_fault: bool,
}

impl Failure {
    fn host(reason: String, retry_after: Option<Duration>, slow: bool) -> Self {
        Self {
            reason,
            retry_after,
            slow,
            host_fault: true,
        }
    }
}

/// Fetches one chunk, moving to the next host on every failure and backing
/// off (capped) only after a round in which every host failed. `client` gives
/// the client for the next request (it follows the operator's route override).
pub(crate) async fn fetch_chunk(
    hosts: &mut Hosts,
    policy: &Policy,
    client: &mut dyn FnMut() -> Result<reqwest::Client>,
    chunk: (u32, u32, u32),
    bounds: Bounds,
    can_split: bool,
    log: &dyn Fn(String),
) -> Result<Fetch> {
    let counters = crate::progress::counters();
    let label = format!("Buildings chunk {}/{}/{}", chunk.0, chunk.1, chunk.2);
    let mut last = String::from("no Overpass host configured");
    for round in 1..=policy.max_rounds.max(1) {
        let mut tried = vec![false; hosts.len()];
        let mut all_slow = true;
        let mut retry_after: Option<Duration> = None;
        while let Some(i) = hosts.pick(&tried, Instant::now()) {
            tried[i] = true;
            // Politeness per host: never two requests closer than the gap.
            if let Some(at) = hosts.health[i].last_request {
                let wait = policy.gap.saturating_sub(at.elapsed());
                if !wait.is_zero() && !pause(wait).await {
                    return Err(crate::progress::Stopped.into());
                }
            }
            counters.set_source(hosts.name(i));
            let client = client()?;
            hosts.health[i].last_request = Some(Instant::now());
            let answer = tokio::select! {
                biased;
                () = crate::progress::stopped() => return Err(crate::progress::Stopped.into()),
                a = tokio::time::timeout(policy.request_timeout, request(&client, hosts.url(i), bounds)) => a,
            };
            let failure = match answer {
                Err(_) => Failure::host(
                    format!("no reply within {} s", policy.request_timeout.as_secs()),
                    None,
                    true,
                ),
                Ok(Err(e)) => Failure::host(format!("{e:#}"), None, false),
                Ok(Ok(Reply::Busy(reason, after))) => Failure::host(reason, after, false),
                Ok(Ok(Reply::Slow(reason))) => Failure::host(reason, None, true),
                Ok(Ok(Reply::Split(reason))) if can_split => return Ok(Fetch::Split(reason)),
                Ok(Ok(Reply::Split(reason))) => Failure {
                    reason,
                    retry_after: None,
                    slow: true,
                    host_fault: false,
                },
                Ok(Ok(Reply::Body(body))) => {
                    counters.add_downloaded(body.len());
                    match parse_overpass(&body) {
                        Ok(list) => {
                            hosts.succeeded(i);
                            return Ok(Fetch::Fetched(list, i));
                        }
                        Err(e) if e.is::<SplitNeeded>() && can_split => {
                            return Ok(Fetch::Split(e.to_string()));
                        }
                        Err(e) if e.is::<SplitNeeded>() => Failure {
                            reason: e.to_string(),
                            retry_after: None,
                            slow: true,
                            host_fault: false,
                        },
                        // HTML error pages with 200, truncated JSON: a broken host.
                        Err(e) => Failure::host(format!("{e:#}"), None, false),
                    }
                }
            };
            all_slow &= failure.slow;
            if let Some(after) = failure.retry_after {
                retry_after = Some(retry_after.map_or(after, |r: Duration| r.min(after)));
            }
            let cooled = failure
                .host_fault
                .then(|| hosts.failed(i, failure.retry_after, policy, Instant::now()));
            last = format!("{}: {}", hosts.name(i), failure.reason);
            let next = hosts.pick(&tried, Instant::now());
            log(match next {
                Some(n) => format!("{label}: {last}; trying {} now", hosts.name(n)),
                None => format!("{label}: {last}"),
            });
            if let Some(Some(cooldown)) = cooled {
                log(format!(
                    "Buildings: {} failed {} times in a row; passing over it for {} s",
                    hosts.name(i),
                    policy.unhealthy_after,
                    cooldown.as_secs()
                ));
            }
        }
        if all_slow && can_split && tried.iter().any(|t| *t) {
            return Ok(Fetch::Split(format!(
                "every host timed out or could not answer it whole (last {last})"
            )));
        }
        if round == policy.max_rounds.max(1) {
            break;
        }
        let wait = policy.round_wait(round, retry_after);
        log(format!(
            "{label}: every Overpass host failed (round {round} of {}); retrying in {} s",
            policy.max_rounds,
            wait.as_secs_f64().ceil() as u64
        ));
        let _retrying = counters.retrying();
        if !pause(wait).await {
            return Err(crate::progress::Stopped.into());
        }
    }
    Ok(Fetch::Exhausted(format!("{last} (every host failed)")))
}

#[cfg(test)]
#[path = "failover_tests.rs"]
mod tests;
