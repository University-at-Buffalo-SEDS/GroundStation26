//! Bounded local WebSocket voice chat, with an opt-in RRLS Codec2 radio bridge.
//! Camera/video recording is outside the radio voice path; voice chat is
//! recorded only when the deployment opts in (`voice/recorder.rs`).
use crate::{auth::Permission, state::AppState};
#[path = "voice/floor.rs"]
mod floor;
#[path = "voice/moderation.rs"]
mod moderation;
#[path = "voice/moderation_store.rs"]
mod moderation_store;
#[path = "voice/normalize.rs"]
mod normalize;
#[path = "voice/pairing.rs"]
mod pairing;
#[path = "voice/program.rs"]
mod program;
#[path = "voice/recorder.rs"]
pub(crate) mod recorder;
#[path = "voice/stream_cut.rs"]
mod stream_cut;
#[path = "voice/stream_gain.rs"]
pub(crate) mod stream_gain;
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::{Html, IntoResponse},
    routing::get,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex, mpsc};

const FRAME_BYTES: usize = 640; // mono signed PCM16 little endian, 16 kHz, 20 ms
const FRAME_SAMPLES: usize = FRAME_BYTES / 2;
/// Largest Opus packet accepted for one 20 ms frame (24 kbit/s needs ~60 B).
const MAX_OPUS_BYTES: usize = 400;
/// Opus bit rate the station encodes PCM speakers at for Opus listeners.
const OPUS_BITRATE: i32 = 24_000;
/// Sender id of audio received over the RRLS radio bridge.
const RADIO_SPEAKER: u32 = 0xffff_fffe;
/// The refusal of recorded voice chat to a deafened account (`recording_bundle`).
#[cfg(test)]
pub(crate) use stream_cut::CUT_BUNDLE_TEXT as STREAM_CUT_BUNDLE_TEXT;
#[cfg(test)]
pub(crate) use stream_cut::NOT_READY_BUNDLE_TEXT as STREAM_CUT_NOT_READY_BUNDLE_TEXT;
pub(crate) const STREAM_DEAFENED_BUNDLE_TEXT: &str =
    "Deafened by an admin: recorded voice chat is not available to this account";

/// Audio encoding of one participant's binary frames, chosen in the `auth`
/// message. Browsers use PCM16 (640 B per 20 ms); the watch apps use Opus
/// (one packet per 20 ms, 16 kHz mono) to save radio time and battery. The
/// station decodes Opus to PCM16 for the shared pipeline (relay to PCM
/// listeners, audience program, radio bridge) and sends each listener audio
/// in its own codec, so both kinds share one channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Codec {
    #[default]
    Pcm16,
    Opus,
}

fn opus_encoder() -> Option<opus::Encoder> {
    let mut encoder =
        opus::Encoder::new(16_000, opus::Channels::Mono, opus::Application::Voip).ok()?;
    encoder
        .set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE))
        .ok()?;
    Some(encoder)
}

/// One 20 ms PCM16 frame to an Opus packet; the encoder is created on first use.
fn opus_encode(encoder: &mut Option<opus::Encoder>, pcm: &[u8]) -> Option<Vec<u8>> {
    if encoder.is_none() {
        *encoder = opus_encoder();
    }
    let samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut out = [0u8; MAX_OPUS_BYTES];
    let n = encoder.as_mut()?.encode(&samples, &mut out).ok()?;
    Some(out[..n].to_vec())
}

/// One Opus packet to exactly one 20 ms PCM16 frame; anything else is refused.
fn opus_decode(decoder: &mut opus::Decoder, packet: &[u8]) -> Option<Vec<u8>> {
    if packet.is_empty() || packet.len() > MAX_OPUS_BYTES {
        return None;
    }
    let mut samples = [0i16; FRAME_SAMPLES];
    let n = decoder.decode(packet, &mut samples, false).ok()?;
    (n == FRAME_SAMPLES).then(|| samples.iter().flat_map(|s| s.to_le_bytes()).collect())
}

fn framed(speaker: u32, payload: &[u8]) -> Message {
    let mut packet = Vec::with_capacity(4 + payload.len());
    packet.extend_from_slice(&speaker.to_le_bytes());
    packet.extend_from_slice(payload);
    Message::Binary(packet.into())
}

struct AudioFrame {
    sequence: u64,
    speaker: u32,
    created: std::time::Instant,
    pcm: Vec<u8>,
    /// Programme commentary (not crew audio: a deafened listener still
    /// hears it, `VoiceHub::crew_audible`).
    commentary: bool,
}
#[derive(Default)]
struct BroadcastHistory {
    enabled: bool,
    commentary_enabled: bool,
    generation: u64,
    next: u64,
    frames: VecDeque<AudioFrame>,
    /// Per-speaker levelling of the stream's audio (`normalize`), applied
    /// as a frame enters the history, before any mix-level stage.
    levels: normalize::Normalizer,
}
#[derive(Default)]
pub(crate) struct VoiceHub {
    history: Mutex<BroadcastHistory>,
    /// The voice relay whose moderation the stream follows (set by
    /// `router`). Without it no account hears crew audio in the stream.
    relay: std::sync::OnceLock<std::sync::Weak<VoiceState>>,
}

impl VoiceHub {
    pub(crate) async fn set_mix(&self, enabled: bool, commentary: bool) {
        let mut history = self.history.lock().await;
        if history.enabled != enabled || history.commentary_enabled != commentary {
            history.enabled = enabled;
            history.commentary_enabled = commentary;
            history.generation += 1;
            history.frames.clear();
        }
    }
    async fn enabled(&self) -> bool {
        self.history.lock().await.enabled
    }
    async fn commentary_enabled(&self) -> bool {
        self.history.lock().await.commentary_enabled
    }
    async fn capture(&self, speaker: u32, pcm: &[u8]) {
        recorder::submit(
            if speaker == RADIO_SPEAKER {
                "radio"
            } else {
                "crew"
            },
            speaker,
            pcm,
        );
        self.capture_source(speaker, pcm, false).await;
    }
    async fn capture_program(&self, speaker: u32, pcm: &[u8]) {
        self.capture_source(speaker, pcm, true).await;
    }
    async fn capture_source(&self, speaker: u32, pcm: &[u8], commentary: bool) {
        // A deafened stream keeps crew and radio audio out of the buffer.
        if !commentary && self.crew_cut() {
            return;
        }
        let mut history = self.history.lock().await;
        if if commentary {
            !history.commentary_enabled
        } else {
            !history.enabled
        } {
            return;
        }
        history.next += 1;
        let sequence = history.next;
        let created = std::time::Instant::now();
        let mut pcm = pcm.to_vec();
        history
            .levels
            .process(speaker, &mut pcm, created, normalize::Settings::current());
        history.frames.push_back(AudioFrame {
            sequence,
            speaker,
            created,
            pcm,
            commentary,
        });
        while history.frames.len() > 45_000
            || history
                .frames
                .front()
                .is_some_and(|f| f.created.elapsed() > Duration::from_secs(70))
        {
            history.frames.pop_front();
        }
    }
    /// Loads the relay's stored state now (tests: the audio paths only
    /// start a load in the background).
    #[cfg(test)]
    pub(crate) async fn load_for_test(&self) {
        if let Some(state) = self.relay.get().and_then(std::sync::Weak::upgrade) {
            assert!(state.ready().await, "voice moderation state loads");
        }
    }
    /// The speaker left the call or commentary: its stream levelling state
    /// is dropped (`normalize`).
    async fn speaker_left(&self, speaker: u32) {
        self.history.lock().await.levels.forget(speaker);
    }
    /// A frame `age` old in the mix, crew or commentary (tests).
    #[cfg(test)]
    pub(crate) async fn push_aged_frame(&self, speaker: u32, commentary: bool, age: Duration) {
        self.capture_source(speaker, &[1; FRAME_BYTES], commentary)
            .await;
        if let Some(frame) = self.history.lock().await.frames.back_mut() {
            frame.created = std::time::Instant::now() - age;
        }
    }
    /// Whether `principal` may hear crew audio (crew and radio) in the
    /// stream: not while its account is deafened (`moderation`), unless it is
    /// an administrator. Fails closed: without the voice relay or its stored
    /// moderation the account hears only commentary. A request without an
    /// account (anonymous viewing) is not moderated.
    pub(crate) async fn crew_audible(&self, principal: &crate::auth::AuthPrincipal) -> bool {
        if principal.anonymous || principal.is_admin() {
            return true;
        }
        let Some(account) = principal.username.as_deref() else {
            return false;
        };
        let Some(state) = self.relay.get().and_then(std::sync::Weak::upgrade) else {
            return false;
        };
        // Never waits on a load (polled ten times a second per viewer).
        if !loaded_or_kick(&state) {
            return false;
        }
        if moderation::account_admin(&state, account).await == Some(true) {
            return true;
        }
        !state
            .moderation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .flags(account)
            .deafened
    }
    /// Monotonic server-side release gate. A viewer cannot request a shorter
    /// delay. Without `crew` (a deafened listener, `crew_audible`) or while
    /// the stream is deafened (`crew_cut`) only commentary frames are
    /// released; the cursor still advances. `gain` is the last stage
    /// (`stream_gain`).
    pub(crate) async fn audience_batch(
        &self,
        after: u64,
        delay_seconds: u32,
        crew: bool,
        gain: stream_gain::MixGain,
    ) -> serde_json::Value {
        let cut = self.crew_cut();
        let account_crew = crew;
        let crew = crew && !cut;
        let mut history = self.history.lock().await;
        while history
            .frames
            .front()
            .is_some_and(|f| f.created.elapsed() > Duration::from_secs(70))
        {
            history.frames.pop_front();
        }
        let delay = Duration::from_millis(u64::from(delay_seconds) * 1000 + 2500);
        let mut cursor = after.min(history.next);
        let mut frames = Vec::new();
        if history.enabled || history.commentary_enabled {
            let start = history
                .frames
                .partition_point(|frame| frame.sequence <= cursor);
            for frame in history.frames.iter().skip(start) {
                let age = frame.created.elapsed();
                if age < delay {
                    break;
                }
                cursor = frame.sequence;
                if age <= delay + Duration::from_millis(250) && (crew || frame.commentary) {
                    // Release stage, last: the stream mix's voice gain.
                    let pcm = stream_gain::apply(&frame.pcm, gain.db(frame.commentary));
                    frames.push(serde_json::json!({"id":frame.speaker,"pcm":base64::engine::general_purpose::STANDARD.encode(&pcm)}));
                }
            }
        }
        let mut batch = serde_json::json!({"enabled":history.enabled||history.commentary_enabled,"generation":history.generation,"cursor":cursor,"frames":frames});
        if cut {
            batch["stream_deafened"] = serde_json::json!({"message":stream_cut::CUT_TEXT});
        }
        if !account_crew {
            batch["moderation"] =
                serde_json::json!({"deafened":true,"message":moderation::STREAM_DEAFENED_TEXT});
        }
        batch
    }
}

struct Peer {
    name: String,
    /// Account the moderation state belongs to (`moderation`).
    account: String,
    /// Muted by an administrator: frames dropped, no floor (`moderation`).
    server_muted: bool,
    /// Deafened by an administrator: sent no audio (`moderation`).
    deafened: bool,
    /// Stamp of this participant's floor request (`transmitting: true`);
    /// `None` when it is not asking to talk.
    wants_since: Option<u64>,
    /// Stamp of the floor grant: only on-air talkers are forwarded (`floor`).
    on_air_since: Option<u64>,
    /// Application administrator: may override the floor (`floor` rule 4).
    priority: bool,
    /// The account is an administrator (also on its watch, which has no
    /// roles of its own): never moderated, no controls on its row.
    account_admin: bool,
    /// Last voiced frame, or the floor grant (the quiet-yield clock).
    last_voiced: std::time::Instant,
    /// Floor state last sent to this participant.
    floor_sent: FloorState,
    radio_enabled: bool,
    codec: Codec,
    /// Echo-avoidance group (`auth::voice_device_group`): a phone session and
    /// the watch it linked share one.
    group: String,
    /// Joined with a watch token.
    watch: bool,
    /// The kick fence for this account on the client's device, when it
    /// named one (`moderation::device_fence`).
    device_fence: Option<String>,
    /// Watch floor claim (see `pairing`); `None` when yielded or not a watch.
    active_since: Option<u64>,
    /// Paused because a watch of the same group holds the floor.
    held: bool,
    /// Audio to this listener: bounded to about 320 ms, oldest kept, excess
    /// dropped.
    tx: mpsc::Sender<Message>,
    /// Control messages (floor, roster, handoff…): a separate queue sent
    /// first, so a backlog of audio never drops a floor change.
    ctl: mpsc::Sender<Message>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum FloorState {
    #[default]
    Idle,
    Waiting,
    OnAir,
}

impl Peer {
    fn floor_state(&self) -> FloorState {
        match (self.on_air_since, self.wants_since) {
            (Some(_), Some(_)) => FloorState::OnAir,
            (None, Some(_)) => FloorState::Waiting,
            _ => FloorState::Idle,
        }
    }
    fn member(&self, id: u32) -> pairing::Member<'_> {
        pairing::Member {
            id,
            group: &self.group,
            watch: self.watch,
            active_since: self.active_since,
        }
    }
}

struct VoiceState {
    app: Arc<AppState>,
    hub: Arc<VoiceHub>,
    peers: Mutex<BTreeMap<u32, Peer>>,
    next: AtomicU32,
    /// Monotonic stamps for watch claims and floor requests/grants.
    claims: AtomicU64,
    program_slots: Arc<tokio::sync::Semaphore>,
    limits: floor::Limits,
    /// Administrator moderation (`moderation`). Locked after `peers`, never
    /// across an await.
    moderation: std::sync::Mutex<moderation::Moderation>,
    /// Woken when a place frees or a disable is lifted: connections waiting
    /// for a place (`"wait": true`) try again. No polling.
    lobby: tokio::sync::Notify,
    /// Connections waiting in the lobby for a place in a full call (at most
    /// `max_participants`).
    lobby_count: AtomicUsize,
    /// Connections waiting for their account's disable to end: a pool of
    /// their own (`DISABLED_LOBBY`), so they never take places from people
    /// waiting for a full call.
    disabled_lobby_count: AtomicUsize,
    /// Stored moderation loaded (once it succeeds, before anything is
    /// admitted; a failed load is tried again on the next request).
    loaded: tokio::sync::OnceCell<()>,
    /// Orders load attempts (a caller arriving during one waits for it).
    load_attempt: Mutex<()>,
    /// When the last load attempt failed: the one retry clock. Whoever asks
    /// (`ready`, or the audio path's background load, `loaded_or_kick`),
    /// the next attempt is `LOAD_RETRY` after it.
    load_failed: std::sync::Mutex<Option<std::time::Instant>>,
    /// A background load the audio path started is still running.
    load_pending: std::sync::atomic::AtomicBool,
    /// Load attempts made (each one reads the auth database).
    load_attempts: AtomicUsize,
    /// Held before each load attempt (tests: a slow database).
    #[cfg(test)]
    load_delay: std::sync::Mutex<Duration>,
    /// The station's accounts (`moderation::Accounts`), re-read when the
    /// accounts file changes. Never locked across the file read.
    accounts: std::sync::Mutex<moderation::Accounts>,
    /// The moderation endpoint's request budget, collapsed refusal audits
    /// and audit buffer (`moderation::Guard`).
    guard: moderation::Guard,
    /// Connections waiting in the lobby per account (`moderation::key`).
    lobby_accounts: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    /// Orders moderation writes (`moderation::persist`).
    persist: Mutex<()>,
    /// The moderation table created or upgraded (once per run).
    store_ready: tokio::sync::OnceCell<()>,
    /// The stream deafened by an administrator (`stream_cut`), loaded with
    /// the moderation.
    stream_cut: std::sync::Mutex<Option<stream_cut::Cut>>,
    /// Whether the station stored the last change of `stream_cut`.
    stream_cut_saved: std::sync::atomic::AtomicBool,
    /// Whether the auth database holds a deafen (as loaded, or as last
    /// stored): what a restart would do, for the unsaved-change text.
    stream_cut_stored: std::sync::atomic::AtomicBool,
}

impl VoiceState {
    fn new(app: Arc<AppState>, hub: Arc<VoiceHub>, limits: floor::Limits) -> Self {
        Self {
            app,
            hub,
            peers: Mutex::new(BTreeMap::new()),
            next: AtomicU32::new(1),
            claims: AtomicU64::new(1),
            program_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            limits,
            moderation: std::sync::Mutex::new(moderation::Moderation::default()),
            lobby: tokio::sync::Notify::new(),
            lobby_count: AtomicUsize::new(0),
            disabled_lobby_count: AtomicUsize::new(0),
            loaded: tokio::sync::OnceCell::new(),
            load_attempt: Mutex::new(()),
            load_failed: std::sync::Mutex::new(None),
            load_pending: std::sync::atomic::AtomicBool::new(false),
            load_attempts: AtomicUsize::new(0),
            #[cfg(test)]
            load_delay: std::sync::Mutex::new(Duration::ZERO),
            accounts: std::sync::Mutex::new(moderation::Accounts::default()),
            guard: moderation::Guard::default(),
            lobby_accounts: std::sync::Mutex::new(std::collections::HashMap::new()),
            persist: Mutex::new(()),
            store_ready: tokio::sync::OnceCell::new(),
            stream_cut: std::sync::Mutex::new(None),
            stream_cut_saved: std::sync::atomic::AtomicBool::new(true),
            stream_cut_stored: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Loads the stored moderation state the first time it is needed;
    /// `false` while it cannot be read. Attempts are ordered (a caller
    /// arriving during one waits for it) and, after a failure, made at most
    /// once per `LOAD_RETRY` whoever asks: the others get `false` at once,
    /// so a broken or locked auth database is not read by every request.
    async fn ready(&self) -> bool {
        if self.loaded_now() {
            return true;
        }
        let _turn = self.load_attempt.lock().await;
        if self.loaded_now() {
            return true;
        }
        if self.retry_wait() {
            return false;
        }
        self.load_attempts.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        {
            let delay = *self.load_delay.lock().unwrap();
            tokio::time::sleep(delay).await;
        }
        match moderation_store::load(self).await {
            Ok(()) => {
                let _ = self.loaded.set(());
                *self.load_failed.lock().unwrap_or_else(|e| e.into_inner()) = None;
                true
            }
            Err(_) => {
                *self.load_failed.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(std::time::Instant::now());
                false
            }
        }
    }
    /// The last load attempt failed less than `LOAD_RETRY` ago.
    fn retry_wait(&self) -> bool {
        self.load_failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < LOAD_RETRY)
    }
    /// Whether the stored state is loaded, without waiting for anything.
    fn loaded_now(&self) -> bool {
        self.loaded.initialized()
    }
}

/// After a failed load, the next attempt waits this long.
const LOAD_RETRY: Duration = Duration::from_secs(1);

/// For the audio paths, which never wait on the database: whether the
/// stored state is loaded now; when it is not, a load is started in the
/// background: one at a time, on `ready`'s own retry clock (`LOAD_RETRY`
/// after the last failure), so a failed load is retried about a second
/// later, never two throttles one after the other.
fn loaded_or_kick(state: &Arc<VoiceState>) -> bool {
    if state.loaded_now() {
        return true;
    }
    if state.retry_wait() || state.load_pending.swap(true, Ordering::AcqRel) {
        return false;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            let state = state.clone();
            runtime.spawn(async move {
                state.ready().await;
                state.load_pending.store(false, Ordering::Release);
            });
        }
        Err(_) => state.load_pending.store(false, Ordering::Release),
    }
    false
}

/// Connections one account may keep waiting in the lobby at once (a phone,
/// a watch, a browser and one spare).
const LOBBY_PER_ACCOUNT: usize = 4;
/// Connections that may wait for their account's disable to end, overall.
const DISABLED_LOBBY: usize = 16;

/// Holds a lobby place, counted in its pool (a full call or a disable) and
/// for its account; released however the connection ends.
struct LobbySeat<'a> {
    state: &'a VoiceState,
    account: String,
    disabled: bool,
}
impl<'a> LobbySeat<'a> {
    fn pool(state: &VoiceState, disabled: bool) -> (&AtomicUsize, usize) {
        if disabled {
            (&state.disabled_lobby_count, DISABLED_LOBBY)
        } else {
            (&state.lobby_count, state.limits.max_participants)
        }
    }
    /// A place for `account` in the full-call pool or, for a disabled
    /// account, the disabled pool; `None` when that pool or the account's
    /// share of the lobby is full.
    fn take(state: &'a VoiceState, account: &str, disabled: bool) -> Option<Self> {
        let key = moderation::key(account);
        let mut per = state
            .lobby_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if per.get(&key).copied().unwrap_or(0) >= LOBBY_PER_ACCOUNT {
            return None;
        }
        let (count, cap) = Self::pool(state, disabled);
        if count.fetch_add(1, Ordering::Relaxed) >= cap {
            count.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        *per.entry(key.clone()).or_insert(0) += 1;
        Some(Self {
            state,
            account: key,
            disabled,
        })
    }
}
impl Drop for LobbySeat<'_> {
    fn drop(&mut self) {
        Self::pool(self.state, self.disabled)
            .0
            .fetch_sub(1, Ordering::Relaxed);
        let mut per = self
            .state
            .lobby_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(n) = per.get_mut(&self.account) {
            *n -= 1;
            if *n == 0 {
                per.remove(&self.account);
            }
        }
    }
}

/// Sends one 20 ms frame of `speaker` to every listener it may reach (see
/// `pairing`), in each listener's codec. `speaker_opus` is the speaker's own
/// Opus packet when it sent one; PCM speakers are encoded once per frame
/// with `encoder` and only when some listener uses Opus.
fn fan_out(
    peers: &BTreeMap<u32, Peer>,
    speaker: &pairing::Member<'_>,
    pcm: &[u8],
    speaker_opus: Option<&[u8]>,
    encoder: &mut Option<opus::Encoder>,
) {
    let held: std::collections::BTreeSet<u32> = peers
        .iter()
        .filter(|(_, p)| p.held)
        .map(|(id, _)| *id)
        .collect();
    let mut pcm_packet: Option<Message> = None;
    let mut opus_packet: Option<Option<Message>> = None;
    for (id, peer) in peers {
        // Deafened by an administrator: the station sends it no audio.
        if peer.deafened || !pairing::delivers(speaker, &peer.member(*id), &held) {
            continue;
        }
        let packet = match peer.codec {
            Codec::Pcm16 => Some(
                pcm_packet
                    .get_or_insert_with(|| framed(speaker.id, pcm))
                    .clone(),
            ),
            Codec::Opus => opus_packet
                .get_or_insert_with(|| match speaker_opus {
                    Some(packet) => Some(framed(speaker.id, packet)),
                    None => opus_encode(encoder, pcm).map(|p| framed(speaker.id, &p)),
                })
                .clone(),
        };
        if let Some(packet) = packet {
            let _ = peer.tx.try_send(packet);
        }
    }
}

/// Recomputes who is held (`pairing::held`) and who is on air
/// (`floor::select`), stops a newly held peer's microphone, tells each peer
/// whose hold or floor state changed, and sends the roster when anything did.
fn rebalance(peers: &mut BTreeMap<u32, Peer>, max_talkers: usize, stamps: &AtomicU64) {
    let mut changed = false;
    let held = {
        let members: Vec<_> = peers.iter().map(|(id, p)| p.member(*id)).collect();
        pairing::held(&members)
    };
    for (id, peer) in peers.iter_mut() {
        let now_held = held.contains(id);
        if now_held == peer.held {
            continue;
        }
        changed = true;
        peer.held = now_held;
        if now_held {
            peer.wants_since = None;
            peer.radio_enabled = false;
            crate::radio_voice::release(*id);
        }
        let _ = peer.ctl.try_send(text(serde_json::json!({
            "type": "handoff",
            "held": now_held,
            "by": if now_held { "watch" } else { "" },
        })));
    }
    let now = std::time::Instant::now();
    let candidates: Vec<_> = peers
        .iter()
        .map(|(id, p)| floor::Candidate {
            id: *id,
            wants_since: p.wants_since,
            on_air_since: p.on_air_since,
            priority: p.priority,
            quiet_ms: u64::try_from(now.saturating_duration_since(p.last_voiced).as_millis())
                .unwrap_or(u64::MAX),
        })
        .collect();
    let decision = floor::select(&candidates, max_talkers, floor::QUIET_YIELD_MS);
    let talkers = decision.on_air.len();
    for (candidate, (id, peer)) in candidates.iter().zip(peers.iter_mut()) {
        let on_air = decision.on_air.contains(id);
        let displaced = decision.displaced.contains(id);
        if displaced {
            // Back of the queue; on air again when a slot frees.
            peer.wants_since = Some(stamps.fetch_add(1, Ordering::Relaxed));
        }
        if on_air != peer.on_air_since.is_some() {
            peer.on_air_since = on_air.then(|| stamps.fetch_add(1, Ordering::Relaxed));
            if on_air {
                peer.last_voiced = now;
            } else {
                crate::radio_voice::release(*id);
            }
        }
        let state = peer.floor_state();
        if state != peer.floor_sent || displaced {
            changed = true;
            peer.floor_sent = state;
            let reason = displaced.then(|| {
                if candidate.quiet_ms >= floor::QUIET_YIELD_MS {
                    "quiet"
                } else {
                    "priority"
                }
            });
            let _ = peer.ctl.try_send(text(serde_json::json!({
                "type": "floor",
                "state": state,
                "reason": reason,
                "talkers": talkers,
                "max_talkers": max_talkers,
            })));
        }
    }
    if changed {
        roster(peers);
    }
}

/// Voice chat routes with the channel limits from `GS_VOICE_MAX_PARTICIPANTS`
/// and `GS_VOICE_MAX_TALKERS` (`floor::Limits`).
pub fn routes(app: Arc<AppState>, hub: Arc<VoiceHub>) -> Router<Arc<AppState>> {
    routes_with_limits(app, hub, floor::Limits::from_env())
}

fn routes_with_limits(
    app: Arc<AppState>,
    hub: Arc<VoiceHub>,
    limits: floor::Limits,
) -> Router<Arc<AppState>> {
    log::info!(
        "voice chat: up to {} participants, {} on air at once",
        limits.max_participants,
        limits.max_talkers
    );
    router(Arc::new(VoiceState::new(app, hub, limits)))
}

fn router(voice_state: Arc<VoiceState>) -> Router<Arc<AppState>> {
    // The stream (`VoiceHub::crew_audible`) follows this relay's moderation.
    let _ = voice_state.hub.relay.set(Arc::downgrade(&voice_state));
    if crate::rrls::voice_status().0 {
        let weak = Arc::downgrade(&voice_state);
        let mut audio = crate::radio_voice::subscribe();
        tokio::spawn(async move {
            let mut encoder = None;
            let radio = pairing::Member {
                id: RADIO_SPEAKER,
                group: "radio",
                watch: false,
                active_since: None,
            };
            loop {
                let frame = match audio.recv().await {
                    Ok(frame) => frame,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                if frame.created.elapsed() > Duration::from_millis(180) {
                    continue;
                }
                let Some(state) = weak.upgrade() else {
                    break;
                };
                // A radio packet holds 320 ms. Browsers keep under 200 ms
                // queued per speaker, so release it at real time after a
                // 60 ms head start instead of in one burst.
                for (index, pcm) in frame.pcm.as_chunks::<320>().0.iter().enumerate() {
                    if index >= 3 {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                    fan_out(
                        &*state.peers.lock().await,
                        &radio,
                        &bytes,
                        None,
                        &mut encoder,
                    );
                    state.hub.capture(RADIO_SPEAKER, &bytes).await;
                }
            }
        });
    }
    Router::new()
        .route("/api/voice/ws", get(upgrade))
        .route("/api/voice/status", get(capabilities))
        .route(
            "/api/voice/moderation",
            get(moderation::get).post(moderation::post),
        )
        .route(
            "/api/voice/stream-deafen",
            get(stream_cut::get).post(stream_cut::post),
        )
        .route("/api/program/commentary/ws", get(program::upgrade))
        .route(
            "/studio-audio",
            get(|| async { Html(gs_browser_assets::STUDIO_AUDIO_HTML) }),
        )
        .route(
            "/assets/studio-audio.js",
            get(|| async {
                (
                    [("Content-Type", "text/javascript")],
                    gs_browser_assets::STUDIO_AUDIO_JS,
                )
            }),
        )
        .with_state(voice_state)
        .route(
            "/radio",
            get(|| async { Html(gs_browser_assets::VOICE_HTML) }),
        )
        .route(
            "/assets/voice.js",
            get(|| async {
                (
                    [("Content-Type", "text/javascript")],
                    gs_browser_assets::VOICE_JS,
                )
            }),
        )
        .route(
            "/assets/voice-worklet.js",
            get(|| async {
                (
                    [("Content-Type", "text/javascript")],
                    gs_browser_assets::VOICE_WORKLET_JS,
                )
            }),
        )
        .route(
            "/assets/media-login.js",
            get(|| async {
                (
                    [("Content-Type", "text/javascript")],
                    gs_browser_assets::MEDIA_LOGIN_JS,
                )
            }),
        )
}

async fn capabilities(
    State(state): State<Arc<VoiceState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let mut response = match crate::web::authorize_headers(&state.app, &headers, Permission::ViewData).await {
        Ok(p) => axum::Json(serde_json::json!({"can_transmit":!p.anonymous && p.permissions.allows(Permission::VoiceTransmit),"can_listen":!p.anonymous&&p.permissions.allows(Permission::VoiceTransmit),"can_commentate":!p.anonymous&&p.can_manage_stream(),"can_moderate":p.is_admin(),"max_participants":state.limits.max_participants,"max_talkers":state.limits.max_talkers,"commentary_enabled":state.hub.commentary_enabled().await,"broadcast_enabled":state.hub.enabled().await,"radio":crate::radio_voice::status(),"stream_deafened":state.hub.crew_cut(),"can_deafen_stream":p.is_admin()})).into_response(),
        Err(response) => response,
    };
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

async fn upgrade(State(state): State<Arc<VoiceState>>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.max_message_size(2048)
        .max_frame_size(2048)
        .on_upgrade(move |socket| connection(state, socket))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Auth {
        token: String,
        /// Binary frame encoding; PCM16 when absent (browsers).
        #[serde(default)]
        codec: Codec,
        /// An automatic rejoin after a lost connection (not a press of
        /// Join): refused after a kick (`moderation`).
        #[serde(default)]
        rejoin: bool,
        /// Wait for a place when the call is full or the account's voice is
        /// disabled, instead of being refused; joined when it frees.
        #[serde(default)]
        wait: bool,
        /// The client's own device id (the app's, kept for its run, or the
        /// page's): a kick fences this account on this device, so a renewed
        /// session (a new token) cannot rejoin past it (`moderation`).
        #[serde(default)]
        device: Option<String>,
    },
    Transmitting {
        enabled: bool,
    },
    Radio {
        enabled: bool,
    },
    /// A watch claims (`true`) or yields (`false`) its group's floor; the
    /// paired phone is held while a watch holds it. Ignored for browsers.
    Active {
        enabled: bool,
    },
    Ping,
}

fn text(value: serde_json::Value) -> Message {
    Message::Text(value.to_string().into())
}
/// `transmitting` is on air (forwarded); `waiting` is asking for the floor.
fn roster_message(peers: &BTreeMap<u32, Peer>) -> Message {
    text(
        serde_json::json!({"type":"roster", "peers":peers.iter().map(|(id,p)| {
        let state = p.floor_state();
        serde_json::json!({"id":id,"name":p.name,"transmitting":state == FloorState::OnAir,"waiting":state == FloorState::Waiting,"device":if p.watch {"watch"} else {"web"},"admin_muted":p.server_muted,"deafened":p.deafened,"admin":p.account_admin})}).collect::<Vec<_>>() }),
    )
}
fn roster(peers: &BTreeMap<u32, Peer>) {
    let message = roster_message(peers);
    for peer in peers.values() {
        let _ = peer.ctl.try_send(message.clone());
    }
}

async fn reject(socket: &mut WebSocket, reason: &str) {
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        socket.send(text(serde_json::json!({"type":"error","message":reason}))),
    )
    .await;
}

/// The session's principal when it may use voice chat now.
async fn authorized(state: &VoiceState, token: &str) -> Option<crate::auth::AuthPrincipal> {
    match state
        .app
        .auth
        .authorize_token(&state.app.auth_db, Some(token), Permission::ViewData)
        .await
    {
        Ok(p) if !p.anonymous && p.permissions.allows(Permission::VoiceTransmit) => Some(p),
        _ => None,
    }
}

async fn connection(state: Arc<VoiceState>, mut socket: WebSocket) {
    // Authenticate in the first frame: login tokens never appear in URLs or proxy logs.
    let (token, codec, rejoin, wait, device) =
        match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
            Ok(Some(Ok(Message::Text(raw)))) => match serde_json::from_str::<Control>(&raw) {
                Ok(Control::Auth {
                    token,
                    codec,
                    rejoin,
                    wait,
                    device,
                }) if !token.is_empty() => (token, codec, rejoin, wait, device),
                _ => {
                    reject(&mut socket, "Sign in before joining voice").await;
                    return;
                }
            },
            _ => return,
        };
    let mut principal = match authorized(&state, &token).await {
        Some(p) => p,
        None => {
            reject(
                &mut socket,
                "A signed-in account with the voice_transmit permission is required",
            )
            .await;
            return;
        }
    };
    if !state.ready().await {
        // Admitted without the stored mutes and disables: the auth database
        // that holds them also holds the sessions this connection was just
        // authorized from, so this window is a database fault in progress.
        // Moderation requests are refused (503) until the state loads.
        log::error!(
            "voice: {} admitted while the stored voice moderation cannot be read; stored mutes and disables do not apply until it loads",
            principal.username.as_deref().unwrap_or("participant")
        );
    }
    let limits = state.limits;
    let watch = crate::auth::is_watch_token(&token);
    let group = crate::auth::voice_device_group(&state.app.auth_db, &token).await;
    let account = principal
        .username
        .clone()
        .unwrap_or_else(|| "Participant".into());
    // The kick fence for this account on this device (`moderation`).
    let device_fence = device
        .filter(|d| moderation::valid_device(d))
        .map(|d| moderation::device_fence(&account, &d));
    // Resolved per account, so the watch of an administrator counts too.
    let mut account_admin = principal.is_admin();
    let mut decoder = match codec {
        Codec::Opus => match opus::Decoder::new(16_000, opus::Channels::Mono) {
            Ok(decoder) => Some(decoder),
            Err(_) => {
                reject(&mut socket, "Opus voice is unavailable on this station").await;
                return;
            }
        },
        Codec::Pcm16 => None,
    };
    // This speaker's frames encoded once for every Opus listener.
    let mut encoder: Option<opus::Encoder> = None;
    let id = state.next.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = mpsc::channel(16); // bounded to about 320 ms of audio per listener
    let (ctl, mut ctl_rx) = mpsc::channel(64);
    let mut peer = Some((tx, ctl));
    let mut seat: Option<LobbySeat<'_>> = None;
    let mut waiting_sent = serde_json::Value::Null;
    let mut last_message = tokio::time::Instant::now();
    let mut first = true;
    // Admission: refused, waiting in the lobby (woken by `state.lobby` or the
    // end of a disable), or joined.
    loop {
        let notified = state.lobby.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !first {
            principal = match authorized(&state, &token).await {
                Some(p) => p,
                None => {
                    reject(
                        &mut socket,
                        "A signed-in account with the voice_transmit permission is required",
                    )
                    .await;
                    return;
                }
            };
        }
        first = false;
        // Outside the call's locks: reads (rarely) the accounts file.
        account_admin = principal.is_admin()
            || moderation::account_admin(&state, &account)
                .await
                .unwrap_or(account_admin);
        let now = std::time::Instant::now();
        let refusal = {
            let mut peers = state.peers.lock().await;
            let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
            // Administrators are never moderated (`moderation::apply`); a
            // state left on an account before it became one does not apply.
            let exempt = account_admin;
            if let Some(left) = moderation.disabled_for(&account, now).filter(|_| !exempt) {
                Some((
                    moderation::disabled_refusal(left),
                    serde_json::json!({"type":"waiting","reason":"disabled","remaining_ms":moderation::millis(left),"message":moderation::disabled_text(left)}),
                    moderation.disabled_until(&account),
                ))
            } else if (rejoin || watch)
                && !exempt
                && (moderation.fenced(&group, now)
                    || device_fence
                        .as_deref()
                        .is_some_and(|fence| moderation.fenced(fence, now)))
            {
                // A kick wins over an automatic rejoin that raced it, even
                // one that asks to wait. A watch is held off whatever it
                // sends: it may have missed the notice and has no way to say
                // it is rejoining, so only a join by hand from the phone (or
                // browser) of its group lifts the fence.
                Some((moderation::kicked_refusal(), serde_json::Value::Null, None))
            } else if peers.len() >= limits.max_participants {
                let n = peers.len();
                let m = limits.max_participants;
                Some((
                    serde_json::json!({"type":"error","code":"full","message":format!("Voice channel is full ({m} participants)"),"participants":n,"max_participants":m}),
                    serde_json::json!({"type":"waiting","reason":"full","participants":n,"max_participants":m,"message":format!("Voice call is full ({n}/{m})")}),
                    None,
                ))
            } else {
                if !rejoin && !watch {
                    // A join by hand after a kick is allowed.
                    moderation.unfence(&group);
                    if let Some(fence) = &device_fence {
                        moderation.unfence(fence);
                    }
                }
                let flags = if exempt {
                    moderation::Flags::default()
                } else {
                    moderation.flags(&account)
                };
                let (tx, ctl) = peer.take().expect("admitted once");
                let _ = ctl.try_send(text(serde_json::json!({
                    "type":"joined","id":id,"sample_rate":16000,"codec":codec,
                    "frame_samples":FRAME_SAMPLES,"device":if watch {"watch"} else {"web"},
                    "max_participants":limits.max_participants,"max_talkers":limits.max_talkers,
                    "can_moderate":principal.is_admin()
                })));
                if flags != moderation::Flags::default() {
                    let _ = ctl.try_send(moderation::state_message(flags));
                }
                let mut entry = Peer {
                    name: account.clone(),
                    account: account.clone(),
                    server_muted: false,
                    deafened: false,
                    wants_since: None,
                    on_air_since: None,
                    priority: principal.is_admin(),
                    account_admin,
                    last_voiced: std::time::Instant::now(),
                    floor_sent: FloorState::Idle,
                    radio_enabled: false,
                    codec,
                    group: group.clone(),
                    device_fence: device_fence.clone(),
                    watch,
                    // A watch takes its group's floor when it joins.
                    active_since: watch.then(|| state.claims.fetch_add(1, Ordering::Relaxed)),
                    held: false,
                    tx,
                    ctl,
                };
                moderation::apply_flags(id, &mut entry, flags);
                peers.insert(id, entry);
                rebalance(&mut peers, limits.max_talkers, &state.claims);
                if principal.is_admin() {
                    moderation::send_lists(&peers, &mut moderation, now);
                }
                None
            }
        };
        let Some((refused, waiting, until)) = refusal else {
            break;
        };
        if !wait || waiting.is_null() {
            let _ = tokio::time::timeout(Duration::from_secs(2), socket.send(text(refused))).await;
            return;
        }
        // Waiting for a disable to end takes a place in its own pool; the
        // seat moves when the reason changes.
        let disabled = waiting["reason"] == "disabled";
        if seat.as_ref().is_some_and(|s| s.disabled != disabled) {
            seat = None;
        }
        if seat.is_none() {
            match LobbySeat::take(&state, &account, disabled) {
                Some(taken) => seat = Some(taken),
                None => {
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), socket.send(text(refused)))
                            .await;
                    return;
                }
            }
        }
        // Told once per change of reason (the full count only changes when
        // someone leaves, which wakes this connection anyway).
        let key = serde_json::json!([waiting["reason"], waiting["participants"]]);
        if key != waiting_sent {
            waiting_sent = key;
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), socket.send(text(waiting))).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
        let expiry = until.map(tokio::time::Instant::from_std);
        loop {
            if last_message.elapsed() > Duration::from_secs(40) {
                return;
            }
            tokio::select! {
                _ = notified.as_mut() => break,
                _ = async { match expiry { Some(at) => tokio::time::sleep_until(at).await, None => std::future::pending().await } } => break,
                // Rechecks the account now and then while it waits.
                _ = tokio::time::sleep(Duration::from_secs(30)) => break,
                incoming = socket.recv() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                        Some(Ok(_)) => last_message = tokio::time::Instant::now(),
                    }
                }
            }
        }
    }
    drop(seat);
    let mut can_transmit = principal.permissions.allows(Permission::VoiceTransmit);
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    let mut last_message = tokio::time::Instant::now();
    let mut budget = RateLimit::new();
    loop {
        tokio::select! {
            biased;
            control = ctl_rx.recv() => {
                let Some(message) = control else { break; };
                if !matches!(tokio::time::timeout(Duration::from_secs(2), socket.send(message)).await, Ok(Ok(()))) { break; }
            }
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break; };
                last_message = tokio::time::Instant::now();
                match message {
                    Message::Binary(bytes) => {
                        if !budget.accept() { break; }
                        let (pcm, own_opus) = match decoder.as_mut() {
                            None if bytes.len() == FRAME_BYTES => (bytes.to_vec(), None),
                            None => break,
                            Some(decoder) => match opus_decode(decoder, &bytes) {
                                Some(pcm) => (pcm, Some(&bytes[..])),
                                None => break,
                            },
                        };
                        let mut peers = state.peers.lock().await;
                        let Some(me) = peers.get_mut(&id) else { break; };
                        // Only on-air talkers are forwarded (`floor`).
                        // A server mute drops the audio here (`moderation`).
                        if !can_transmit || me.on_air_since.is_none() || me.held || me.server_muted { continue; }
                        if floor::rms(&pcm) >= floor::QUIET_RMS {
                            me.last_voiced = std::time::Instant::now();
                        }
                        let me = &peers[&id];
                        let radio = me.radio_enabled;
                        fan_out(&peers, &me.member(id), &pcm, own_opus, &mut encoder);
                        drop(peers);
                        state.hub.capture(id, &pcm).await;
                        if radio {crate::radio_voice::submit(id,&pcm);}
                    }
                    Message::Text(raw) => {
                        if !budget.accept() { break; }
                        match serde_json::from_str::<Control>(&raw) {
                            Ok(Control::Transmitting { enabled }) => {
                                let mut peers = state.peers.lock().await;
                                if let Some(peer) = peers.get_mut(&id) {
                                    if enabled && peer.server_muted {
                                        // Only an administrator unmutes.
                                        let _ = peer.ctl.try_send(moderation::state_message(moderation::Flags{muted:true,deafened:peer.deafened}));
                                    }
                                    if enabled && can_transmit && !peer.held && !peer.server_muted {
                                        if peer.wants_since.is_none() {
                                            peer.wants_since = Some(state.claims.fetch_add(1, Ordering::Relaxed));
                                        }
                                    } else {
                                        peer.wants_since = None;
                                    }
                                    if enabled && peer.held {
                                        let _ = peer.ctl.try_send(text(serde_json::json!({"type":"handoff","held":true,"by":"watch"})));
                                    }
                                }
                                rebalance(&mut peers, limits.max_talkers, &state.claims);
                                drop(peers);
                                if !enabled {crate::radio_voice::release(id);}
                            }
                            Ok(Control::Active { enabled }) => {
                                let mut peers = state.peers.lock().await;
                                if let Some(peer) = peers.get_mut(&id).filter(|p| p.watch) {
                                    peer.active_since = enabled.then(|| state.claims.fetch_add(1, Ordering::Relaxed));
                                }
                                rebalance(&mut peers, limits.max_talkers, &state.claims);
                            }
                            Ok(Control::Radio{enabled})=>{
                                let mut peers=state.peers.lock().await;
                                // A server-muted participant cannot reach the radio either.
                                let allowed=enabled && can_transmit && crate::rrls::voice_status().1 && !peers.get(&id).is_some_and(|p|p.held || p.server_muted);
                                if let Some(peer)=peers.get_mut(&id) {
                                    peer.radio_enabled=allowed;
                                    let _=peer.ctl.try_send(text(serde_json::json!({"type":"radio_state","enabled":allowed})));
                                }
                                drop(peers);
                                if !allowed {crate::radio_voice::release(id);}
                            }
                            Ok(Control::Ping) => {},
                            _ => break,
                        }
                    }
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => {},
                }
            }
            outgoing = rx.recv() => {
                let Some(message) = outgoing else { break; };
                if !matches!(tokio::time::timeout(Duration::from_secs(2), socket.send(message)).await, Ok(Ok(()))) { break; }
            }
            _ = interval.tick() => {
                if last_message.elapsed() > Duration::from_secs(40) { break; }
                let current=match state.app.auth.authorize_token(&state.app.auth_db,Some(&token),Permission::ViewData).await {Ok(p) if !p.anonymous && p.permissions.allows(Permission::VoiceTransmit)=>p,_=>break};
                can_transmit=current.permissions.allows(Permission::VoiceTransmit);
                let priority=current.is_admin();
                // Promoted or demoted: the moderation state follows at once.
                account_admin = priority || moderation::account_admin(&state, &account).await.unwrap_or(account_admin);
                {
                    let mut peers = state.peers.lock().await;
                    if let Some(peer) = peers.get_mut(&id) {
                        peer.priority = priority;
                        if peer.account_admin != account_admin {
                            peer.account_admin = account_admin;
                            let flags = if account_admin {
                                moderation::Flags::default()
                            } else {
                                state.moderation.lock().unwrap_or_else(|e| e.into_inner()).flags(&account)
                            };
                            moderation::apply_flags(id, peer, flags);
                            let _ = peer.ctl.try_send(moderation::state_message(flags));
                        }
                        if !can_transmit {peer.wants_since=None;peer.radio_enabled=false;}
                    }
                    // Frees the slots of quiet talkers for waiters; sends
                    // the roster to everyone only when something changed.
                    rebalance(&mut peers, limits.max_talkers, &state.claims);
                    // Everyone refreshes its own roster once a second (one
                    // message per peer, not one per peer pair).
                    if let Some(peer) = peers.get(&id) {
                        let _ = peer.ctl.try_send(roster_message(&peers));
                        // Administrators see the remaining disable times
                        // while any account is disabled.
                        if peer.priority {
                            let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
                            let list = moderation::list_message_value(&mut moderation, std::time::Instant::now());
                            if list["disabled"].as_array().is_some_and(|d| !d.is_empty()) {
                                let _ = peer.ctl.try_send(text(list));
                            }
                        }
                    }
                }
                if !can_transmit {crate::radio_voice::release(id);}
                let radio=crate::radio_voice::status();
                if radio["available"].as_bool()!=Some(true) {
                    if let Some(peer)=state.peers.lock().await.get_mut(&id) {peer.radio_enabled=false;}
                    crate::radio_voice::release(id);
                }
                if !matches!(tokio::time::timeout(Duration::from_secs(2),socket.send(text(serde_json::json!({"type":"radio_link","radio":radio})))).await,Ok(Ok(()))) {break;}
                let enabled = state.hub.enabled().await;
                if !matches!(tokio::time::timeout(Duration::from_secs(2), socket.send(text(serde_json::json!({"type":"broadcast_state","enabled":enabled})))).await, Ok(Ok(()))) { break; }
            }
        }
    }
    crate::radio_voice::release(id);
    let removed_by_admin = {
        let mut peers = state.peers.lock().await;
        let gone = peers.remove(&id).is_none();
        // Leaving releases a phone this watch held and frees a floor slot.
        rebalance(&mut peers, limits.max_talkers, &state.claims);
        gone
    };
    state.hub.speaker_left(id).await;
    // A place freed: whoever waits for one tries again.
    state.lobby.notify_waiters();
    if removed_by_admin {
        // Kicked or disabled: its notice is the last thing it hears, even
        // when the connection was busy with audio when it was removed.
        let mut last = None;
        while let Ok(message) = ctl_rx.try_recv() {
            if matches!(&message, Message::Text(t) if t.as_str().contains(r#""type":"error""#)) {
                last = Some(message);
            }
        }
        if let Some(message) = last {
            let _ = tokio::time::timeout(Duration::from_secs(2), socket.send(message)).await;
        }
        let _ =
            tokio::time::timeout(Duration::from_secs(2), socket.send(Message::Close(None))).await;
        // Read until the client's close (at most a second): closing with its
        // audio still unread would reset the connection and could lose the
        // notice on the way.
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(Ok(message)) = socket.recv().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }
}

struct RateLimit {
    start: std::time::Instant,
    count: usize,
}
impl RateLimit {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            count: 0,
        }
    }
    fn accept(&mut self) -> bool {
        if self.start.elapsed() >= Duration::from_secs(1) {
            self.start = std::time::Instant::now();
            self.count = 0;
        }
        self.count += 1;
        self.count <= 100
    }
}

#[cfg(test)]
#[path = "voice/moderation_scope_tests.rs"]
mod moderation_scope_tests;
#[cfg(test)]
#[path = "voice/moderation_tests.rs"]
mod moderation_tests;
#[cfg(test)]
#[path = "voice/stream_controls_tests.rs"]
mod stream_controls_tests;
#[cfg(test)]
mod tests;
