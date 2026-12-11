//! Primary-authoritative operating mode over the existing authenticated settings budget.
//! This changes observer metadata, never compiled capabilities or actuation authority.
use crate::{state::AppState, station_pairing::Pairing};
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::get,
};
use ring::signature::{self, KeyPair};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
pub mod profile;
const MAGIC: &[u8] = b"OM\x01";
const DISPLAY_MAGIC: &[u8] = b"OM\x02";
const DOMAIN: &[u8] = b"gs-primary-operating-mode-v1\0";
const MAX_WIRE: usize = 1024;
const CHALLENGE_TTL_MS: u64 = 30_000;
const RETRY_MS: u64 = 5_000;
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Normal,
    Hitl,
    TestFire,
    Testing,
    IntegratedGroundTest,
}
/// The station mode in force now (see [`crate::runtime_mode`]).
pub fn local_mode() -> Mode {
    crate::runtime_mode::current()
}
#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub effective_mode: Option<Mode>,
    pub local_build_mode: Mode,
    pub execution_mode: &'static str,
    pub output_domain: &'static str,
    pub primary_station: Option<String>,
    pub synchronized: bool,
    pub persisted: bool,
    pub local_capabilities_match: bool,
    pub error: Option<String>,
    pub authority: &'static str,
    pub(crate) retained_configuration: Option<crate::command_proxy::retained_config::Snapshot>,
    /// What `effective_mode` means to a client ([`profile`]); set by [`snapshot`].
    pub mode_profile: Option<profile::Profile>,
}
impl Snapshot {
    fn unknown() -> Self {
        Self {
            effective_mode: None,
            local_build_mode: local_mode(),
            execution_mode: execution_mode(),
            output_domain: output_domain(),
            primary_station: None,
            synchronized: false,
            persisted: false,
            local_capabilities_match: false,
            error: None,
            authority: "unknown",
            retained_configuration: None,
            mode_profile: None,
        }
    }
}
fn execution_mode() -> &'static str {
    if crate::flight_sim_runtime::enabled() {
        "flight_sim"
    } else if crate::rrls_sim_primary::enabled() {
        "simulated_primary"
    } else {
        "compiled_mode"
    }
}
fn output_domain() -> &'static str {
    if crate::flight_sim_runtime::enabled() || crate::rrls_sim_primary::enabled() {
        "simulated"
    } else {
        "build_defined"
    }
}
static STATUS: OnceLock<Mutex<Snapshot>> = OnceLock::new();
pub fn snapshot() -> Snapshot {
    if !crate::rrls::is_rrls() {
        return Snapshot {
            effective_mode: Some(local_mode()),
            local_build_mode: local_mode(),
            execution_mode: execution_mode(),
            output_domain: output_domain(),
            primary_station: None,
            synchronized: true,
            persisted: false,
            local_capabilities_match: true,
            error: None,
            authority: "local_primary",
            retained_configuration: None,
            mode_profile: Some(profile::profile(local_mode())),
        };
    }
    let mut snapshot = STATUS
        .get_or_init(|| Mutex::new(Snapshot::unknown()))
        .lock()
        .unwrap()
        .clone();
    // The primary's mode from its station-state broadcast, shown at once.
    // Display only: until the mode sync verifies it, it is not synchronized,
    // so it enables no command capability (command_proxy needs both).
    if let Some(mode) = crate::station_state::presented_mode()
        && snapshot.effective_mode != Some(mode)
    {
        snapshot.effective_mode = Some(mode);
        snapshot.synchronized = false;
        snapshot.local_capabilities_match = mode == local_mode();
    }
    snapshot.retained_configuration = Some(crate::command_proxy::retained_config::snapshot(
        snapshot.effective_mode,
        snapshot.synchronized,
    ));
    snapshot.mode_profile = snapshot.effective_mode.map(profile::profile);
    snapshot
}
/// RRLS: the primary's mode from its station-state broadcast. A mode that
/// differs from the verified one is shown at once (`snapshot`, not
/// synchronized) and asks the mode sync to verify again: the unpaired display
/// sync re-queries; the signed sync keeps its per-generation rule (an
/// in-process switch keeps the primary's generation, so only a new HEALTH
/// session verifies it).
pub(crate) fn observe_primary_mode(mode: Mode) {
    let verified = STATUS
        .get_or_init(|| Mutex::new(Snapshot::unknown()))
        .lock()
        .unwrap()
        .effective_mode;
    if verified.is_some_and(|verified| verified != mode) {
        REVERIFY.store(true, std::sync::atomic::Ordering::Release);
    }
}
static REVERIFY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
pub(crate) fn reverify_requested_for_test() -> bool {
    REVERIFY.load(std::sync::atomic::Ordering::Acquire)
}
/// The mode the mode sync itself verified (no broadcast).
#[cfg(test)]
pub(crate) fn verified_mode_for_test() -> Option<Mode> {
    STATUS
        .get_or_init(|| Mutex::new(Snapshot::unknown()))
        .lock()
        .unwrap()
        .effective_mode
}
pub(crate) fn recognizes(wire: &[u8]) -> bool {
    wire.starts_with(MAGIC) || wire.starts_with(DISPLAY_MAGIC)
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Query {
        nonce: String,
    },
    Reply {
        nonce: String,
        generation: u64,
        mode: Mode,
    },
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    installation: String,
    issuer: String,
    recipient: String,
    message: Message,
}
fn signed(wire: &[u8]) -> Vec<u8> {
    [DOMAIN, wire].concat()
}
fn seal(pairing: &Pairing, recipient: &str, message: Message) -> anyhow::Result<Vec<u8>> {
    let e = Envelope {
        installation: pairing.public.installation_id.clone(),
        issuer: pairing.public.station_id.clone(),
        recipient: recipient.into(),
        message,
    };
    let mut wire = MAGIC.to_vec();
    wire.extend(serde_json::to_vec(&e)?);
    let signature = pairing.mission_signing_key().sign(&signed(&wire));
    wire.extend_from_slice(signature.as_ref());
    anyhow::ensure!(wire.len() <= MAX_WIRE, "Mode envelope too large");
    Ok(wire)
}
fn open(pairing: &Pairing, wire: &[u8]) -> anyhow::Result<Envelope> {
    anyhow::ensure!(
        wire.starts_with(MAGIC) && (MAGIC.len() + 64..=MAX_WIRE).contains(&wire.len()),
        "Invalid mode envelope"
    );
    let end = wire.len() - 64;
    signature::UnparsedPublicKey::new(
        &signature::ED25519,
        pairing.mission_signing_key().public_key().as_ref(),
    )
    .verify(&signed(&wire[..end]), &wire[end..])
    .map_err(|_| anyhow::anyhow!("Invalid mode signature"))?;
    let e: Envelope = serde_json::from_slice(&wire[MAGIC.len()..end])?;
    anyhow::ensure!(
        e.installation == pairing.public.installation_id
            && e.recipient == pairing.public.station_id
            && pairing.public.peers.iter().any(|p| p.id == e.issuer),
        "Unpaired mode identity"
    );
    Ok(e)
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u8,
    installation: String,
    primary: String,
    signed_reply: Vec<u8>,
}
fn save(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = path.with_extension("mode-pending");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}
struct Runtime {
    observer: bool,
    primary: Option<String>,
    path: PathBuf,
    generation: u64,
    mode: Option<Mode>,
    persisted: bool,
    last_verified: Option<u64>,
    pending: Option<(String, u64)>,
    last_sent: Option<u64>,
    connected: bool,
    mesh_session: Option<u32>,
    reply: Option<Vec<u8>>,
    error: Option<String>,
}
impl Runtime {
    fn new(pairing: &Pairing, observer: bool, path: PathBuf) -> anyhow::Result<Self> {
        let primaries = pairing
            .public
            .peers
            .iter()
            .filter(|p| p.role == "primary")
            .collect::<Vec<_>>();
        anyhow::ensure!(
            !observer || primaries.len() == 1,
            "Exactly one authoritative primary must be paired"
        );
        let mut this = Self {
            observer,
            primary: primaries.first().map(|p| p.id.clone()),
            path,
            generation: 0,
            mode: None,
            persisted: false,
            last_verified: None,
            pending: None,
            last_sent: None,
            connected: false,
            mesh_session: None,
            reply: None,
            error: None,
        };
        if observer {
            if this.path.exists() {
                let bytes = std::fs::read(&this.path)?;
                anyhow::ensure!(bytes.len() <= MAX_WIRE * 5, "Oversized saved mode");
                let saved: Saved = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(
                    saved.version == 1
                        && saved.installation == pairing.public.installation_id
                        && Some(&saved.primary) == this.primary.as_ref(),
                    "Saved mode authority changed"
                );
                let e = open(pairing, &saved.signed_reply)?;
                match e.message {
                    Message::Reply {
                        generation, mode, ..
                    } if Some(&e.issuer) == this.primary.as_ref() => {
                        this.generation = generation;
                        this.mode = Some(mode);
                        this.persisted = true;
                    }
                    _ => anyhow::bail!("Invalid saved primary mode"),
                }
            }
        } else {
            // A durable primary boot generation rejects older replies after an
            // RRLS has observed a newer primary process/configuration.
            let previous = if this.path.exists() {
                serde_json::from_slice::<u64>(&std::fs::read(&this.path)?)?
            } else {
                0
            };
            this.generation = previous
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("Mode generation exhausted"))?;
            save(&this.path, &serde_json::to_vec(&this.generation)?)?;
        }
        Ok(this)
    }
    fn snapshot(&self, now: u64) -> Snapshot {
        Snapshot {
            effective_mode: self.mode,
            local_build_mode: local_mode(),
            execution_mode: execution_mode(),
            output_domain: output_domain(),
            primary_station: self.primary.clone(),
            synchronized: self.connected && self.last_verified.is_some_and(|v| now >= v),
            persisted: self.persisted,
            local_capabilities_match: self.mode == Some(local_mode()),
            error: self.error.clone(),
            authority: "paired_signature",
            retained_configuration: None,
            mode_profile: None,
        }
    }
    fn receive(&mut self, pairing: &Pairing, wire: &[u8], now: u64) -> anyhow::Result<()> {
        let e = open(pairing, wire)?;
        if self.observer {
            anyhow::ensure!(
                Some(&e.issuer) == self.primary.as_ref(),
                "Mode publisher is not the primary"
            );
            let Message::Reply {
                nonce,
                generation,
                mode,
            } = e.message
            else {
                anyhow::bail!("RRLS cannot author mode")
            };
            anyhow::ensure!(
                self.connected
                    && self.pending.as_ref().is_some_and(|(n, at)| *n == nonce
                        && now >= *at
                        && now - *at < CHALLENGE_TTL_MS),
                "Stale/replayed mode challenge"
            );
            anyhow::ensure!(
                generation >= self.generation
                    && (generation != self.generation || self.mode.is_none_or(|old| old == mode)),
                "Replayed/conflicting mode generation"
            );
            if !self.persisted || self.mode != Some(mode) || self.generation != generation {
                let saved = Saved {
                    version: 1,
                    installation: pairing.public.installation_id.clone(),
                    primary: e.issuer,
                    signed_reply: wire.to_vec(),
                };
                save(&self.path, &serde_json::to_vec(&saved)?)?;
            }
            // A failed durable write must not expose an effective update.
            self.mode = Some(mode);
            self.generation = generation;
            self.persisted = true;
            self.last_verified = Some(now);
            self.pending = None;
            self.error = None;
        } else {
            anyhow::ensure!(
                pairing
                    .public
                    .peers
                    .iter()
                    .any(|p| p.id == e.issuer && p.role == "rrls"),
                "Only a paired observer may query mode"
            );
            let Message::Query { nonce } = e.message else {
                anyhow::bail!("Primary mode cannot be changed remotely")
            };
            anyhow::ensure!(
                nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid mode nonce"
            );
            self.reply = Some(seal(
                pairing,
                &e.issuer,
                Message::Reply {
                    nonce,
                    generation: self.generation,
                    mode: local_mode(),
                },
            )?);
        }
        Ok(())
    }
    fn connect(&mut self, connected: bool) {
        if self.connected != connected {
            self.pending = None;
            self.last_sent = None;
            self.last_verified = None;
            self.reply = None;
        }
        self.connected = connected;
    }
    fn connect_mesh(&mut self, connected: bool, session: Option<u32>) {
        if self.mesh_session != session {
            self.connect(false);
            self.mesh_session = session;
        }
        self.connect(connected);
    }
    fn step(&mut self, pairing: &Pairing, connected: bool, now: u64) -> anyhow::Result<()> {
        self.connect(connected);
        if !connected {
            return Ok(());
        }
        if !self.observer {
            if let Some(wire) = self.reply.as_ref()
                && crate::mission_sync::wire::offer(
                    crate::mission_sync::wire::Class::ModeReply,
                    wire,
                )
            {
                self.reply = None;
            }
            return Ok(());
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, at)| now < *at || now - *at >= CHALLENGE_TTL_MS)
        {
            self.pending = None;
        }
        // Build mode stays fixed until this connection ends. Retry the
        // challenge only until the first verified reply.
        if self.last_verified.is_none()
            && self
                .last_sent
                .is_none_or(|v| now < v || now - v >= RETRY_MS)
        {
            let (nonce, at) = self
                .pending
                .get_or_insert_with(|| (format!("{:032x}", rand::random::<u128>()), now));
            let wire = seal(
                pairing,
                self.primary.as_deref().expect("validated primary"),
                Message::Query {
                    nonce: nonce.clone(),
                },
            )?;
            if crate::mission_sync::wire::offer(crate::mission_sync::wire::Class::ModeQuery, &wire)
            {
                self.last_sent = Some(now);
                let _ = at;
            }
        }
        Ok(())
    }
}
/// RRLS simulation only: the primary half of the signed mode protocol, held by
/// the simulated primary with its own isolated generation file. It answers a
/// verified RRLS query with this build's mode and can never author a change.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct SimulatedPrimaryMode(Runtime);
#[cfg_attr(not(unix), allow(dead_code))]
impl SimulatedPrimaryMode {
    pub(crate) fn new(pairing: &Pairing, path: PathBuf) -> anyhow::Result<Self> {
        Ok(Self(Runtime::new(pairing, false, path)?))
    }
    pub(crate) fn receive(&mut self, pairing: &Pairing, wire: &[u8], now: u64) -> Option<Vec<u8>> {
        match self.0.receive(pairing, wire, now) {
            Ok(()) => self.0.reply.take(),
            Err(error) => {
                log::debug!("Simulated primary ignored a mode frame: {error}");
                None
            }
        }
    }
}
// This protocol is deliberately non-authorizing. Its session is the already
// accepted primary HEALTH session; a fresh random challenge rejects buffered
// replies. No unsigned message enters the paired-signature runtime.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DisplaySaved {
    version: u8,
    mode: Mode,
}
struct DisplayRuntime {
    observer: bool,
    path: PathBuf,
    session: Option<u32>,
    mode: Option<Mode>,
    persisted: bool,
    pending: Option<(u128, u64)>,
    last_sent: Option<u64>,
    verified: Option<u64>,
    reply: Option<Vec<u8>>,
    error: Option<String>,
}
fn display_frame(session: u32, nonce: u128, mode: Option<Mode>) -> Vec<u8> {
    let mut wire = DISPLAY_MAGIC.to_vec();
    wire.push(u8::from(mode.is_some()));
    wire.extend(session.to_le_bytes());
    wire.extend(nonce.to_le_bytes());
    if let Some(mode) = mode {
        wire.push(match mode {
            Mode::Normal => 0,
            Mode::Hitl => 1,
            Mode::TestFire => 2,
            Mode::Testing => 3,
            Mode::IntegratedGroundTest => 4,
        });
    }
    wire
}
impl DisplayRuntime {
    fn new(observer: bool, path: PathBuf) -> anyhow::Result<Self> {
        let mode = if path.exists() {
            let bytes = std::fs::read(&path)?;
            anyhow::ensure!(bytes.len() <= 128, "Oversized saved display mode");
            let saved: DisplaySaved = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(saved.version == 2, "Invalid saved display mode version");
            Some(saved.mode)
        } else {
            None
        };
        Ok(Self {
            observer,
            path,
            session: None,
            mode,
            persisted: mode.is_some(),
            pending: None,
            last_sent: None,
            verified: None,
            reply: None,
            error: None,
        })
    }
    fn connect(&mut self, session: Option<u32>) {
        if self.session != session {
            self.pending = None;
            self.last_sent = None;
            self.verified = None;
            self.reply = None;
        }
        self.session = session;
    }
    fn receive(&mut self, wire: &[u8], now: u64) -> anyhow::Result<()> {
        anyhow::ensure!(
            wire.starts_with(DISPLAY_MAGIC) && matches!(wire.len(), 24 | 25),
            "Invalid display mode envelope"
        );
        let session = u32::from_le_bytes(wire[4..8].try_into()?);
        anyhow::ensure!(
            Some(session) == self.session,
            "Display mode session is not current"
        );
        let nonce = u128::from_le_bytes(wire[8..24].try_into()?);
        if self.observer {
            anyhow::ensure!(
                wire.len() == 25 && wire[3] == 1,
                "Observer cannot author mode"
            );
            anyhow::ensure!(
                self.pending
                    .is_some_and(|(n, at)| n == nonce && now >= at && now - at < CHALLENGE_TTL_MS),
                "Stale/replayed display challenge"
            );
            let mode = match wire[24] {
                0 => Mode::Normal,
                1 => Mode::Hitl,
                2 => Mode::TestFire,
                3 => Mode::Testing,
                4 => Mode::IntegratedGroundTest,
                _ => anyhow::bail!("Invalid display mode"),
            };
            if !self.persisted || self.mode != Some(mode) {
                save(
                    &self.path,
                    &serde_json::to_vec(&DisplaySaved { version: 2, mode })?,
                )?;
            }
            self.mode = Some(mode);
            self.persisted = true;
            self.verified = Some(now);
            self.pending = None;
            self.error = None;
        } else {
            anyhow::ensure!(
                wire.len() == 24 && wire[3] == 0,
                "Primary mode cannot be changed remotely"
            );
            self.reply = Some(display_frame(session, nonce, Some(local_mode())));
        }
        Ok(())
    }
    fn step(&mut self, now: u64) {
        let Some(session) = self.session else { return };
        if !self.observer {
            if let Some(wire) = self.reply.as_ref()
                && crate::mission_sync::wire::offer(
                    crate::mission_sync::wire::Class::ModeReply,
                    wire,
                )
            {
                self.reply = None;
            }
            return;
        }
        if self
            .pending
            .is_some_and(|(_, at)| now < at || now - at >= CHALLENGE_TTL_MS)
        {
            self.pending = None;
        }
        if self.verified.is_none()
            && self
                .last_sent
                .is_none_or(|v| now < v || now - v >= RETRY_MS)
        {
            let (nonce, _) = *self
                .pending
                .get_or_insert_with(|| (rand::random::<u128>(), now));
            if crate::mission_sync::wire::offer(
                crate::mission_sync::wire::Class::ModeQuery,
                &display_frame(session, nonce, None),
            ) {
                self.last_sent = Some(now);
            }
        }
    }
    fn snapshot(&self, now: u64) -> Snapshot {
        Snapshot {
            effective_mode: self.mode,
            local_build_mode: local_mode(),
            execution_mode: execution_mode(),
            output_domain: output_domain(),
            primary_station: None,
            synchronized: self.session.is_some() && self.verified.is_some_and(|v| now >= v),
            persisted: self.persisted,
            local_capabilities_match: self.mode == Some(local_mode()),
            error: self.error.clone(),
            authority: "mesh_session",
            retained_configuration: None,
            mode_profile: None,
        }
    }
}
enum WorkerRuntime {
    Signed(Runtime),
    Display(DisplayRuntime),
}
struct Observation {
    now: u64,
    connected: bool,
    session: Option<u32>,
    frames: Vec<Vec<u8>>,
}
impl WorkerRuntime {
    fn new(pairing: Option<&Pairing>, observer: bool, path: PathBuf) -> anyhow::Result<Self> {
        match pairing {
            Some(pairing) => Ok(Self::Signed(Runtime::new(pairing, observer, path)?)),
            None => Ok(Self::Display(DisplayRuntime::new(observer, path)?)),
        }
    }
    /// `verified` is set when any peer frame passed verification.
    fn poll(
        &mut self,
        pairing: Option<&Pairing>,
        observation: Observation,
        verified: &mut bool,
    ) -> anyhow::Result<Snapshot> {
        let Observation {
            now,
            connected,
            session,
            frames,
        } = observation;
        match self {
            Self::Signed(rt) => {
                let pairing =
                    pairing.ok_or_else(|| anyhow::anyhow!("Signed runtime has no pairing"))?;
                // Invalidate the old challenge before receiving any buffered reply.
                rt.connect_mesh(connected, session);
                for wire in frames {
                    match rt.receive(pairing, &wire, now) {
                        Ok(_) => *verified = true,
                        Err(error) => rt.error = Some(error.to_string()),
                    }
                }
                rt.step(pairing, connected, now)?;
                Ok(rt.snapshot(now))
            }
            Self::Display(rt) => {
                anyhow::ensure!(pairing.is_none(), "Configured pairing cannot downgrade");
                rt.connect(session);
                if rt.observer && REVERIFY.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    rt.pending = None;
                    rt.last_sent = None;
                    rt.verified = None;
                }
                for wire in frames {
                    match rt.receive(&wire, now) {
                        Ok(_) => *verified = true,
                        Err(error) => rt.error = Some(error.to_string()),
                    }
                }
                rt.step(now);
                Ok(rt.snapshot(now))
            }
        }
    }
}
pub fn start(state: Arc<AppState>) -> Option<tokio::task::JoinHandle<()>> {
    let pairing = match Pairing::load() {
        Ok(p) => p.map(Arc::new),
        Err(e) => {
            // Configured trust failure must never downgrade to unsigned metadata.
            log::warn!("Mode pairing unavailable: {e}");
            let mut status = STATUS
                .get_or_init(|| Mutex::new(Snapshot::unknown()))
                .lock()
                .unwrap();
            status.error = Some(format!("Configured pairing unavailable: {e}"));
            return None;
        }
    };
    let mesh = crate::rrls::settings_transport()?;
    let observer = crate::rrls::is_rrls();
    let path = std::env::var_os("GS_STATION_MODE_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let name = pairing.as_ref().map_or_else(
                || {
                    if observer {
                        "rrls-display"
                    } else {
                        "primary-display"
                    }
                    .to_string()
                },
                |p| p.public.station_id.clone(),
            );
            PathBuf::from("data").join(format!("station-mode-{name}.json"))
        });
    let runtime = Arc::new(Mutex::new(None::<WorkerRuntime>));
    let mut shutdown = state.shutdown_subscribe();
    Some(tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_millis(500));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = ticks.tick() => {}
            }
            let observation = {
                let mut link = mesh.lock().unwrap();
                let now = link.now();
                let (connected, session) = mode_link(&link, now);
                Observation {
                    now,
                    connected,
                    session,
                    frames: (0..4).filter_map(|_| link.take_operating_mode()).collect(),
                }
            };
            let now = observation.now;
            let (runtime, pairing, path) = (runtime.clone(), pairing.clone(), path.clone());
            // Exactly one bounded blocking job per tick, awaited before another.
            // Persistence and signature operations never hold the radio lock.
            let mut peer_verified = false;
            let work = tokio::task::spawn_blocking(move || -> anyhow::Result<(Snapshot, bool)> {
                let mut runtime = runtime.lock().unwrap();
                if runtime.is_none() {
                    *runtime = Some(WorkerRuntime::new(pairing.as_deref(), observer, path)?);
                }
                let mut verified = false;
                let snapshot = runtime.as_mut().unwrap().poll(
                    pairing.as_deref(),
                    observation,
                    &mut verified,
                )?;
                Ok((snapshot, verified))
            })
            .await;
            {
                let mut status = STATUS
                    .get_or_init(|| Mutex::new(Snapshot::unknown()))
                    .lock()
                    .unwrap();
                match work {
                    Ok(Ok((snapshot, verified))) => {
                        *status = snapshot;
                        peer_verified = verified;
                    }
                    other => {
                        status.synchronized = false;
                        status.error = Some(format!("Mode synchronization unavailable: {other:?}"));
                    }
                }
            }
            if peer_verified && !observer {
                mesh.lock().unwrap().note_verified_peer(now);
            }
            crate::mission_sync::wire::flush(&mesh, now);
        }
    }))
}
async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(error) =
        crate::web::authorize_headers(&state, &headers, crate::auth::Permission::ViewData).await
    {
        return error;
    }
    Json(snapshot()).into_response()
}
pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/station_mode", get(status))
}
/// The mesh link the mode worker follows (connected, session).
fn mode_link(link: &crate::rrls::Mesh, now: u64) -> (bool, Option<u32>) {
    link.mode_sync_link(now)
}

#[cfg(test)]
mod tests;
