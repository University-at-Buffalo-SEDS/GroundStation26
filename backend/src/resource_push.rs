//! Change-driven WebSocket delivery of the status routes the UI used to poll.
//!
//! Each pushed resource names the HTTP route whose reply it carries. The
//! publisher samples the same body the route serves, compares it with the
//! last published copy and, only when it differs, serializes one frame that
//! every WebSocket client allowed to read it shares:
//!
//! ```json
//! {"ty":"Resource","data":{"path":"/api/gse/status","status":200,"body":{...}}}
//! ```
//!
//! A new connection first receives `ResourceSnapshot`: `version`, the `paths`
//! this session will be pushed (the capability flag; an older station sends
//! no snapshot) and the current reply of each, sampled at connect, so a client
//! is complete without HTTP. A path the session may not GET is neither listed
//! nor sent. A route whose body depends on the reader (its own permissions or
//! name) is sampled once per distinct reader, never shared across readers.
//! The HTTP routes are unchanged.

use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Version of the `Resource`/`ResourceSnapshot` messages.
pub const PROTOCOL_VERSION: u32 = 1;

/// One HTTP status and body, as the route would answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub status: u16,
    pub body: serde_json::Value,
}

impl Sample {
    pub fn ok(body: impl serde::Serialize) -> Self {
        Self {
            status: 200,
            body: serde_json::to_value(body).unwrap_or(serde_json::Value::Null),
        }
    }
    /// A refusal; the body is the route's message text.
    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            body: serde_json::Value::String(message.into()),
        }
    }
    /// A route's own `Response` (status and JSON, or text, body).
    pub async fn of(response: axum::response::Response) -> Self {
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
        });
        Self { status, body }
    }
}

pub type SampleFuture = Pin<Box<dyn Future<Output = Sample> + Send>>;

/// How a resource's body is produced.
#[derive(Clone, Copy)]
pub enum Sampler {
    /// The same body for every reader the route admits.
    Shared(fn(Arc<AppState>) -> SampleFuture),
    /// A body that depends on the reader: sampled per distinct reader.
    Personal(fn(Arc<AppState>, AuthPrincipal) -> SampleFuture),
}

pub struct Resource {
    /// The HTTP route this resource mirrors (`GET <path>`).
    pub path: &'static str,
    /// The route's own permission check (`authorize_headers(.., permission)`).
    pub permission: Permission,
    /// Sampling period: a change is published within one period.
    pub period: Duration,
    pub sampler: Sampler,
}

/// The distinct readers a personal resource is sampled for: principals that
/// differ only in their session expiry read the same body.
fn reader_key(principal: &AuthPrincipal) -> Arc<str> {
    let mut principal = principal.clone();
    principal.expires_at_ms = None;
    format!("{principal:?}").into()
}

/// One published resource state, serialized once.
#[derive(Debug)]
pub struct Frame {
    pub index: usize,
    /// `None` for a shared resource, else the reader it was sampled for.
    pub reader: Option<Arc<str>>,
    /// `{"path":..,"status":..,"body":..}`
    pub item: Arc<str>,
    /// `{"ty":"Resource","data":<item>}`
    pub text: Arc<str>,
}

impl Frame {
    fn new(index: usize, reader: Option<Arc<str>>, path: &str, sample: &Sample) -> Self {
        let item = serde_json::json!({"path": path, "status": sample.status, "body": sample.body})
            .to_string();
        let text = format!("{{\"ty\":\"Resource\",\"data\":{item}}}");
        Self {
            index,
            reader,
            item: item.into(),
            text: text.into(),
        }
    }
}

struct Reader {
    principal: AuthPrincipal,
    connections: usize,
}

/// The publication hub of one station (`AppState::resource_push`).
pub struct Hub {
    resources: &'static [Resource],
    latest: Mutex<HashMap<(usize, Option<Arc<str>>), Arc<Frame>>>,
    readers: Mutex<HashMap<Arc<str>, Reader>>,
    tx: broadcast::Sender<Arc<Frame>>,
    started: AtomicBool,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new(registry::RESOURCES)
    }
}

impl Hub {
    pub fn new(resources: &'static [Resource]) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            resources,
            latest: Mutex::new(HashMap::new()),
            readers: Mutex::new(HashMap::new()),
            tx,
            started: AtomicBool::new(false),
        }
    }

    /// Publishes `sample` if it differs from the last published copy for the
    /// same resource and reader. Returns the frame when one was broadcast.
    pub fn publish(
        &self,
        index: usize,
        reader: Option<Arc<str>>,
        sample: &Sample,
    ) -> Option<Arc<Frame>> {
        let frame = Frame::new(index, reader.clone(), self.resources[index].path, sample);
        let mut latest = self.latest.lock().unwrap();
        let key = (index, reader);
        if latest.get(&key).is_some_and(|last| last.item == frame.item) {
            return None;
        }
        let frame = Arc::new(frame);
        latest.insert(key, frame.clone());
        drop(latest);
        let _ = self.tx.send(frame.clone());
        Some(frame)
    }

    /// Samples one shared resource now and publishes it if it changed, for a
    /// producer that knows its data just changed (instead of waiting for its
    /// period). Returns the frame when one was broadcast.
    pub async fn publish_now(&self, state: &Arc<AppState>, path: &str) -> Option<Arc<Frame>> {
        let index = self.resources.iter().position(|r| r.path == path)?;
        let Sampler::Shared(sample) = self.resources[index].sampler else {
            return None;
        };
        let sample = sample(state.clone()).await;
        self.publish(index, None, &sample)
    }

    /// Every published frame, without a connection (and without starting the
    /// periodic publisher).
    #[cfg(test)]
    pub(crate) fn frames(&self) -> broadcast::Receiver<Arc<Frame>> {
        self.tx.subscribe()
    }

    fn latest(&self, index: usize, reader: Option<&Arc<str>>) -> Option<Arc<Frame>> {
        self.latest
            .lock()
            .unwrap()
            .get(&(index, reader.cloned()))
            .cloned()
    }

    async fn sample(
        &self,
        state: &Arc<AppState>,
        index: usize,
        principal: &AuthPrincipal,
    ) -> (Option<Arc<str>>, Sample) {
        match self.resources[index].sampler {
            Sampler::Shared(sample) => (None, sample(state.clone()).await),
            Sampler::Personal(sample) => (
                Some(reader_key(principal)),
                sample(state.clone(), principal.clone()).await,
            ),
        }
    }

    /// Subscribes one connection: registers its reader, samples every path
    /// it may read and returns the `ResourceSnapshot` text with the
    /// subscription that delivers later changes. Subscribing first means no
    /// change between the snapshot and the subscription is lost.
    pub async fn connect(
        self: &Arc<Self>,
        state: &Arc<AppState>,
        principal: &AuthPrincipal,
    ) -> (String, Subscription) {
        self.ensure_running(state);
        let key = reader_key(principal);
        {
            let mut readers = self.readers.lock().unwrap();
            readers
                .entry(key.clone())
                .or_insert_with(|| Reader {
                    principal: principal.clone(),
                    connections: 0,
                })
                .connections += 1;
        }
        let subscription = Subscription {
            rx: self.tx.subscribe(),
            allowed: self
                .resources
                .iter()
                .map(|r| principal.permissions.allows(r.permission))
                .collect(),
            reader: key,
            hub: self.clone(),
        };
        let mut paths = Vec::new();
        let mut items = Vec::new();
        for (index, resource) in self.resources.iter().enumerate() {
            if !subscription.allowed[index] {
                continue;
            }
            paths.push(resource.path);
            let (reader, sample) = self.sample(state, index, principal).await;
            // Sampling also publishes, so connected readers see the change too.
            let frame = self
                .publish(index, reader.clone(), &sample)
                .or_else(|| self.latest(index, reader.as_ref()))
                .unwrap_or_else(|| Arc::new(Frame::new(index, reader, resource.path, &sample)));
            items.push(frame.item.clone());
        }
        let paths = serde_json::to_string(&paths).unwrap_or_else(|_| "[]".into());
        let items: Vec<&str> = items.iter().map(|item| item.as_ref()).collect();
        let text = format!(
            "{{\"ty\":\"ResourceSnapshot\",\"data\":{{\"version\":{PROTOCOL_VERSION},\"paths\":{paths},\"resources\":[{}]}}}}",
            items.join(",")
        );
        (text, subscription)
    }

    fn disconnect(&self, reader: &Arc<str>) {
        let mut readers = self.readers.lock().unwrap();
        if let Some(entry) = readers.get_mut(reader) {
            entry.connections = entry.connections.saturating_sub(1);
            if entry.connections == 0 {
                readers.remove(reader);
                drop(readers);
                self.latest
                    .lock()
                    .unwrap()
                    .retain(|(_, frame_reader), _| frame_reader.as_ref() != Some(reader));
            }
        }
    }

    /// Starts this station's publisher with its first WebSocket.
    fn ensure_running(self: &Arc<Self>, state: &Arc<AppState>) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let hub = self.clone();
        let state = Arc::downgrade(state);
        tokio::spawn(async move { hub.run(state).await });
    }

    /// Samples the resources that are due (all of them when the station
    /// mode changes) while anyone listens.
    async fn run(&self, state: Weak<AppState>) {
        let mut due = vec![Instant::now(); self.resources.len()];
        let tick = self
            .resources
            .iter()
            .map(|r| r.period)
            .min()
            .unwrap_or(Duration::from_secs(1));
        let mut interval = tokio::time::interval(tick);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut mode = crate::runtime_mode::subscribe();
        mode.borrow_and_update();
        let mut shutdown = match state.upgrade() {
            Some(state) => state.shutdown_subscribe(),
            None => return,
        };
        loop {
            let nudged = tokio::select! {
                _ = interval.tick() => false,
                changed = mode.changed() => {
                    if changed.is_err() { return; }
                    mode.borrow_and_update();
                    true
                }
                _ = shutdown.recv() => return,
            };
            let Some(state) = state.upgrade() else { return };
            if self.tx.receiver_count() == 0 {
                // Nobody listens; a new connection samples afresh.
                continue;
            }
            let readers: Vec<AuthPrincipal> = self
                .readers
                .lock()
                .unwrap()
                .values()
                .map(|r| r.principal.clone())
                .collect();
            let now = Instant::now();
            for (index, resource) in self.resources.iter().enumerate() {
                if !nudged && now < due[index] {
                    continue;
                }
                due[index] = now + resource.period;
                match resource.sampler {
                    Sampler::Shared(sample) => {
                        let sample = sample(state.clone()).await;
                        self.publish(index, None, &sample);
                    }
                    Sampler::Personal(sample) => {
                        for principal in &readers {
                            if !principal.permissions.allows(resource.permission) {
                                continue;
                            }
                            let body = sample(state.clone(), principal.clone()).await;
                            self.publish(index, Some(reader_key(principal)), &body);
                        }
                    }
                }
            }
        }
    }
}

/// One connection's view of the hub: only frames its session may read.
pub struct Subscription {
    rx: broadcast::Receiver<Arc<Frame>>,
    allowed: Vec<bool>,
    reader: Arc<str>,
    hub: Arc<Hub>,
}

impl Subscription {
    fn admits(&self, frame: &Frame) -> bool {
        self.allowed.get(frame.index).copied().unwrap_or(false)
            && frame
                .reader
                .as_ref()
                .is_none_or(|reader| *reader == self.reader)
    }
    /// The next frame texts for this session; after a lag, the latest frame
    /// of every resource it reads, so a slow client converges. `None` when
    /// the hub closed.
    pub async fn recv(&mut self) -> Option<Vec<Arc<str>>> {
        loop {
            match self.rx.recv().await {
                Ok(frame) if self.admits(&frame) => return Some(vec![frame.text.clone()]),
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let texts: Vec<_> = (0..self.allowed.len())
                        .filter(|&index| self.allowed[index])
                        .filter_map(|index| {
                            let reader = match self.hub.resources[index].sampler {
                                Sampler::Shared(_) => None,
                                Sampler::Personal(_) => Some(&self.reader),
                            };
                            self.hub.latest(index, reader)
                        })
                        .map(|frame| frame.text.clone())
                        .collect();
                    if !texts.is_empty() {
                        return Some(texts);
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.disconnect(&self.reader);
    }
}

pub mod registry;

#[cfg(test)]
pub(crate) mod tests;
