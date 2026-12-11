//! Failover against fake local Overpass hosts (real HTTP on 127.0.0.1).
use super::*;
use std::io::{Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// What a fake host answers; the last entry of a script repeats.
#[derive(Clone, Copy)]
enum Answer {
    /// HTTP 200 with a one-building Overpass reply.
    Ok,
    /// This status, with this Retry-After (seconds) if any.
    Status(u16, Option<u64>),
    /// HTTP 200 with an HTML error page (a broken instance).
    Html,
    /// Accept, then never answer.
    Hang,
}

struct Host {
    url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn reply_json() -> String {
    serde_json::json!({"version": 0.6, "generator": "Overpass API (test)", "elements": [
        {"type": "way", "id": 1, "tags": {"building": "yes"}, "geometry": [
            {"lat": 43.0, "lon": -78.79}, {"lat": 43.0, "lon": -78.7898},
            {"lat": 43.0002, "lon": -78.7898}, {"lat": 43.0002, "lon": -78.79},
            {"lat": 43.0, "lon": -78.79}]}
    ]})
    .to_string()
}

fn host(script: Vec<Answer>) -> Host {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/api/interpreter", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (count, done) = (requests.clone(), stop.clone());
    let script = Arc::new(Mutex::new(script));
    std::thread::spawn(move || {
        while !done.load(Ordering::Relaxed) {
            let mut socket = match listener.accept() {
                Ok((socket, _)) => socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => panic!("fake Overpass host: {e}"),
            };
            let n = count.fetch_add(1, Ordering::SeqCst);
            let answer = {
                let s = script.lock().unwrap();
                s[n.min(s.len() - 1)]
            };
            let done = done.clone();
            std::thread::spawn(move || {
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                // Read the whole request (headers and the form body).
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let Ok(k) = socket.read(&mut buf) else { return };
                    if k == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..k]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            let ua = text[..end]
                                .lines()
                                .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"));
                            assert!(ua.is_some_and(|l| l.contains(USER_AGENT)), "{ua:?}");
                            assert!(text[end..].contains("data="), "form body");
                            break;
                        }
                    }
                }
                let (status, extra, body) = match answer {
                    Answer::Ok => ("200 OK".to_owned(), String::new(), reply_json()),
                    Answer::Html => (
                        "200 OK".to_owned(),
                        String::new(),
                        "<html><body>runtime error: open64: 2 No such file</body></html>".into(),
                    ),
                    Answer::Status(code, retry) => (
                        format!("{code} Test"),
                        retry.map_or(String::new(), |s| format!("Retry-After: {s}\r\n")),
                        "busy".into(),
                    ),
                    Answer::Hang => {
                        while !done.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        return;
                    }
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Host {
        url,
        requests,
        stop,
    }
}

fn hosts(list: &[&Host]) -> Hosts {
    Hosts::new(list.iter().map(|h| h.url.clone()).collect())
}

fn policy() -> Policy {
    Policy {
        request_timeout: Duration::from_millis(400),
        retry_base: Duration::ZERO,
        retry_cap: RETRY_CAP,
        unhealthy_after: 3,
        cooldown: Duration::from_secs(300),
        gap: Duration::ZERO,
        max_rounds: 8,
    }
}

const BOUNDS: Bounds = (-78.791, 42.999, -78.789, 43.001);

/// Fetches one chunk; returns the outcome, the log and the time it took.
async fn fetch_once(
    hosts: &mut Hosts,
    policy: &Policy,
    can_split: bool,
) -> (Fetch, Vec<String>, Duration) {
    // The downloader's own client settings (User-Agent included).
    let client = client_builder().no_proxy().build().unwrap();
    let lines = Mutex::new(Vec::new());
    let start = Instant::now();
    let fetch = fetch_chunk(
        hosts,
        policy,
        &mut || Ok(client.clone()),
        (12, 1, 2),
        BOUNDS,
        can_split,
        &|l| lines.lock().unwrap().push(l),
    )
    .await
    .unwrap();
    (fetch, lines.into_inner().unwrap(), start.elapsed())
}

fn served_by(fetch: &Fetch) -> usize {
    match fetch {
        Fetch::Fetched(list, host) => {
            assert_eq!(list.len(), 1);
            *host
        }
        Fetch::Split(r) => panic!("split: {r}"),
        Fetch::Exhausted(r) => panic!("exhausted: {r}"),
    }
}

#[tokio::test]
async fn a_502_moves_the_chunk_to_the_next_host_at_once() {
    let a = host(vec![Answer::Status(502, None)]);
    let b = host(vec![Answer::Ok]);
    let mut pool = hosts(&[&a, &b]);
    // A real backoff base: the failover itself must not wait.
    let policy = Policy {
        retry_base: Duration::from_secs(30),
        ..policy()
    };
    let (fetch, log, took) = fetch_once(&mut pool, &policy, true).await;
    assert_eq!(served_by(&fetch), 1);
    assert_eq!(
        (
            a.requests.load(Ordering::SeqCst),
            b.requests.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert!(
        log[0].contains("HTTP 502") && log[0].contains("trying 127.0.0.1"),
        "{log:?}"
    );
    // A broken instance answering 200 with an HTML page fails over too.
    let c = host(vec![Answer::Html]);
    let mut pool = hosts(&[&c, &b]);
    let (fetch, _, _) = fetch_once(&mut pool, &policy, true).await;
    assert_eq!(served_by(&fetch), 1);
}

#[tokio::test]
async fn a_hung_host_times_out_and_the_next_host_answers() {
    let a = host(vec![Answer::Hang]);
    let b = host(vec![Answer::Ok]);
    let mut pool = hosts(&[&a, &b]);
    let (fetch, log, took) = fetch_once(&mut pool, &policy(), true).await;
    assert_eq!(served_by(&fetch), 1);
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert!(log[0].contains("no reply within"), "{log:?}");
}

#[tokio::test]
async fn every_host_failing_backs_off_capped_then_gives_up() {
    // Retry-After asks for an hour; the wait between rounds stays at the cap.
    let a = host(vec![Answer::Status(503, Some(3600))]);
    let b = host(vec![Answer::Status(429, Some(3600))]);
    let mut pool = hosts(&[&a, &b]);
    let policy = Policy {
        retry_base: Duration::from_millis(100),
        retry_cap: Duration::from_millis(300),
        cooldown: Duration::from_millis(250),
        max_rounds: 3,
        ..policy()
    };
    let (fetch, log, took) = fetch_once(&mut pool, &policy, true).await;
    let Fetch::Exhausted(reason) = fetch else {
        panic!("not exhausted")
    };
    assert!(reason.contains("every host failed"), "{reason}");
    // Every round asked every host (each rests 250 ms, less than the wait).
    assert_eq!(
        (
            a.requests.load(Ordering::SeqCst),
            b.requests.load(Ordering::SeqCst)
        ),
        (3, 3)
    );
    // Two waits of the 300 ms cap, not an hour.
    assert!(took >= Duration::from_millis(600), "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(
        log.iter()
            .filter(|l| l.contains("every Overpass host failed"))
            .count(),
        2,
        "{log:?}"
    );
    // The production cap: at most 60 s, whatever Retry-After asks.
    let p = Policy::from_env();
    assert_eq!(p.retry_cap, Duration::from_secs(60));
    assert_eq!(
        p.round_wait(1, Some(Duration::from_secs(3600))),
        Duration::from_secs(60)
    );
    assert_eq!(p.round_wait(30, None), Duration::from_secs(60));
    let p = Policy {
        retry_base: Duration::from_secs(5),
        ..p
    };
    let waits: Vec<u64> = (1..=7).map(|r| p.round_wait(r, None).as_secs()).collect();
    assert_eq!(waits, [5, 10, 20, 40, 60, 60, 60]);
}

#[tokio::test]
async fn retry_after_is_honoured_once_every_host_failed() {
    let a = host(vec![Answer::Status(429, Some(1)), Answer::Ok]);
    let b = host(vec![Answer::Status(429, Some(1)), Answer::Ok]);
    let mut pool = hosts(&[&a, &b]);
    let (fetch, log, took) = fetch_once(&mut pool, &policy(), true).await;
    assert_eq!(served_by(&fetch), 0);
    assert!(took >= Duration::from_secs(1), "{took:?}");
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert!(
        log.iter()
            .any(|l| l.contains("every Overpass host failed") && l.contains("retrying in 1 s")),
        "{log:?}"
    );
    assert_eq!(a.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_host_that_keeps_failing_rests_for_its_cool_down() {
    let a = host(vec![Answer::Status(502, None)]);
    let b = host(vec![Answer::Ok]);
    let mut pool = hosts(&[&a, &b]);
    let policy = Policy {
        cooldown: Duration::from_millis(600),
        ..policy()
    };
    let mut logs = Vec::new();
    for _ in 0..3 {
        let (fetch, log, _) = fetch_once(&mut pool, &policy, true).await;
        assert_eq!(served_by(&fetch), 1);
        logs.extend(log);
    }
    assert!(pool.resting(0, Instant::now()));
    assert!(
        logs.iter().any(|l| l.contains("failed 3 times in a row")),
        "{logs:?}"
    );
    // Resting: the healthy host is asked first, the failing one not at all.
    let (fetch, _, _) = fetch_once(&mut pool, &policy, true).await;
    assert_eq!(served_by(&fetch), 1);
    assert_eq!(a.requests.load(Ordering::SeqCst), 3);
    // After the cool-down it is first in line again.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let (fetch, _, _) = fetch_once(&mut pool, &policy, true).await;
    assert_eq!(served_by(&fetch), 1);
    assert_eq!(a.requests.load(Ordering::SeqCst), 4);
    // With every host resting, the one back soonest is still asked.
    let mut alone = hosts(&[&a]);
    for _ in 0..3 {
        let _ = fetch_once(
            &mut alone,
            &Policy {
                max_rounds: 1,
                ..policy.clone()
            },
            true,
        )
        .await;
    }
    assert!(alone.resting(0, Instant::now()));
    let before = a.requests.load(Ordering::SeqCst);
    let _ = fetch_once(
        &mut alone,
        &Policy {
            max_rounds: 1,
            ..policy.clone()
        },
        true,
    )
    .await;
    assert_eq!(a.requests.load(Ordering::SeqCst), before + 1);
}

#[tokio::test]
async fn a_chunk_every_host_finds_too_slow_splits() {
    let a = host(vec![Answer::Status(504, None)]);
    let b = host(vec![Answer::Hang]);
    let mut pool = hosts(&[&a, &b]);
    let (fetch, _, _) = fetch_once(&mut pool, &policy(), true).await;
    assert!(matches!(fetch, Fetch::Split(_)));
    // At the deepest split zoom it is retried instead.
    let (fetch, _, _) = fetch_once(
        &mut pool,
        &Policy {
            max_rounds: 2,
            ..policy()
        },
        false,
    )
    .await;
    assert!(matches!(fetch, Fetch::Exhausted(_)));
}

#[test]
fn host_lists_parse_validate_and_name_their_hosts() {
    assert_eq!(
        parse_urls(
            " https://a.example/api/interpreter,https://b.example/x  https://a.example/api/interpreter "
        ),
        ["https://a.example/api/interpreter", "https://b.example/x"]
    );
    assert!(validate_urls("").is_ok());
    assert!(validate_urls("https://a.example/api, http://127.0.0.1:8080/api").is_ok());
    assert!(validate_urls("a.example/api").is_err());
    assert_eq!(
        host_name("https://lz4.overpass-api.de/api/interpreter"),
        "lz4.overpass-api.de"
    );
    assert_eq!(DEFAULT_OVERPASS_URLS.len(), 2);
    // The User-Agent names the project and its repository only.
    assert!(USER_AGENT.contains("github.com/University-at-Buffalo-SEDS/GroundStation26"));
    assert!(!USER_AGENT.contains('@'));
}
