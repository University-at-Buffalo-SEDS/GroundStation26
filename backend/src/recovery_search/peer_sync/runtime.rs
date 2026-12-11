//! The worker that carries `peer_sync` over the paired station link: the RRLS
//! asks (`SYNC`), the primary answers (`DELTA`). The frames are the lowest
//! traffic on the link (`Mesh::queue_background`): they take only air left
//! over after everything else, voice included, and while higher traffic is
//! busy the RRLS asks four times less often and both sides send smaller
//! frames.
use super::wire::{self, Body, Frame};
use super::*;
use crate::station_pairing::Pairing;

/// An unanswered `SYNC` is asked again (fresh nonce) after this long.
const REPLY_MS: u64 = 5_000;
/// How often the RRLS asks: more to fetch, own changes to forward, a running
/// search, nothing going on.
const MORE_MS: u64 = 1_000;
const FORWARD_MS: u64 = 2_000;
const ACTIVE_MS: u64 = 5_000;
const IDLE_MS: u64 = 30_000;
/// While higher traffic is busy: intervals and the reply wait this many times longer.
const BUSY_FACTOR: u64 = 4;

fn budget(busy: bool) -> usize {
    if busy {
        wire::BUSY_BODY_BUDGET
    } else {
        wire::BODY_BUDGET
    }
}

/// The RRLS's newest `SYNC` in flight.
struct Outstanding {
    nonce: u64,
    session: u32,
    sent: Sent,
    at: u64,
}

/// The RRLS side of one exchange cycle (a worker tick).
pub(crate) struct Observer {
    outstanding: Option<Outstanding>,
    last_sent: Option<u64>,
    more: bool,
}

impl Observer {
    pub(crate) fn new() -> Self {
        Self {
            outstanding: None,
            last_sent: None,
            more: false,
        }
    }

    /// Applies a `DELTA` that answers the newest `SYNC`; anything else is
    /// ignored.
    pub(crate) fn receive(
        &mut self,
        store: &Store,
        key: &ring::signature::Ed25519KeyPair,
        installation: &str,
        frame: &[u8],
    ) -> anyhow::Result<()> {
        let Frame {
            session,
            nonce,
            body,
        } = wire::open(key, installation, frame)?;
        let Body::Delta(delta) = body else {
            anyhow::bail!("An RRLS does not answer a recovery search SYNC");
        };
        let out = self
            .outstanding
            .take_if(|o| o.nonce == nonce && o.session == session)
            .ok_or_else(|| anyhow::anyhow!("Unrequested or stale recovery search DELTA"))?;
        self.more = delta.more;
        let mut inner = store.inner.lock().unwrap();
        apply_delta(&mut inner, &out.sent, &delta);
        Ok(())
    }

    /// The next `SYNC` when one is due on a link to `session` at `now`.
    pub(crate) fn poll(
        &mut self,
        store: &Store,
        key: &ring::signature::Ed25519KeyPair,
        installation: &str,
        session: u32,
        now: u64,
        busy: bool,
        mut send: impl FnMut(&[u8]) -> bool,
    ) -> anyhow::Result<()> {
        let factor = if busy { BUSY_FACTOR } else { 1 };
        if self
            .outstanding
            .as_ref()
            .is_some_and(|o| now.saturating_sub(o.at) < REPLY_MS * factor)
        {
            return Ok(());
        }
        let (body, sent, interval) = {
            let mut inner = store.inner.lock().unwrap();
            inner.forward = true;
            let (body, sent) = build_sync(&inner.session, budget(busy));
            let s = &inner.session;
            let interval = if self.more || s.peer.resync {
                MORE_MS
            } else if !body.groups.is_empty() || !body.clears.is_empty() {
                FORWARD_MS
            } else if s.session_id.is_some() && Store::accepting(s, now_ms()) {
                ACTIVE_MS
            } else {
                IDLE_MS
            };
            (body, sent, interval * factor)
        };
        if self
            .last_sent
            .is_some_and(|last| now.saturating_sub(last) < interval)
        {
            return Ok(());
        }
        let nonce = rand::random::<u64>();
        let frame = wire::seal(
            key,
            installation,
            &Frame {
                session,
                nonce,
                body: Body::Sync(body),
            },
        )?;
        if send(&frame) {
            self.last_sent = Some(now);
            self.outstanding = Some(Outstanding {
                nonce,
                session,
                sent,
                at: now,
            });
        }
        Ok(())
    }
}

/// Primary: verifies a `SYNC`, checks its users against this station's
/// accounts, applies it and seals the answer. `actor` is the account check
/// (`paired_proxy_actor` with view permission in the station).
pub(crate) fn respond(
    store: &Store,
    key: &ring::signature::Ed25519KeyPair,
    installation: &str,
    session: u32,
    frame: &[u8],
    actor: impl Fn(&str) -> Option<AuthPrincipal>,
    now_ms: i64,
    busy: bool,
) -> anyhow::Result<(Vec<u8>, bool)> {
    let Frame {
        session: theirs,
        nonce,
        body,
    } = wire::open(key, installation, frame)?;
    anyhow::ensure!(
        theirs == session,
        "Recovery search SYNC for another HEALTH session"
    );
    let Body::Sync(sync) = body else {
        anyhow::bail!("The primary does not take a recovery search DELTA");
    };
    let mut actors = BTreeMap::new();
    let names = sync
        .groups
        .iter()
        .filter_map(|g| g.meta.as_ref().map(|m| m.username.as_str()))
        .chain(sync.clears.iter().map(|c| c.by.as_str()));
    for name in names {
        let lower = name.to_lowercase();
        if !actors.contains_key(&lower) {
            actors.insert(lower, actor(name));
        }
    }
    let (delta, changed) = {
        let mut inner = store.inner.lock().unwrap();
        answer(&mut inner, &sync, &actors, now_ms, budget(busy))
    };
    let reply = wire::seal(
        key,
        installation,
        &Frame {
            session,
            nonce,
            body: Body::Delta(delta),
        },
    )?;
    Ok((reply, changed))
}

/// Starts the worker on a paired primary or RRLS with a radio link.
pub(crate) fn start(state: Arc<AppState>) -> Option<tokio::task::JoinHandle<()>> {
    let pairing = Arc::new(Pairing::load().ok().flatten()?);
    let rrls = crate::rrls::is_rrls();
    let peer_role = if rrls { "primary" } else { "rrls" };
    if pairing
        .public
        .peers
        .iter()
        .filter(|p| p.role == peer_role)
        .count()
        != 1
    {
        return None;
    }
    let mesh = crate::rrls::settings_transport()?;
    if rrls {
        state.recovery_search.inner.lock().unwrap().forward = true;
    }
    let mut shutdown = state.shutdown_subscribe();
    Some(tokio::spawn(async move {
        let mut observer = Observer::new();
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let installation = pairing.public.installation_id.clone();
        let key = pairing.mission_signing_key();
        loop {
            tokio::select! {_ = shutdown.recv() => break, _ = interval.tick() => {}}
            let (now, session, frames, busy) = {
                let mut mesh = mesh.lock().unwrap();
                let now = mesh.now();
                let session = if rrls {
                    let (connected, session) = mesh.mode_sync_link(now);
                    session.filter(|_| connected && mesh.settings_available(now))
                } else {
                    mesh.operating_mode_session(now)
                };
                let frames: Vec<Vec<u8>> =
                    (0..4).filter_map(|_| mesh.take_recovery_search()).collect();
                let busy = mesh.background_busy(now);
                (now, session, frames, busy)
            };
            for frame in frames {
                if rrls {
                    if let Err(error) =
                        observer.receive(&state.recovery_search, key, &installation, &frame)
                    {
                        log::debug!("Ignored recovery search frame: {error}");
                    }
                    continue;
                }
                let Some(session) = session else { continue };
                let auth = state.auth.clone();
                let store = state.recovery_search.clone();
                let installation = installation.clone();
                let pairing = pairing.clone();
                let result = tokio::task::spawn_blocking(move || {
                    respond(
                        &store,
                        pairing.mission_signing_key(),
                        &installation,
                        session,
                        &frame,
                        |user| {
                            auth.paired_proxy_actor(user, crate::auth::Permission::ViewData)
                                .ok()
                        },
                        now_ms(),
                        busy,
                    )
                })
                .await;
                match result {
                    Ok(Ok((reply, changed))) => {
                        if changed {
                            save_now(&state);
                        }
                        let mut link = mesh.lock().unwrap();
                        let now = link.now();
                        link.queue_background(&reply, now);
                    }
                    Ok(Err(error)) => log::debug!("Ignored recovery search frame: {error}"),
                    Err(error) => log::warn!("Recovery search sync failed: {error}"),
                }
            }
            if rrls && let Some(session) = session {
                let result = observer.poll(
                    &state.recovery_search,
                    key,
                    &installation,
                    session,
                    now,
                    busy,
                    |frame| {
                        let mut link = mesh.lock().unwrap();
                        let now = link.now();
                        link.queue_background(frame, now)
                    },
                );
                if let Err(error) = result {
                    log::warn!("Recovery search sync: {error}");
                }
            }
        }
    }))
}
