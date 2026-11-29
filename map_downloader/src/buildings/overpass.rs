//! Overpass requests for the buildings download: client, route override,
//! one request and the waits between attempts.
use super::*;

pub(crate) fn overpass_url() -> String {
    std::env::var("MAP_BUILDINGS_OVERPASS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OVERPASS_URL.to_string())
}

/// The Overpass client; with --direct-interface its sockets use that
/// interface like the tile downloads (crate::network::configured_builder).
pub(crate) fn client() -> Result<reqwest::Client> {
    Ok(crate::network::configured_builder(client_builder())?.build()?)
}

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(240))
        .user_agent(USER_AGENT)
}

/// The Overpass client for the operator's route override, rebuilt when the
/// override changes (crate::network::set_route_override).
pub(super) fn routed_client(
    cache: &mut Option<(u64, reqwest::Client)>,
    fallback: &reqwest::Client,
) -> Result<reqwest::Client> {
    let Some((generation, choice)) = crate::network::route_override() else {
        return Ok(fallback.clone());
    };
    if let Some((g, client)) = cache.as_ref()
        && *g == generation
    {
        return Ok(client.clone());
    }
    let client = crate::network::route_builder(client_builder(), &choice)?.build()?;
    *cache = Some((generation, client.clone()));
    Ok(client)
}

pub(super) fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What one request produced.
pub(crate) enum Reply {
    Body(Vec<u8>),
    /// The server is busy or rate limiting: wait and retry the same chunk.
    Busy(String),
    /// The chunk is too big for one answer: split it.
    Split(String),
}

pub(crate) async fn request(client: &reqwest::Client, url: &str, bounds: Bounds) -> Result<Reply> {
    let mut response = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("data={}", form_encode(&overpass_query(bounds))))
        .send()
        .await?;
    let status = response.status();
    if matches!(status.as_u16(), 429 | 502 | 503) {
        return Ok(Reply::Busy(format!("HTTP {status}")));
    }
    if status.as_u16() == 504 {
        return Ok(Reply::Split(format!("HTTP {status}")));
    }
    ensure!(status.is_success(), "Overpass HTTP {status}");
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Ok(Reply::Split("reply larger than 96 MiB".into()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Ok(Reply::Split("reply larger than 96 MiB".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Reply::Body(body))
}

/// Waits between attempts on one chunk: 30 s doubling to 4 min (base 15 s;
/// `MAP_BUILDINGS_RETRY_BASE_S` changes the base, e.g. 0 for tests).
pub(super) fn backoff(attempt: u32) -> Duration {
    let base = std::env::var("MAP_BUILDINGS_RETRY_BASE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(15)
        .min(300);
    Duration::from_secs((base << attempt.min(4)).min(300))
}

/// Sleeps unless the operator stops the run first (then returns false).
pub(super) async fn pause(wait: Duration) -> bool {
    tokio::select! {
        biased;
        () = crate::progress::stopped() => false,
        () = tokio::time::sleep(wait) => true,
    }
}
