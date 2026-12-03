//! Optional per-socket VPN bypass. Never changes routes or interface configuration.
//!
//! `MAP_DIRECT_INTERFACE=NAME|auto` binds every downloader socket (imagery,
//! terrain and the buildings' Overpass requests) to that interface with
//! `SO_BINDTODEVICE` on Linux (`IP_BOUND_IF` on macOS) through reqwest's
//! `interface()`. Only this process's sockets are affected: no routes, rules,
//! interfaces, DNS settings or other traffic change. Linux has allowed an
//! unprivileged process to bind a fresh socket to a device since 5.7 (older
//! kernels need `CAP_NET_RAW`); the interface needs a route to the internet
//! of its own (e.g. its DHCP default route, whatever its metric), because a
//! bound socket only uses routes through that device.
//!
//! The chosen interface is the only route unless `MAP_DIRECT_FALLBACK=1`
//! (`download_map.py --direct-fallback`): when direct requests keep failing,
//! direct requests pause for 30 s (the reason is shown in the progress
//! display) and then retry on the same interface. Without the opt-in a run
//! never moves its traffic onto the normal route (a VPN, say), which would
//! flood it and flap between routes. Host name lookups (a handful, cached by
//! crate::dns) use the system resolver.
use crate::session::protocol::RouteChoice;
use reqwest::{Client, Response, StatusCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const MAX_TILE_BYTES: usize = 512 * 1024;
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const DIRECT_TIMEOUT: Duration = Duration::from_secs(30);
const DIRECT_COOLDOWN_MS: u64 = 30_000;
const DIRECT_FAILURE_THRESHOLD: u8 = 3;
/// Startup probe attempts before an explicit direct-only run gives up.
const DIRECT_PROBE_ATTEMPTS: u32 = 3;

#[derive(Clone, Copy)]
struct Ticket {
    direct: bool,
    generation: u64,
}
#[derive(Default)]
struct Policy {
    generation: u64,
    failures: u8,
    retry_at: Option<u64>,
    probe: bool,
}
impl Policy {
    fn acquire(&mut self, now: u64) -> Ticket {
        let direct = match self.retry_at {
            None => true,
            Some(at) if now >= at && !self.probe => {
                self.probe = true;
                true
            }
            Some(_) => false,
        };
        Ticket {
            direct,
            generation: self.generation,
        }
    }
    fn success(&mut self, t: Ticket) -> bool {
        if !t.direct || t.generation != self.generation {
            return false;
        }
        self.failures = 0;
        let recovered = self.retry_at.take().is_some();
        if recovered {
            self.probe = false;
            self.generation = self.generation.wrapping_add(1);
        }
        recovered
    }
    fn failure(&mut self, t: Ticket, now: u64) -> bool {
        if !t.direct || t.generation != self.generation {
            return false;
        }
        self.failures = self.failures.saturating_add(1);
        if self.retry_at.is_some() || self.failures >= DIRECT_FAILURE_THRESHOLD {
            self.retry_at = Some(now.saturating_add(DIRECT_COOLDOWN_MS));
            self.probe = false;
            self.generation = self.generation.wrapping_add(1);
            return true;
        }
        false
    }
}
struct Health {
    state: Mutex<Policy>,
    started: Instant,
    /// The bound interface (for messages).
    interface: String,
    /// Whether failing direct requests may use the normal route.
    fallback: bool,
}
impl Health {
    fn new() -> Self {
        Self::bound("", true)
    }
    fn bound(interface: &str, fallback: bool) -> Self {
        Self {
            state: Mutex::new(Policy::default()),
            started: Instant::now(),
            interface: interface.to_owned(),
            fallback,
        }
    }
    /// Milliseconds until a paused direct route may be tried again (0: now).
    fn wait_ms(&self) -> u64 {
        let now = self.now();
        let state = self.lock();
        match state.retry_at {
            Some(at) if now < at => at - now,
            // Cooled down but another request holds the one probe.
            Some(_) if state.probe => 200,
            _ => 0,
        }
    }
    fn now(&self) -> u64 {
        self.started.elapsed().as_millis().min(u64::MAX as u128) as u64
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Policy> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}
// Own a direct attempt through body completion. Cancellation releases a half-open
// probe too, so a dropped request cannot disable future direct retries forever.
struct Attempt {
    health: Arc<Health>,
    ticket: Ticket,
    done: bool,
}
impl Attempt {
    fn success(mut self) {
        self.done = true;
        if self.health.lock().success(self.ticket) {
            crate::progress::counters().set_direct_pause(None);
            crate::progress::log_line(format!(
                "Direct map downloads via {} working again.",
                self.health.interface
            ));
        }
    }
    fn failure(mut self, reason: &str) {
        self.done = true;
        self.failed(reason);
    }
    fn failed(&self, reason: &str) {
        if self.health.lock().failure(self.ticket, self.health.now()) {
            let until = std::time::Instant::now() + Duration::from_millis(DIRECT_COOLDOWN_MS);
            crate::progress::counters().set_direct_pause(Some((short_reason(reason), until)));
            crate::progress::log_line(if self.health.fallback {
                format!(
                    "Direct map downloads via {} temporarily unavailable ({}); using normal network and retrying direct after 30 seconds.",
                    self.health.interface,
                    short_reason(reason)
                )
            } else {
                format!(
                    "Direct map downloads via {} failing ({}); pausing direct requests for 30 s, then retrying via {} only (the normal route is not used; --direct-fallback allows it).",
                    self.health.interface,
                    short_reason(reason),
                    self.health.interface
                )
            });
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.done {
            self.failed("request cancelled");
        }
    }
}

/// The innermost cause of a request error, on one short line.
pub(crate) fn short_reason(reason: &str) -> String {
    let last = reason.rsplit(": ").next().unwrap_or(reason).trim();
    let mut out: String = last.chars().take(80).collect();
    if out.is_empty() {
        out = "request failed".to_owned();
    }
    out
}

#[derive(Clone)]
pub(crate) struct TileClient {
    normal: Client,
    direct: Option<Client>,
    health: Arc<Health>,
    /// The client for the operator's route override (by its generation).
    routed: Arc<Mutex<Option<(u64, Client, Route)>>>,
}

// ------------------------------------------------------------ route override

/// The route the operator switched this run to (crate::failures, the
/// session's settings), with a generation that changes on every switch.
fn route_override_slot() -> &'static Mutex<Option<(u64, RouteChoice)>> {
    static ROUTE: std::sync::OnceLock<Mutex<Option<(u64, RouteChoice)>>> =
        std::sync::OnceLock::new();
    ROUTE.get_or_init(|| Mutex::new(None))
}

/// Switches every later request of this process to `choice` (`auto` resolves
/// to the default-route interface now). An explicit operator choice, so it
/// may be the normal route even without --direct-fallback. Returns a label.
pub(crate) fn set_route_override(choice: RouteChoice) -> anyhow::Result<String> {
    let choice = match choice {
        RouteChoice::Auto => RouteChoice::Interface(detect_interface().ok_or_else(|| {
            anyhow::anyhow!("no physical interface with a default route was found")
        })?),
        RouteChoice::Interface(name) => {
            anyhow::ensure!(
                valid_interface(&name),
                "{name:?} is not a valid interface name"
            );
            RouteChoice::Interface(name)
        }
        RouteChoice::Normal => RouteChoice::Normal,
    };
    let counters = crate::progress::counters();
    let label = match &choice {
        RouteChoice::Interface(name) => {
            anyhow::ensure!(
                bind(builder(), name).is_some(),
                "binding to an interface is not supported on this platform"
            );
            counters.set_direct_interface(name);
            counters.set_direct_pause(None);
            counters.set_route(Route::Direct);
            format!("interface {name}")
        }
        _ => {
            counters.clear_direct_interface();
            counters.set_route(Route::Normal);
            "the normal route".to_owned()
        }
    };
    let mut slot = route_override_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let generation = slot.as_ref().map_or(1, |(g, _)| g + 1);
    *slot = Some((generation, choice));
    Ok(label)
}

/// The current override (never `Auto`) and its generation.
pub(crate) fn route_override() -> Option<(u64, RouteChoice)> {
    route_override_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// A client builder for an override route (e.g. the buildings' client).
pub(crate) fn route_builder(
    builder: reqwest::ClientBuilder,
    choice: &RouteChoice,
) -> anyhow::Result<reqwest::ClientBuilder> {
    match choice {
        RouteChoice::Interface(name) => bind(builder, name).ok_or_else(|| {
            anyhow::anyhow!("binding to an interface is not supported on this platform")
        }),
        _ => Ok(builder),
    }
}

/// The interface `auto` resolves to, if any.
pub(crate) fn default_interface() -> Option<String> {
    detect_interface()
}

/// Physical interfaces an operator can pick (no loopback, tunnels, VPNs,
/// bridges or containers), sorted.
pub(crate) fn interfaces() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|dir| {
            dir.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    names.retain(|n| physical_candidate(n));
    names.retain(|n| valid_interface(n));
    names.sort();
    names
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Direct,
    Normal,
    NormalFallback,
}
impl Route {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Normal => "normal",
            Self::NormalFallback => "normal-fallback",
        }
    }
}
pub(crate) struct TileResponse {
    pub status: StatusCode,
    pub bytes: Vec<u8>,
    pub route: Route,
    pub direct_failed: bool,
}
impl From<Client> for TileClient {
    fn from(normal: Client) -> Self {
        Self {
            normal,
            direct: None,
            health: Arc::new(Health::new()),
            routed: Arc::default(),
        }
    }
}

/// MAP_DIRECT_FALLBACK: may failing direct requests use the normal route?
pub(crate) fn direct_fallback() -> bool {
    std::env::var("MAP_DIRECT_FALLBACK")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// The interface MAP_DIRECT_INTERFACE asks for: None when unset, the name
/// (with `auto` resolved to the lowest-metric physical default route) or an
/// error saying why it cannot be used.
pub(crate) fn requested_interface(value: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(requested) = value else {
        return Ok(None);
    };
    anyhow::ensure!(
        valid_interface(requested),
        "MAP_DIRECT_INTERFACE {requested:?} is not a valid interface name"
    );
    if requested != "auto" {
        return Ok(Some(requested.to_owned()));
    }
    detect_interface()
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("--direct-interface auto found no physical interface with a default route; name the interface (e.g. --direct-interface eth1)"))
}

fn configured_interface() -> anyhow::Result<Option<String>> {
    let raw = std::env::var_os("MAP_DIRECT_INTERFACE");
    requested_interface(raw.as_ref().map(|v| v.to_str().unwrap_or("")))
}

/// Why a direct request failed, with what to check.
fn direct_hint(interface: &str, error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let lower = text.to_ascii_lowercase();
    let hint = if lower.contains("no such device") {
        format!("there is no interface named {interface} (see `ip -br link`)")
    } else if lower.contains("operation not permitted") || lower.contains("permission denied") {
        "binding a socket to an interface was refused; Linux before 5.7 needs CAP_NET_RAW (e.g. `sudo setcap cap_net_raw+ep target/release/map_downloader`)".to_owned()
    } else if lower.contains("unreachable") {
        format!(
            "{interface} has no route to the internet of its own; it needs a default route through it (`ip route show dev {interface}`)"
        )
    } else {
        format!(
            "check that {interface} is up and reaches the internet (`ip -br addr show {interface}`, `curl --interface {interface} https://services.arcgisonline.com`)"
        )
    };
    format!("{text}; {hint}")
}

/// A reqwest client builder whose sockets use the direct interface when one is
/// requested (any HTTP client of the downloader, e.g. the buildings').
pub(crate) fn configured_builder(
    builder: reqwest::ClientBuilder,
) -> anyhow::Result<reqwest::ClientBuilder> {
    match configured_interface() {
        Ok(Some(interface)) => bind(builder, &interface)
            .ok_or_else(|| anyhow::anyhow!("--direct-interface is not supported on this platform")),
        Ok(None) => Ok(builder),
        Err(error) if direct_fallback() => {
            eprintln!("{error:#}; using normal network (--direct-fallback).");
            Ok(builder)
        }
        Err(error) => Err(error),
    }
}

impl TileClient {
    pub(crate) async fn configured(probe_url: &str) -> anyhow::Result<Self> {
        let normal = builder().build()?;
        let mut selected = Self::from(normal);
        let fallback = direct_fallback();
        let interface = match configured_interface() {
            Ok(Some(interface)) => interface,
            Ok(None) => return Ok(selected),
            Err(error) if fallback => {
                eprintln!(
                    "Direct map download unavailable: {error:#}; using normal network (--direct-fallback)."
                );
                return Ok(selected);
            }
            Err(error) => return Err(error),
        };
        let Some(direct) = direct_client(&interface) else {
            anyhow::ensure!(
                fallback,
                "--direct-interface is not supported on this platform; remove it (or pass --direct-fallback to use the normal network)"
            );
            eprintln!(
                "Direct map download unavailable on this platform or interface; using normal network."
            );
            return Ok(selected);
        };
        selected.health = Arc::new(Health::bound(&interface, fallback));
        // One startup check (retried briefly). Recovery never downloads probes:
        // one ordinary requested tile becomes the shared half-open attempt.
        let mut last = None;
        for attempt in 0..DIRECT_PROBE_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let probe = tokio::time::timeout(DIRECT_CONNECT_TIMEOUT, async {
                let response = direct.get(probe_url).send().await?.error_for_status()?;
                tile_body(response).await
            })
            .await;
            match probe {
                Ok(Ok(_)) => {
                    last = None;
                    break;
                }
                Ok(Err(error)) => last = Some(error),
                Err(_) => {
                    last = Some(anyhow::anyhow!(
                        "no answer within {} s",
                        DIRECT_CONNECT_TIMEOUT.as_secs()
                    ))
                }
            }
            if !fallback
                && last.as_ref().is_some_and(|e| {
                    let text = format!("{e:#}").to_ascii_lowercase();
                    text.contains("no such device") || text.contains("operation not permitted")
                })
            {
                break;
            }
        }
        crate::progress::counters().set_direct_interface(&interface);
        match last {
            None => {
                println!(
                    "Map downloads bound to interface {interface}; {}",
                    if fallback {
                        "normal network fallback enabled (--direct-fallback)."
                    } else {
                        "no fallback to the normal network."
                    }
                );
            }
            Some(error) if fallback => {
                eprintln!(
                    "Direct map download probe via {interface} failed ({}); using normal network and retrying direct after 30 seconds.",
                    direct_hint(&interface, &error)
                );
                selected.health.lock().retry_at =
                    Some(selected.health.now().saturating_add(DIRECT_COOLDOWN_MS));
            }
            Some(error) => anyhow::bail!(
                "map downloads via {interface} are not working: {}. Nothing was downloaded and no network setting was changed; fix the interface, drop --direct-interface, or pass --direct-fallback to allow the normal network",
                direct_hint(&interface, &error)
            ),
        }
        selected.direct = Some(direct);
        Ok(selected)
    }
    /// The client for the operator's route override, if there is one.
    fn routed(&self) -> anyhow::Result<Option<(Client, Route)>> {
        let Some((generation, choice)) = route_override() else {
            return Ok(None);
        };
        let mut cached = self.routed.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((g, client, route)) = cached.as_ref()
            && *g == generation
        {
            return Ok(Some((client.clone(), *route)));
        }
        let (client, route) = match &choice {
            RouteChoice::Interface(name) => (
                direct_client(name)
                    .ok_or_else(|| anyhow::anyhow!("cannot bind to {name} on this platform"))?,
                Route::Direct,
            ),
            _ => (builder().build()?, Route::Normal),
        };
        *cached = Some((generation, client.clone(), route));
        Ok(Some((client, route)))
    }
    pub(crate) async fn fetch(&self, url: &str) -> anyhow::Result<TileResponse> {
        if let Some((client, route)) = self.routed()? {
            return fetch_response(&client, url, route).await;
        }
        if let Some(direct) = self.direct.as_ref().filter(|_| !self.health.fallback) {
            return self.fetch_direct_only(direct, url).await;
        }
        let mut direct_failed = false;
        if let Some(direct) = &self.direct {
            let ticket = self.health.lock().acquire(self.health.now());
            if ticket.direct {
                let attempt = Attempt {
                    health: self.health.clone(),
                    ticket,
                    done: false,
                };
                match fetch_response(direct, url, Route::Direct).await {
                    Ok(response) => {
                        attempt.success();
                        return Ok(response);
                    }
                    Err(error) if error.is::<OversizedTile>() => {
                        attempt.success();
                        return Err(error);
                    }
                    Err(error) => {
                        direct_failed = true;
                        attempt.failure(&format!("{error:#}"));
                    }
                }
            }
        }
        let route = if self.direct.is_some() {
            Route::NormalFallback
        } else {
            Route::Normal
        };
        let mut response = fetch_response(&self.normal, url, route).await?;
        response.direct_failed = direct_failed;
        Ok(response)
    }
    /// Direct only: while the interface is paused, wait for it (the callers'
    /// retries keep their tiles), then try it again; never the normal route.
    async fn fetch_direct_only(&self, direct: &Client, url: &str) -> anyhow::Result<TileResponse> {
        let ticket = loop {
            let wait = self.health.wait_ms();
            if wait == 0 {
                let ticket = self.health.lock().acquire(self.health.now());
                if ticket.direct {
                    break ticket;
                }
                continue;
            }
            tokio::time::sleep(Duration::from_millis(wait.min(1000))).await;
        };
        let attempt = Attempt {
            health: self.health.clone(),
            ticket,
            done: false,
        };
        match fetch_response(direct, url, Route::Direct).await {
            Ok(response) => {
                attempt.success();
                Ok(response)
            }
            Err(error) if error.is::<OversizedTile>() => {
                attempt.success();
                Err(error)
            }
            Err(error) => {
                attempt.failure(&format!("{error:#}"));
                Err(error.context(format!("direct via {}", self.health.interface)))
            }
        }
    }
}
async fn fetch_response(client: &Client, url: &str, route: Route) -> anyhow::Result<TileResponse> {
    let response = client.get(url).send().await?;
    let status = response.status();
    // HTTP responses describe tile availability/server load, not routing failure.
    // Avoid downloading error bodies and preserve existing retry policy at caller.
    let bytes = if status.is_success() {
        tile_body(response).await?
    } else {
        Vec::new()
    };
    Ok(TileResponse {
        status,
        bytes,
        route,
        direct_failed: false,
    })
}

#[derive(Debug)]
pub(crate) struct OversizedTile;
impl std::fmt::Display for OversizedTile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tile response exceeds512KiB")
    }
}
impl std::error::Error for OversizedTile {}

pub(crate) async fn tile_body(mut response: Response) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TILE_BYTES as u64)
    {
        return Err(OversizedTile.into());
    }
    let mut bytes = Vec::with_capacity(response.content_length().unwrap_or(0) as usize);
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_TILE_BYTES.saturating_sub(bytes.len()) {
            return Err(OversizedTile.into());
        }
        bytes.reserve_exact(chunk.len());
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn builder() -> reqwest::ClientBuilder {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .user_agent("GroundStationOfflineTileFetcher/0.1")
        .dns_resolver(crate::dns::CachedResolver::system())
}

/// Binds a client's sockets to `interface` (SO_BINDTODEVICE on Linux,
/// IP_BOUND_IF on macOS) and bypasses HTTP proxies; None where unsupported.
fn bind(builder: reqwest::ClientBuilder, interface: &str) -> Option<reqwest::ClientBuilder> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Some(builder.interface(interface).no_proxy())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (builder, interface);
        None
    }
}

fn direct_client(interface: &str) -> Option<Client> {
    bind(builder(), interface)?
        .connect_timeout(DIRECT_CONNECT_TIMEOUT)
        .timeout(DIRECT_TIMEOUT)
        .build()
        .ok()
}

fn valid_interface(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':'))
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn physical_candidate(name: &str) -> bool {
    valid_interface(name)
        && ![
            "lo",
            "utun",
            "tun",
            "tap",
            "wg",
            "ppp",
            "ipsec",
            "tailscale",
            "docker",
            "veth",
            "br-",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(target_os = "linux")]
fn detect_interface() -> Option<String> {
    linux_default(&std::fs::read_to_string("/proc/net/route").ok()?)
}
#[cfg(target_os = "macos")]
fn detect_interface() -> Option<String> {
    let result = std::process::Command::new("/usr/sbin/netstat")
        .args(["-rn", "-f", "inet"])
        .output()
        .ok()?;
    result
        .status
        .success()
        .then(|| macos_default(&String::from_utf8_lossy(&result.stdout)))
        .flatten()
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_interface() -> Option<String> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn linux_default(routes: &str) -> Option<String> {
    routes
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 8
                || fields[1] != "00000000"
                || fields[7] != "00000000"
                || !physical_candidate(fields[0])
            {
                return None;
            }
            let flags = u32::from_str_radix(fields[3], 16).ok()?;
            if flags & 1 == 0 || flags & 0x200 != 0 {
                return None;
            }
            Some((fields[6].parse::<u32>().ok()?, fields[0]))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, name)| name.to_owned())
}

#[cfg(any(target_os = "macos", test))]
fn macos_default(routes: &str) -> Option<String> {
    let mut netif = None;
    for line in routes.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.first() == Some(&"Destination") {
            netif = fields.iter().position(|field| *field == "Netif");
            continue;
        }
        if fields.first() != Some(&"default") {
            continue;
        }
        let name = *fields.get(netif?)?;
        if physical_candidate(name)
            && fields
                .get(2)
                .is_some_and(|flags| flags.contains('U') && !flags.contains('R'))
        {
            return Some(name.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_selects_lowest_up_physical_default() {
        let routes = "Iface Destination Gateway Flags RefCnt Use Metric Mask\ntun0 00000000 0 0001 0 0 0 00000000\neth0 00000000 0 0001 0 0 100 00000000\nwlan0 00000000 0 0001 0 0 600 00000000\neth1 00000000 0 0000 0 0 1 00000000\n";
        assert_eq!(linux_default(routes).as_deref(), Some("eth0"));
        assert!(linux_default("eth0 00000000 0 0001 0 0 1 FFFFFFFF").is_none());
    }
    #[test]
    fn macos_handles_expire_column_and_skips_tunnels() {
        let routes = "Destination Gateway Flags Netif Expire\ndefault link#1 UCS utun4\ndefault 192.0.2.1 UGScg en0\n";
        assert_eq!(macos_default(routes).as_deref(), Some("en0"));
        assert!(macos_default("Destination Gateway Flags Netif\ndefault 1 UGS utun0").is_none());
    }
    #[test]
    fn interface_names_cannot_be_commands() {
        for name in ["", "en0;id", "-n get default", "en0\n", "$(id)"] {
            assert!(!valid_interface(name));
        }
        for name in ["auto", "en0", "eth0.12", "enp2s0", "wlan0"] {
            assert!(valid_interface(name));
        }
    }
    #[tokio::test]
    async fn tile_bodies_are_bounded_with_or_without_content_length() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };
        for oversized_header in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 1024];
                let _ = stream.read(&mut request);
                if oversized_header {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        MAX_TILE_BYTES + 1
                    );
                } else {
                    let _=stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
                    let _ = write!(stream, "{:x}\r\n", MAX_TILE_BYTES);
                    let _ = stream.write_all(&vec![0; MAX_TILE_BYTES]);
                    let _ = stream.write_all(b"\r\n1\r\nx\r\n0\r\n\r\n");
                }
            });
            let response = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap()
                .get(format!("http://{addr}/tile"))
                .send()
                .await
                .unwrap();
            assert!(tile_body(response).await.unwrap_err().is::<OversizedTile>());
            server.join().unwrap();
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    fn open(p: &mut Policy) {
        for _ in 0..3 {
            let t = p.acquire(0);
            p.failure(t, 0);
        }
        assert!(p.retry_at.is_some());
    }
    #[test]
    fn one_transient_keeps_direct() {
        let mut p = Policy::default();
        let t = p.acquire(0);
        p.failure(t, 1);
        assert!(p.acquire(2).direct);
    }
    #[test]
    fn body_success_resets_failure_streak() {
        let mut p = Policy::default();
        for _ in 0..2 {
            let t = p.acquire(0);
            p.failure(t, 0);
        }
        let t = p.acquire(1);
        p.success(t);
        for _ in 0..2 {
            let t = p.acquire(2);
            p.failure(t, 2);
        }
        assert!(p.acquire(3).direct);
    }
    #[test]
    fn normal_body_errors_never_poison_direct() {
        let mut p = Policy::default();
        p.failure(
            Ticket {
                direct: false,
                generation: 0,
            },
            0,
        );
        assert_eq!(p.failures, 0);
        assert!(p.acquire(0).direct);
    }
    #[test]
    fn threshold_cools_then_one_probe_recovers() {
        let mut p = Policy::default();
        open(&mut p);
        assert!(!p.acquire(29999).direct);
        let probe = p.acquire(30000);
        assert!(probe.direct);
        for _ in 0..1024 {
            assert!(!p.acquire(30000).direct)
        }
        p.success(probe);
        assert!(p.acquire(30001).direct);
    }
    #[test]
    fn failed_probe_reopens_cooldown() {
        let mut p = Policy::default();
        open(&mut p);
        let t = p.acquire(30000);
        p.failure(t, 30000);
        assert!(!p.acquire(59999).direct);
        assert!(p.acquire(60000).direct);
    }
    #[test]
    fn stale_success_cannot_close_new_circuit() {
        let mut p = Policy::default();
        let stale = p.acquire(0);
        open(&mut p);
        p.success(stale);
        assert!(!p.acquire(1).direct);
    }
    #[test]
    fn stale_failures_cannot_reopen_recovered_circuit() {
        let mut p = Policy::default();
        let stale = p.acquire(0);
        open(&mut p);
        let probe = p.acquire(30000);
        p.success(probe);
        for _ in 0..1024 {
            p.failure(stale, 30001);
        }
        assert!(p.acquire(30001).direct);
    }
    #[test]
    fn in_flight_failures_cannot_multiply_probe_or_extend_cooldown() {
        let mut p = Policy::default();
        let stale = p.acquire(0);
        open(&mut p);
        let at = p.retry_at;
        for _ in 0..1024 {
            p.failure(stale, 10000);
        }
        assert_eq!(p.retry_at, at);
    }
}
#[cfg(test)]
mod recovery_transport_tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicUsize, Ordering},
    };
    fn server(
        failures: usize,
        requests: usize,
        partial: bool,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while seen.load(Ordering::SeqCst) < requests && Instant::now() < deadline {
                let Ok((mut socket, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                // Accepted sockets inherit nonblocking mode on macOS.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                while request.len() < 8192 && !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let mut buffer = [0; 1024];
                    let read = socket.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let index = seen.fetch_add(1, Ordering::SeqCst);
                if index < failures {
                    if partial {
                        let _=socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\nbad");
                    }
                } else {
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .unwrap();
                }
            }
        });
        (address, count, thread)
    }
    fn client(direct: std::net::SocketAddr, normal: std::net::SocketAddr) -> TileClient {
        let make = |address| {
            Client::builder()
                .no_proxy()
                .resolve("tile.invalid", address)
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap()
        };
        TileClient {
            normal: make(normal),
            direct: Some(make(direct)),
            health: Arc::new(Health::new()),
            routed: Arc::default(),
        }
    }
    fn direct_only(direct: std::net::SocketAddr, normal: std::net::SocketAddr) -> TileClient {
        TileClient {
            health: Arc::new(Health::bound("test0", false)),
            ..client(direct, normal)
        }
    }
    #[tokio::test]
    async fn explicit_direct_never_uses_the_normal_route() {
        let (direct, ds, dt) = server(1, 2, true);
        let (normal, ns, nt) = server(0, 0, false);
        let client = direct_only(direct, normal);
        let Err(error) = client.fetch("http://tile.invalid/tile").await else {
            panic!("a failed direct request must not succeed via the normal route")
        };
        assert!(
            format!("{error:#}").contains("direct via test0"),
            "{error:#}"
        );
        let ok = client.fetch("http://tile.invalid/tile2").await.unwrap();
        assert_eq!(
            (ok.route, ok.bytes.as_slice()),
            (Route::Direct, b"ok".as_slice())
        );
        dt.join().unwrap();
        nt.join().unwrap();
        assert_eq!(ds.load(Ordering::SeqCst), 2);
        assert_eq!(ns.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn paused_direct_waits_then_retries_the_same_interface() {
        let (direct, ds, dt) = server(0, 1, false);
        let (normal, ns, nt) = server(0, 0, false);
        let client = direct_only(direct, normal);
        {
            let mut state = client.health.lock();
            state.retry_at = Some(client.health.now() + 300);
            state.failures = 3;
        }
        let started = Instant::now();
        let ok = client.fetch("http://tile.invalid/tile").await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert_eq!(ok.route, Route::Direct);
        assert!(client.health.lock().retry_at.is_none());
        dt.join().unwrap();
        nt.join().unwrap();
        assert_eq!(
            (ds.load(Ordering::SeqCst), ns.load(Ordering::SeqCst)),
            (1, 0)
        );
    }
    #[tokio::test]
    async fn transient_body_failure_recovers_next_requested_tile_across_clones() {
        let (direct, ds, dt) = server(1, 2, true);
        let (normal, ns, nt) = server(0, 1, false);
        let client = client(direct, normal);
        let peer = client.clone();
        let fallback = client.fetch("http://tile.invalid/tile").await.unwrap();
        assert_eq!(fallback.bytes, b"ok");
        assert_eq!(fallback.route, Route::NormalFallback);
        assert!(fallback.direct_failed);
        let recovered = peer.fetch("http://tile.invalid/tile2").await.unwrap();
        assert_eq!(recovered.bytes, b"ok");
        assert_eq!(recovered.route, Route::Direct);
        assert!(!recovered.direct_failed);
        dt.join().unwrap();
        nt.join().unwrap();
        assert_eq!(ds.load(Ordering::SeqCst), 2);
        assert_eq!(ns.load(Ordering::SeqCst), 1);
        assert_eq!(client.health.lock().failures, 0);
    }
    #[tokio::test]
    async fn cooldown_and_recovery_use_only_requested_tiles_no_probe_downloads() {
        let (direct, ds, dt) = server(3, 4, false);
        let (normal, ns, nt) = server(0, 4, false);
        let client = client(direct, normal);
        for _ in 0..4 {
            assert_eq!(
                client
                    .fetch("http://tile.invalid/tile")
                    .await
                    .unwrap()
                    .bytes,
                b"ok"
            )
        }
        assert_eq!(ds.load(Ordering::SeqCst), 3);
        assert_eq!(ns.load(Ordering::SeqCst), 4);
        client.health.lock().retry_at = Some(client.health.now());
        assert_eq!(
            client
                .fetch("http://tile.invalid/tile")
                .await
                .unwrap()
                .bytes,
            b"ok"
        );
        dt.join().unwrap();
        nt.join().unwrap();
        assert_eq!(ds.load(Ordering::SeqCst), 4);
        assert_eq!(ns.load(Ordering::SeqCst), 4);
        assert!(client.health.lock().retry_at.is_none());
    }
    #[test]
    fn canceled_half_open_attempt_releases_probe_and_preserves_cooldown() {
        let health = Arc::new(Health::new());
        {
            let mut state = health.lock();
            state.retry_at = Some(0);
        }
        let ticket = health.lock().acquire(0);
        assert!(ticket.direct);
        assert!(health.lock().probe);
        drop(Attempt {
            health: health.clone(),
            ticket,
            done: false,
        });
        assert!(!health.lock().probe);
        assert!(
            health
                .lock()
                .retry_at
                .is_some_and(|at| at >= DIRECT_COOLDOWN_MS)
        );
    }
    #[tokio::test]
    async fn normal_fallback_body_failure_does_not_poison_or_extend_direct_cooldown() {
        let (direct, _ds, dt) = server(0, 0, false);
        let (normal, ns, nt) = server(1, 2, true);
        let client = client(direct, normal);
        {
            let mut state = client.health.lock();
            state.retry_at = Some(client.health.now() + DIRECT_COOLDOWN_MS);
            state.failures = 3;
        }
        let before = {
            let state = client.health.lock();
            (state.generation, state.retry_at, state.failures)
        };
        assert!(client.fetch("http://tile.invalid/tile").await.is_err());
        let after = {
            let state = client.health.lock();
            (state.generation, state.retry_at, state.failures)
        };
        assert_eq!(before, after);
        let recovered = client.fetch("http://tile.invalid/tile2").await.unwrap();
        assert_eq!(recovered.route, Route::NormalFallback);
        assert!(!recovered.direct_failed);
        nt.join().unwrap();
        dt.join().unwrap();
        assert_eq!(ns.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    #[test]
    fn requested_interfaces_are_validated_and_explained() {
        assert_eq!(requested_interface(None).unwrap(), None);
        assert_eq!(
            requested_interface(Some("eth1")).unwrap().as_deref(),
            Some("eth1")
        );
        assert!(requested_interface(Some("eth1;id")).is_err());
        assert!(requested_interface(Some("")).is_err());
        let missing = direct_hint(
            "eth9",
            &anyhow::anyhow!("error sending request: No such device (os error 19)"),
        );
        assert!(missing.contains("no interface named eth9"), "{missing}");
        let unreachable = direct_hint(
            "eth1",
            &anyhow::anyhow!("connect: Network is unreachable (os error 101)"),
        );
        assert!(
            unreachable.contains("route to the internet of its own"),
            "{unreachable}"
        );
        let denied = direct_hint(
            "eth1",
            &anyhow::anyhow!("Operation not permitted (os error 1)"),
        );
        assert!(denied.contains("CAP_NET_RAW"), "{denied}");
        assert_eq!(
            short_reason(
                "error sending request for url (x): client error (Connect): tcp connect error: Connection refused (os error 111)"
            ),
            "Connection refused (os error 111)"
        );
    }

    /// The same binding the tile client and the buildings client use
    /// (configured_builder): sockets on the named device only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bound_clients_use_only_the_named_device() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let on_lo = bind(Client::builder(), "lo")
            .unwrap()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let body = on_lo
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "ok");
        server.join().unwrap();
        let missing = bind(Client::builder(), "nosuch0")
            .unwrap()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let error = anyhow::Error::from(
            missing
                .get(format!("http://{address}/"))
                .send()
                .await
                .unwrap_err(),
        );
        assert!(
            direct_hint("nosuch0", &error).contains("no interface named nosuch0"),
            "{error:#}"
        );
    }
}
