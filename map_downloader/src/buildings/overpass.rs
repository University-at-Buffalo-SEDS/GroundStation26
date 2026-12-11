//! Overpass requests for the buildings download: client, route override and
//! one request (the hosts and the waits between attempts: failover.rs).
use super::*;

/// The Overpass client; with --direct-interface its sockets use that
/// interface like the tile downloads (crate::network::configured_builder).
pub(crate) fn client() -> Result<reqwest::Client> {
    Ok(crate::network::configured_builder(client_builder())?.build()?)
}

pub(super) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        // A backstop only: failover::Policy::request_timeout bounds each request.
        .timeout(Duration::from_secs(610))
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
    /// The server is busy, rate limiting or failing (429/502/503, another
    /// error status): try the next host. Carries the Retry-After, if any.
    Busy(String, Option<Duration>),
    /// The gateway gave up waiting (504): try the next host; a chunk that
    /// every host answers this way splits.
    Slow(String),
    /// The reply is too big for one chunk: split it.
    Split(String),
}

/// A Retry-After in seconds (the HTTP-date form is ignored: the capped
/// backoff applies instead).
pub(crate) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

pub(crate) async fn request(client: &reqwest::Client, url: &str, bounds: Bounds) -> Result<Reply> {
    let mut response = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("data={}", form_encode(&overpass_query(bounds))))
        .send()
        .await?;
    let status = response.status();
    if status.as_u16() == 504 {
        return Ok(Reply::Slow(format!("HTTP {status}")));
    }
    if !status.is_success() {
        return Ok(Reply::Busy(
            format!("HTTP {status}"),
            retry_after(response.headers()),
        ));
    }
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

/// Sleeps unless the operator stops the run first (then returns false).
pub(super) async fn pause(wait: Duration) -> bool {
    tokio::select! {
        biased;
        () = crate::progress::stopped() => false,
        () = tokio::time::sleep(wait) => true,
    }
}
